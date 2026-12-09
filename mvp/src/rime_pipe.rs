use std::{
    collections::HashMap,
    fs::OpenOptions,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use serde::Serialize;
use typeriary_poc_capture_win::{
    core::{Access, ContextSnapshot, PrivacyGuard},
    privacy::{LocalPrivacyGuard, window_access},
};
use windows::{
    Win32::{
        Foundation::{
            E_FAIL, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE, HWND, RECT, WAIT_OBJECT_0,
        },
        Security::{
            GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, IsValidSid,
            TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel,
        },
        Storage::FileSystem::{
            FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES,
            PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
        },
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize, SAFEARRAY,
            },
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
            Ole::{
                SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetElement, SafeArrayGetLBound,
                SafeArrayGetUBound, SafeArrayGetVartype,
            },
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
                PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
            },
            Threading::{
                CreateEventW, GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, ResetEvent,
                SetEvent, WaitForMultipleObjects,
            },
            Variant::{VT_BOOL, VT_R8},
        },
        UI::{
            Accessibility::{
                CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationElement,
                IUIAutomationTextPattern, UIA_IsPasswordPropertyId, UIA_TextPatternId,
            },
            WindowsAndMessaging::{
                GUITHREADINFO, GetForegroundWindow, GetGUIThreadInfo, GetWindowRect,
                GetWindowTextW, GetWindowThreadProcessId,
            },
        },
    },
    core::{Error, Interface, PCWSTR, PWSTR, Result as WinResult},
};

use crate::{
    rime::{
        MAX_EVENT_BYTES, RecentRimeDeduper, RimeComposerEngine, RimeContext, RimeOp, WireEvent,
        parse_wire_event,
    },
    store::NewCommit,
    unix_time_ms,
};

const WORKERS: usize = 4;
const POLL: Duration = Duration::from_millis(100);
const ORDERING_WINDOW: Duration = Duration::from_millis(12);
const PEER_TTL: Duration = Duration::from_secs(5);
const UIA_CONTEXT_TTL: Duration = Duration::from_millis(500);
pub(crate) const EXCLUDED_PROCESSES: [&str; 3] =
    ["typeriary.exe", "typeriary-gui.exe", "msedgewebview2.exe"];

#[derive(Default)]
pub struct RimeTelemetry {
    events_received: AtomicU64,
    last_event_ms: AtomicU64,
    pipe_listening: AtomicBool,
}

#[derive(Clone, Copy, Serialize)]
pub struct RimeTelemetrySnapshot {
    pub events_received: u64,
    pub last_event_ms: u64,
    pub pipe_listening: bool,
}

impl RimeTelemetry {
    pub fn snapshot(&self) -> RimeTelemetrySnapshot {
        RimeTelemetrySnapshot {
            events_received: self.events_received.load(Ordering::Acquire),
            last_event_ms: self.last_event_ms.load(Ordering::Relaxed),
            pipe_listening: self.pipe_listening.load(Ordering::Acquire),
        }
    }

    fn received(&self) {
        self.last_event_ms.store(unix_time_ms(), Ordering::Relaxed);
        self.events_received.fetch_add(1, Ordering::Release);
    }
}

pub type WindowKey = (u64, u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AnchorRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl From<AnchorRect> for RECT {
    fn from(value: AnchorRect) -> Self {
        Self {
            left: value.left,
            top: value.top,
            right: value.right,
            bottom: value.bottom,
        }
    }
}

pub(crate) struct InspectedWindow {
    pub app: String,
    pub title: String,
    pub anchor: Option<AnchorRect>,
}

pub(crate) trait RimeTranslateBridge: Send + Sync {
    fn is_injecting(&self) -> bool;
    fn on_draft_changed(
        &self,
        window: WindowKey,
        context: &RimeContext,
        draft: &str,
        anchor: Option<AnchorRect>,
    );
    fn on_clear(&self);
    fn should_intercept_enter(&self, window: WindowKey, draft: &str) -> bool;
    fn request_send_translation(
        &self,
        window: WindowKey,
        context: RimeContext,
        draft: String,
        anchor: Option<AnchorRect>,
    );

    // Button sends bypass the physical Enter event that normally empties the composer.
    fn take_draft_reset(&self) -> bool {
        false
    }
}

pub type SharedPeerCache = Arc<Mutex<HashMap<(u64, u32), (String, Instant)>>>;

/// Adapts the existing UIA ContextResolver's publicly emitted snapshots for the pipe.
#[derive(Clone, Default)]
pub struct RimeContextSources {
    peers: SharedPeerCache,
    uia: Arc<Mutex<Option<(ContextSnapshot, Instant)>>>,
    wechat: Arc<Mutex<Option<(WindowKey, String)>>>,
}

impl RimeContextSources {
    pub(crate) fn publish_uia(&self, context: &ContextSnapshot, now: Instant) {
        if matches!(
            context.process_name.as_str(),
            "dingtalk.exe" | "dingtalklauncher.exe"
        ) {
            update_peer(
                &self.peers,
                (context.window_id, context.process_id),
                context.peer_name.as_deref(),
                now,
            );
        }
        let allowed = context.access == Access::Normal;
        *self.uia.lock().unwrap() = allowed.then(|| (context.clone(), now));
    }

    pub(crate) fn publish_wechat(&self, window: WindowKey, peer: Option<String>) {
        let mut current = self.wechat.lock().unwrap();
        update_peer(&self.peers, window, peer.as_deref(), Instant::now());
        *current = peer.map(|peer| (window, peer));
    }

    fn observe_foreground(&self, window: WindowKey, now: Instant) {
        // The header watcher reports context transitions. Its last peer stays current
        // while that HWND remains foreground, until the watcher reports a different peer.
        let mut wechat = self.wechat.lock().unwrap();
        if let Some((key, peer)) = wechat.as_ref() {
            if *key == window {
                update_peer(&self.peers, *key, Some(peer), now);
            } else {
                update_peer(&self.peers, *key, None, now);
                *wechat = None;
            }
        }
    }

    pub(crate) fn peer_name(&self, window: WindowKey, now: Instant) -> Option<String> {
        let mut peers = self.peers.lock().unwrap();
        peers.retain(|_, (_, observed)| now.saturating_duration_since(*observed) < PEER_TTL);
        peers.get(&window).map(|(peer, _)| peer.clone())
    }

    fn resolve(&self, window: WindowKey, app: String, title: String, now: Instant) -> RimeContext {
        let peer = self.peer_name(window, now);
        let uia = self.uia.lock().unwrap();
        let context = uia.as_ref().filter(|(context, observed)| {
            (context.window_id, context.process_id) == window
                && context.window_title == title
                && now.saturating_duration_since(*observed) < UIA_CONTEXT_TTL
        });
        let (peer_name, window_title) =
            context.map_or((peer.clone(), title.clone()), |(context, _)| {
                let label = context.file_name.as_ref().or(context.tab_title.as_ref());
                (
                    peer.or_else(|| context.peer_name.clone()),
                    label.cloned().unwrap_or(title),
                )
            });
        RimeContext {
            window_id: window.0,
            process_id: window.1,
            app,
            window_title,
            peer_name,
        }
    }
}

fn update_peer(cache: &SharedPeerCache, key: WindowKey, peer: Option<&str>, now: Instant) {
    let mut cache = cache.lock().unwrap();
    cache.retain(|_, (_, observed)| now.saturating_duration_since(*observed) < PEER_TTL);
    if let Some(peer) = peer.filter(|name| !name.trim().is_empty()) {
        if let Some((cached, observed)) = cache.get_mut(&key)
            && cached == peer
        {
            *observed = now;
        } else {
            cache.insert(key, (peer.to_owned(), now));
        }
    } else {
        cache.remove(&key);
    }
}

pub fn run_rime_pipe_loop(
    pipe_name: &str,
    stop: Arc<AtomicBool>,
    telemetry: Arc<RimeTelemetry>,
    sources: RimeContextSources,
    deduper: Arc<Mutex<RecentRimeDeduper>>,
    on_commit: impl FnMut(NewCommit) -> Result<()>,
) -> Result<()> {
    run_rime_pipe_loop_with_translate(
        pipe_name,
        stop,
        telemetry,
        sources,
        deduper,
        None,
        Vec::new(),
        None,
        on_commit,
    )
}

pub(crate) fn run_rime_pipe_loop_with_translate(
    pipe_name: &str,
    stop: Arc<AtomicBool>,
    telemetry: Arc<RimeTelemetry>,
    sources: RimeContextSources,
    deduper: Arc<Mutex<RecentRimeDeduper>>,
    translate: Option<Arc<dyn RimeTranslateBridge>>,
    extra_blocked: Vec<String>,
    adapters_path: Option<PathBuf>,
    mut on_commit: impl FnMut(NewCommit) -> Result<()>,
) -> Result<()> {
    let apartment = Apartment::enter().context("initialize RIME password inspection")?;
    let inspector = ForegroundInspector::with_adapters(adapters_path.as_deref(), &extra_blocked)
        .context("start RIME password inspection")?;
    let mut composer = RimeComposerEngine::new();
    // Keep the intercepted draft available for further editing if translation fails
    // or the user types while waiting. A successful injection invalidates it.
    let mut deferred: Option<RimeComposerEngine> = None;
    let mut approved_focus = None;
    let mut approved_anchor = None;
    let bridge = translate.as_deref();
    let clear = |composer: &mut RimeComposerEngine, anchor: &mut Option<AnchorRect>| {
        *anchor = None;
        composer.discard();
        if let Some(bridge) = bridge {
            bridge.on_clear();
        }
    };
    let mut emit = |commit: NewCommit| {
        deduper
            .lock()
            .unwrap()
            .record(&commit.app, &commit.text, Instant::now());
        on_commit(commit)
    };
    let result = with_pipe_workers(pipe_name, &telemetry, |receive| {
        let mut next_poll = Instant::now() + POLL;
        while !stop.load(Ordering::Relaxed) {
            let wait = next_poll.saturating_duration_since(Instant::now());
            match receive.recv_timeout(wait) {
                Ok(first) => {
                    for Received {
                        wire,
                        window,
                        reply,
                    } in receive_ordered(first, &receive, &telemetry)
                    {
                        if let Some(bridge) = bridge {
                            if bridge.take_draft_reset() {
                                composer.discard();
                                deferred = None;
                                approved_anchor = None;
                            }
                            if bridge.is_injecting() {
                                if let Some(reply) = reply {
                                    let _ = reply.send(false);
                                }
                                continue;
                            }
                        }
                        if let Some(saved) = deferred.take() {
                            composer = saved;
                        }
                        let now = Instant::now();
                        let foreground = foreground_window();
                        let focus =
                            gui_thread_info(foreground).map(|info| info.hwndFocus.0 as usize);
                        sources.observe_foreground(foreground, now);
                        if composer.context().is_some_and(|active| {
                            (active.window_id, active.process_id) != foreground
                                || approved_focus != focus
                        }) {
                            clear(&mut composer, &mut approved_anchor);
                        }
                        if foreground != window {
                            continue;
                        }
                        // An IME waiting on this reply can also hold the target's UI thread.
                        // Reuse the inspection that authorized this draft for the same focus.
                        let inspected = if reply.is_some() {
                            Ok(composer.context().map(|active| InspectedWindow {
                                app: active.app.clone(),
                                title: window_title(window),
                                anchor: approved_anchor,
                            }))
                        } else {
                            inspector.inspect(window)
                        };
                        match inspected {
                            Ok(Some(InspectedWindow { app, title, anchor })) => {
                                approved_focus = focus;
                                let context = sources.resolve(window, app, title, now);
                                if composer
                                    .context()
                                    .is_some_and(|active| !active.same_scope(&context))
                                {
                                    clear(&mut composer, &mut approved_anchor);
                                }
                                match wire.event.op {
                                    RimeOp::Clear | RimeOp::Cancel => {
                                        let mut deduper = deduper.lock().unwrap();
                                        if let Some(draft) = composer.draft_text() {
                                            deduper.record(&context.app, draft, now);
                                        }
                                        deduper.record_clear(&context.app, now);
                                        drop(deduper);
                                        clear(&mut composer, &mut approved_anchor);
                                    }
                                    RimeOp::Enter => {
                                        let draft = composer.draft_text().unwrap_or("");
                                        if let (Some(bridge), Some(reply)) =
                                            (bridge, reply.as_ref())
                                            && bridge.should_intercept_enter(window, draft)
                                            && reply.send(true).is_ok()
                                        {
                                            let draft = draft.to_owned();
                                            deferred = Some(std::mem::take(&mut composer));
                                            deduper.lock().unwrap().record_clear(&context.app, now);
                                            bridge.request_send_translation(
                                                window, context, draft, anchor,
                                            );
                                        } else {
                                            approved_anchor = None;
                                            if let Some(reply) = reply {
                                                let _ = reply.send(false);
                                            }
                                            if let Some(bridge) = bridge {
                                                bridge.on_clear();
                                            }
                                            if let Some(commit) =
                                                composer.ingest(context, wire.event, now)
                                            {
                                                emit(commit)?;
                                            }
                                        }
                                    }
                                    RimeOp::Commit | RimeOp::Ascii | RimeOp::Backspace => {
                                        if wire.event.op == RimeOp::Commit {
                                            deduper.lock().unwrap().record(
                                                &context.app,
                                                &wire.event.text,
                                                now,
                                            );
                                        }
                                        composer.ingest(context.clone(), wire.event, now);
                                        if let Some(bridge) = bridge {
                                            let draft = composer.draft_text().unwrap_or("");
                                            if draft.trim().is_empty() {
                                                approved_anchor = None;
                                                bridge.on_clear();
                                            } else {
                                                approved_anchor = anchor;
                                                bridge.on_draft_changed(
                                                    window, &context, draft, anchor,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            Ok(None) | Err(_) => {
                                drop(reply);
                                clear(&mut composer, &mut approved_anchor);
                            }
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(anyhow!("all RIME pipe listeners stopped"));
                }
            }
            let now = Instant::now();
            if now >= next_poll {
                next_poll = now + POLL;
                let foreground = foreground_window();
                sources.observe_foreground(foreground, now);
                if bridge.is_some_and(RimeTranslateBridge::take_draft_reset) {
                    composer.discard();
                    deferred = None;
                    approved_anchor = None;
                }
                let active_composer = deferred.as_mut().unwrap_or(&mut composer);
                if let Some(active) = active_composer.context() {
                    let focus = gui_thread_info(foreground).map(|info| info.hwndFocus.0 as usize);
                    if (active.window_id, active.process_id) != foreground
                        || approved_focus != focus
                    {
                        clear(active_composer, &mut approved_anchor);
                    } else {
                        let title = window_title(foreground);
                        let mut updated =
                            sources.resolve(foreground, active.app.clone(), title, now);
                        // An expired observation is not evidence of switching conversations.
                        if updated.peer_name.is_none() {
                            updated.peer_name = active.peer_name.clone();
                        }
                        if !active.same_scope(&updated) {
                            clear(active_composer, &mut approved_anchor);
                        }
                    }
                }
            }
        }
        Ok(())
    });
    drop(inspector);
    drop(apartment);
    if let Some(bridge) = bridge {
        bridge.on_clear();
    }
    result
}

struct Received {
    wire: WireEvent,
    window: WindowKey,
    reply: Option<mpsc::SyncSender<bool>>,
}

fn receive_ordered(
    first: Received,
    receive: &Receiver<Received>,
    telemetry: &RimeTelemetry,
) -> Vec<Received> {
    telemetry.received();
    let ordered = first.wire.order.is_some();
    let mut events = vec![first];
    if !ordered {
        return events;
    }
    let deadline = Instant::now() + ORDERING_WINDOW;
    // Reads from four connections can complete out of order even when Lua opens them serially.
    while events.len() < 16 && Instant::now() < deadline {
        let Ok(next) = receive.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        else {
            break;
        };
        telemetry.received();
        events.push(next);
    }
    let mut pending = events.as_mut_slice();
    while let Some(first) = pending.first() {
        let Some(order) = &first.wire.order else {
            pending = &mut pending[1..];
            continue;
        };
        let count = pending
            .iter()
            .take_while(|event| {
                event.window == first.window
                    && event
                        .wire
                        .order
                        .as_ref()
                        .is_some_and(|other| other.source == order.source)
            })
            .count();
        let (group, rest) = pending.split_at_mut(count);
        group.sort_by_key(|event| event.wire.order.as_ref().unwrap().sequence);
        pending = rest;
    }
    events
}

fn create_pipe(name: PCWSTR, first: bool) -> Result<OwnedHandle> {
    let flags = PIPE_ACCESS_DUPLEX
        | FILE_FLAG_OVERLAPPED
        | if first {
            FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            FILE_FLAGS_AND_ATTRIBUTES(0)
        };
    let pipe = unsafe {
        CreateNamedPipeW(
            name,
            flags,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            8,
            1024,
            MAX_EVENT_BYTES as u32,
            0,
            None,
        )
    };
    if pipe.is_invalid() {
        return Err(Error::from_win32()).context("create local RIME named pipe");
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(pipe.0) })
}

fn event_handle() -> WinResult<OwnedHandle> {
    let handle = unsafe { CreateEventW(None, true, false, PCWSTR::null())? };
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

fn handle(owned: &OwnedHandle) -> HANDLE {
    HANDLE(owned.as_raw_handle())
}

fn with_pipe_workers(
    name: &str,
    telemetry: &RimeTelemetry,
    consume: impl FnOnce(Receiver<Received>) -> Result<()>,
) -> Result<()> {
    let wide: Vec<_> = name.encode_utf16().chain([0]).collect();
    let shutdown = event_handle()?;
    let pipes: Vec<_> = (0..WORKERS)
        .map(|index| {
            Ok((
                create_pipe(PCWSTR(wide.as_ptr()), index == 0)?,
                event_handle()?,
            ))
        })
        .collect::<Result<_>>()?;
    thread::scope(|scope| {
        let _shutdown = PipeShutdown {
            name,
            event: &shutdown,
            telemetry,
        };
        let (send, receive) = mpsc::channel();
        for (index, (pipe, ready)) in pipes.into_iter().enumerate() {
            let send = send.clone();
            let shutdown = &shutdown;
            thread::Builder::new()
                .name(format!("RIME pipe {}", index + 1))
                .spawn_scoped(scope, move || pipe_worker(pipe, ready, shutdown, send))?;
        }
        drop(send);
        telemetry.pipe_listening.store(true, Ordering::Release);
        consume(receive)
    })
}

struct PipeShutdown<'a> {
    name: &'a str,
    event: &'a OwnedHandle,
    telemetry: &'a RimeTelemetry,
}

impl Drop for PipeShutdown<'_> {
    fn drop(&mut self) {
        self.telemetry
            .pipe_listening
            .store(false, Ordering::Release);
        let _ = unsafe { SetEvent(handle(self.event)) };
        // Wake acceptors with the same write-only open used by a RIME client.
        // The cancellation event also wakes any worker held by a slow client.
        for _ in 0..WORKERS {
            if OpenOptions::new().write(true).open(self.name).is_err() {
                break;
            }
        }
    }
}

fn pipe_worker(
    pipe: OwnedHandle,
    ready: OwnedHandle,
    shutdown: &OwnedHandle,
    send: Sender<Received>,
) {
    let (pipe, ready, shutdown) = (handle(&pipe), handle(&ready), handle(shutdown));
    while unsafe { WaitForMultipleObjects(&[shutdown], false, 0) } != WAIT_OBJECT_0 {
        let mut io = OVERLAPPED {
            hEvent: ready,
            ..Default::default()
        };
        let _ = unsafe { ResetEvent(ready) };
        let connected = match unsafe { ConnectNamedPipe(pipe, Some(&mut io)) } {
            Ok(()) => true,
            Err(error) if error.code() == ERROR_PIPE_CONNECTED.to_hresult() => true,
            Err(error) if error.code() == ERROR_IO_PENDING.to_hresult() => {
                finish_io(pipe, &io, shutdown, u32::MAX).is_some()
            }
            Err(_) => false,
        };
        if !connected {
            break;
        }
        read_events(pipe, ready, shutdown, &send);
        let _ = unsafe { DisconnectNamedPipe(pipe) };
    }
}

fn finish_io(pipe: HANDLE, io: &OVERLAPPED, shutdown: HANDLE, timeout_ms: u32) -> Option<usize> {
    let state = unsafe { WaitForMultipleObjects(&[io.hEvent, shutdown], false, timeout_ms) };
    let mut transferred = 0;
    if state == WAIT_OBJECT_0 {
        unsafe { GetOverlappedResult(pipe, io, &mut transferred, false) }.ok()?;
        return Some(transferred as usize);
    }
    // The OVERLAPPED and its buffer must stay live until Windows completes the cancellation.
    unsafe {
        let _ = CancelIoEx(pipe, Some(io));
        let _ = GetOverlappedResult(pipe, io, &mut transferred, true);
    }
    None
}

fn read_events(pipe: HANDLE, ready: HANDLE, shutdown: HANDLE, send: &Sender<Received>) {
    let mut buffer = [0; 8192];
    let mut line = Vec::new();
    let mut remaining = MAX_EVENT_BYTES;
    let deadline = Instant::now() + Duration::from_millis(500);
    while remaining > 0
        && Instant::now() < deadline
        && unsafe { WaitForMultipleObjects(&[shutdown], false, 0) } != WAIT_OBJECT_0
    {
        let capacity = remaining.min(buffer.len());
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u32;
        let Some(read) = transfer(pipe, ready, shutdown, timeout, |count, io| unsafe {
            ReadFile(pipe, Some(&mut buffer[..capacity]), Some(count), Some(io))
        }) else {
            break;
        };
        if read == 0 {
            break;
        }
        remaining -= read;
        let window = foreground_window();
        for chunk in buffer[..read].split_inclusive(|&byte| byte == b'\n') {
            line.extend_from_slice(chunk);
            if let Some(raw) = line.strip_suffix(b"\n") {
                if let Ok(text) = std::str::from_utf8(raw)
                    && let Ok(wire) = parse_wire_event(text)
                {
                    if wire.reply && wire.event.op == RimeOp::Enter {
                        let (tx, rx) = mpsc::sync_channel(1);
                        if send
                            .send(Received {
                                wire,
                                window,
                                reply: Some(tx),
                            })
                            .is_ok()
                        {
                            let response = if rx.recv_timeout(Duration::from_millis(80)) == Ok(true)
                            {
                                b"1\n"
                            } else {
                                b"0\n"
                            };
                            if transfer(pipe, ready, shutdown, 80, |count, io| unsafe {
                                WriteFile(pipe, Some(response), Some(count), Some(io))
                            })
                            .is_some()
                            {
                                // Give the client time to read the buffered response and close.
                                let mut eof = [0];
                                let _ = transfer(pipe, ready, shutdown, 35, |count, io| unsafe {
                                    ReadFile(pipe, Some(&mut eof), Some(count), Some(io))
                                });
                            }
                        }
                        return;
                    }
                    if send
                        .send(Received {
                            wire,
                            window,
                            reply: None,
                        })
                        .is_err()
                    {
                        return;
                    }
                }
                line.clear();
            }
        }
    }
}

fn transfer(
    pipe: HANDLE,
    ready: HANDLE,
    shutdown: HANDLE,
    timeout: u32,
    operation: impl FnOnce(&mut u32, &mut OVERLAPPED) -> WinResult<()>,
) -> Option<usize> {
    let mut io = OVERLAPPED {
        hEvent: ready,
        ..Default::default()
    };
    let mut count = 0;
    unsafe { ResetEvent(ready) }.ok()?;
    match operation(&mut count, &mut io) {
        Ok(()) => Some(count as usize),
        Err(error) if error.code() == ERROR_IO_PENDING.to_hresult() => {
            finish_io(pipe, &io, shutdown, timeout)
        }
        Err(_) => None,
    }
}

pub(crate) fn foreground_window() -> WindowKey {
    unsafe {
        let hwnd = GetForegroundWindow();
        let mut pid = 0;
        if !hwnd.is_invalid() {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        (hwnd.0 as usize as u64, pid)
    }
}

pub(crate) fn gui_thread_info(window: WindowKey) -> Option<GUITHREADINFO> {
    let thread = unsafe { GetWindowThreadProcessId(HWND(window.0 as usize as _), None) };
    if thread == 0 {
        return None;
    }
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetGUIThreadInfo(thread, &mut info) }.ok()?;
    Some(info)
}

fn window_title(window: WindowKey) -> String {
    let mut title = [0; 1024];
    let length = unsafe { GetWindowTextW(HWND(window.0 as usize as _), &mut title) };
    String::from_utf16_lossy(&title[..length.max(0) as usize])
}

pub(crate) struct Apartment;

impl Apartment {
    pub(crate) fn enter() -> WinResult<Self> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

pub(crate) struct ForegroundInspector {
    automation: IUIAutomation,
    integrity: u32,
    guard: LocalPrivacyGuard,
}

impl ForegroundInspector {
    pub(crate) fn new() -> Result<Self> {
        Self::with_adapters(None, &[])
    }

    fn with_adapters(path: Option<&Path>, extra_blocked: &[String]) -> Result<Self> {
        let mut blocked = crate::daemon::load_adapters(path, extra_blocked)?.blocked_processes;
        blocked.extend(EXCLUDED_PROCESSES.map(str::to_owned));
        unsafe {
            let automation: IUIAutomation =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                    .context("CoCreateInstance(CUIAutomation8)")?;
            let tuning = automation
                .cast::<IUIAutomation2>()
                .context("cast::<IUIAutomation2>()")?;
            tuning
                .SetConnectionTimeout(100)
                .context("SetConnectionTimeout(100)")?;
            tuning
                .SetTransactionTimeout(100)
                .context("SetTransactionTimeout(100)")?;
            Ok(Self {
                automation,
                integrity: integrity_level(GetCurrentProcess()).context("integrity_level")?,
                guard: LocalPrivacyGuard::new(blocked),
            })
        }
    }

    pub(crate) fn inspect(&self, window: WindowKey) -> WinResult<Option<InspectedWindow>> {
        if window.1 == 0 || window.1 == std::process::id() {
            return Ok(None);
        }
        let (process, integrity) = process_identity(window.1)?;
        if window_access(self.integrity, integrity, false) != Access::Normal
            || self.guard.check(&process, false) != Access::Normal
        {
            return Ok(None);
        }
        let focused = self.approved_element(window)?;
        let anchor = focused_anchor(&focused, window);
        let title = window_title(window);
        if foreground_window() != window {
            return Err(Error::from(E_FAIL));
        }
        Ok(Some(InspectedWindow {
            app: process,
            title,
            anchor,
        }))
    }

    fn approved_element(&self, window: WindowKey) -> WinResult<IUIAutomationElement> {
        unsafe {
            let focused = self.automation.GetFocusedElement()?;
            let value = focused.GetCurrentPropertyValue(UIA_IsPasswordPropertyId)?;
            let value = &value.Anonymous.Anonymous;
            if value.vt != VT_BOOL
                || value.Anonymous.boolVal.as_bool()
                || focused.CurrentProcessId()? as u32 != window.1
                || foreground_window() != window
            {
                return Err(Error::from(E_FAIL));
            }
            Ok(focused)
        }
    }
}

fn validated_anchor(bounds: RECT, window: RECT) -> Option<AnchorRect> {
    (bounds.left.max(window.left) < bounds.right.min(window.right)
        && bounds.top.max(window.top) < bounds.bottom.min(window.bottom))
    .then_some(AnchorRect {
        left: bounds.left,
        top: bounds.top,
        right: bounds.right,
        bottom: bounds.bottom,
    })
}

fn focused_anchor(focused: &IUIAutomationElement, window: WindowKey) -> Option<AnchorRect> {
    let _dpi = typeriary_poc_wechat_ocr::window::PerMonitorDpi::enter().ok()?;
    let mut bounds = RECT::default();
    unsafe { GetWindowRect(HWND(window.0 as usize as _), &mut bounds) }.ok()?;
    let element = validated_anchor(unsafe { focused.CurrentBoundingRectangle() }.ok()?, bounds)?;
    if element.bottom.saturating_sub(element.top) > 220
        && let Some(line) = selection_anchor(focused, bounds)
    {
        return Some(line);
    }
    Some(element)
}

struct BoundingRectangles(*mut SAFEARRAY);

impl Drop for BoundingRectangles {
    fn drop(&mut self) {
        let _ = unsafe { SafeArrayDestroy(self.0) };
    }
}

fn selection_anchor(focused: &IUIAutomationElement, window: RECT) -> Option<AnchorRect> {
    unsafe {
        let pattern = focused
            .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
            .ok()?;
        let range = pattern.GetSelection().ok()?.GetElement(0).ok()?;
        let raw = range.GetBoundingRectangles().ok()?;
        if raw.is_null() {
            return None;
        }
        let array = BoundingRectangles(raw);
        if SafeArrayGetDim(array.0) != 1 || SafeArrayGetVartype(array.0).ok()? != VT_R8 {
            return None;
        }
        let low = SafeArrayGetLBound(array.0, 1).ok()?;
        let high = SafeArrayGetUBound(array.0, 1).ok()?;
        for first in (low..=high.checked_sub(3)?).step_by(4) {
            let mut values = [0.0_f64; 4];
            for (index, value) in (first..=first + 3).zip(&mut values) {
                SafeArrayGetElement(array.0, &index, (value as *mut f64).cast()).ok()?;
            }
            if let Some(anchor) = line_anchor(values, window) {
                return Some(anchor);
            }
        }
        None
    }
}

fn line_anchor([left, top, width, height]: [f64; 4], window: RECT) -> Option<AnchorRect> {
    let right = left + width.max(1.0);
    let bottom = top + height;
    if !(width >= 0.0 && height > 0.0)
        || ![left, top, right, bottom]
            .iter()
            .all(|v| v.is_finite() && (i32::MIN as f64..=i32::MAX as f64).contains(v))
    {
        return None;
    }
    validated_anchor(
        RECT {
            left: left.round() as i32,
            top: top.floor() as i32,
            right: right.round() as i32,
            bottom: bottom.ceil() as i32,
        },
        window,
    )
}

fn process_identity(pid: u32) -> WinResult<(String, u32)> {
    unsafe {
        let process = OwnedHandle::from_raw_handle(
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?.0,
        );
        let mut path = vec![0; 32_768];
        let mut len = path.len() as u32;
        QueryFullProcessImageNameW(
            handle(&process),
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut len,
        )?;
        let path = String::from_utf16_lossy(&path[..len as usize]);
        let app = process_basename(&path);
        Ok((app, integrity_level(handle(&process))?))
    }
}

fn process_basename(path: &str) -> String {
    path.rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn integrity_level(process: HANDLE) -> WinResult<u32> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token)?;
        let token = OwnedHandle::from_raw_handle(token.0);
        let mut bytes = 0;
        let _ = GetTokenInformation(handle(&token), TokenIntegrityLevel, None, 0, &mut bytes);
        if (bytes as usize) < size_of::<TOKEN_MANDATORY_LABEL>() || bytes > 4096 {
            return Err(Error::from(E_FAIL));
        }
        // Windows puts the integrity SID inside this aligned buffer.
        let mut label = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        GetTokenInformation(
            handle(&token),
            TokenIntegrityLevel,
            Some(label.as_mut_ptr().cast()),
            bytes,
            &mut bytes,
        )?;
        let sid = (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        if !IsValidSid(sid).as_bool() {
            return Err(Error::from(E_FAIL));
        }
        let count = *GetSidSubAuthorityCount(sid);
        if count == 0 {
            return Err(Error::from(E_FAIL));
        }
        Ok(*GetSidSubAuthority(sid, u32::from(count - 1)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn selection_rectangles_accept_collapsed_carets_and_require_window_overlap() {
        let window = RECT {
            left: -400,
            top: 0,
            right: 80,
            bottom: 600,
        };
        assert_eq!(
            line_anchor([-310.25, 41.5, 0.0, 18.0], window),
            Some(AnchorRect {
                left: -310,
                top: 41,
                right: -309,
                bottom: 60
            })
        );
        assert!(line_anchor([75.0, 40.0, 90.0, 16.0], window).is_some());
        for values in [
            [80.0, 50.0, 0.0, 16.0],
            [0.0, 90.0, -1.0, 16.0],
            [0.0, 90.0, 1.0, 0.0],
            [f64::NAN, 90.0, 1.0, 16.0],
            [0.0, 90.0, 1.0, f64::INFINITY],
        ] {
            assert_eq!(line_anchor(values, window), None);
        }
    }

    #[test]
    fn foreground_inspector_initializes_in_mta_apartment() {
        std::thread::spawn(|| {
            let _apartment = Apartment::enter().expect("initialize COM in MTA");
            let _inspector = ForegroundInspector::new().expect("initialize foreground inspector");
        })
        .join()
        .expect("MTA initialization test thread panicked");
    }

    #[test]
    fn named_pipe_reads_ndjson_and_shuts_down_with_waiting_and_connected_clients() -> Result<()> {
        let pipe_name = format!(
            r"\\.\pipe\typeriary-rime-test-{}-{}",
            std::process::id(),
            hex::encode(typeriary_poc_privacy_gateway::vault::Vault::generate_key().as_ref())
        );
        let telemetry = RimeTelemetry::default();
        let started = Instant::now();
        let mut stalled = None;
        with_pipe_workers(&pipe_name, &telemetry, |receive| {
            assert!(telemetry.snapshot().pipe_listening);
            let mut client = OpenOptions::new().write(true).open(&pipe_name)?;
            writeln!(client, r#"{{"v":1,"op":"commit","text":"你好"}} "#)?;
            writeln!(client, r#"{{"v":1,"op":"enter"}}"#)?;
            let first = receive.recv_timeout(Duration::from_secs(1))?.wire.event;
            let second = receive.recv_timeout(Duration::from_secs(1))?.wire.event;
            assert_eq!((first.op, first.text.as_str()), (RimeOp::Commit, "你好"));
            assert_eq!(second.op, RimeOp::Enter);
            // The worker is already in ReadFile while this client still owns its handle.
            stalled = Some(OpenOptions::new().write(true).open(&pipe_name)?);
            Ok(())
        })?;
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(!telemetry.snapshot().pipe_listening);
        Ok(())
    }

    #[test]
    fn duplex_enter_replies_and_accepts_legacy_write_only_clients() -> Result<()> {
        let name = format!(
            r"\\.\pipe\typeriary-rime-reply-test-{}-{}",
            std::process::id(),
            hex::encode(typeriary_poc_privacy_gateway::vault::Vault::generate_key().as_ref())
        );
        with_pipe_workers(&name, &RimeTelemetry::default(), |receive| {
            thread::scope(|scope| {
                let client = scope.spawn(|| -> Result<()> {
                    for expected in [b"1\n", b"0\n", b"0\n"] {
                        let mut pipe = OpenOptions::new().read(true).write(true).open(&name)?;
                        writeln!(pipe, r#"{{"v":1,"op":"enter","reply":true}}"#)?;
                        pipe.flush()?;
                        let mut response = [0; 2];
                        pipe.read_exact(&mut response)?;
                        assert_eq!(&response, expected);
                    }
                    let mut pipe = OpenOptions::new().write(true).open(&name)?;
                    writeln!(pipe, r#"{{"v":1,"op":"enter"}}"#)?;
                    Ok(())
                });
                for expected in [Some(true), Some(false), None] {
                    let event = receive.recv_timeout(Duration::from_secs(1))?;
                    let reply = event.reply.expect("duplex client requests a reply");
                    if let Some(expected) = expected {
                        reply.send(expected)?;
                    } else {
                        assert!(event.wire.reply);
                        drop(reply);
                    }
                }
                let legacy = receive.recv_timeout(Duration::from_secs(1))?;
                assert_eq!(legacy.wire.event.op, RimeOp::Enter);
                assert!(legacy.reply.is_none());
                client.join().unwrap()
            })
        })
    }

    #[test]
    fn restores_lua_sequence_when_pipe_workers_deliver_out_of_order() -> Result<()> {
        let received = |sequence| -> Result<Received> {
            Ok(Received {
                wire: parse_wire_event(&format!(
                    r#"{{"v":1,"op":"enter","source":"lua","sequence":{sequence}}}"#
                ))?,
                window: (7, 8),
                reply: None,
            })
        };
        let (send, receive) = mpsc::channel();
        send.send(received(1)?)?;
        send.send(received(3)?)?;
        drop(send);
        let telemetry = RimeTelemetry::default();
        let events = receive_ordered(received(2)?, &receive, &telemetry);
        assert_eq!(
            events
                .into_iter()
                .map(|item| item.wire.order.unwrap().sequence)
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(telemetry.snapshot().events_received, 3);
        Ok(())
    }
}
