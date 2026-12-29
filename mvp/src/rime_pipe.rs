use std::{
    collections::{HashMap, VecDeque},
    fs::OpenOptions,
    hash::{DefaultHasher, Hash, Hasher},
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use serde::Serialize;
pub(crate) use typeriary_poc_capture_win::win_sensor::{
    Apartment, UiaPauseGate, create_automation, integrity_level,
    process_identity as process_identity_for_pid,
};
use typeriary_poc_capture_win::{
    core::{Access, ContextSnapshot, FocusTextScope, PrivacyGuard},
    privacy::{
        LocalPrivacyGuard, is_sensitive_window_title, is_uia_excluded_process, window_access,
    },
};
use typeriary_poc_hud_win::win_clipboard::MAX_PROBE_TEXT_BYTES;
use windows::{
    Win32::{
        Foundation::{
            E_ACCESSDENIED, E_FAIL, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE, HGLOBAL, HWND,
            POINT, RECT, RPC_E_CALL_REJECTED, RPC_E_SERVERCALL_RETRYLATER, WAIT_OBJECT_0,
        },
        Security::{
            ACCESS_ALLOWED_ACE, ACE_REVISION, ACL, AddAccessAllowedAce, GetLengthSid,
            GetTokenInformation, InitializeAcl, InitializeSecurityDescriptor, IsValidSid,
            PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR,
            SetSecurityDescriptorDacl, TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        Storage::FileSystem::{
            FILE_ALL_ACCESS, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
            FILE_FLAGS_AND_ATTRIBUTES, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
        },
        System::{
            Com::SAFEARRAY,
            DataExchange::GetClipboardData,
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
            Memory::{GlobalLock, GlobalSize, GlobalUnlock},
            Ole::{
                CF_UNICODETEXT, SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetElement,
                SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayGetVartype,
            },
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
                PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
            },
            Threading::{
                CreateEventW, GetCurrentProcess, OpenProcessToken, ResetEvent, SetEvent,
                WaitForMultipleObjects,
            },
            Variant::{VT_BOOL, VT_R8},
        },
        UI::{
            Accessibility::{
                IUIAutomation, IUIAutomationCacheRequest, IUIAutomationElement,
                IUIAutomationTextPattern, IUIAutomationValuePattern, TreeScope_Element,
                UIA_BoundingRectanglePropertyId, UIA_CONTROLTYPE_ID, UIA_DocumentControlTypeId,
                UIA_E_TIMEOUT, UIA_IsPasswordPropertyId, UIA_IsReadOnlyAttributeId,
                UIA_NativeWindowHandlePropertyId, UIA_PROPERTY_ID, UIA_ProcessIdPropertyId,
                UIA_TextPatternId, UIA_ValuePatternId,
            },
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
                KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, SendInput, VIRTUAL_KEY,
                VK_BACK, VK_DELETE, VK_LBUTTON, VK_LEFT, VK_LSHIFT, VK_RSHIFT,
            },
            WindowsAndMessaging::{
                GUITHREADINFO, GWL_STYLE, GetClassNameW, GetCursorPos, GetForegroundWindow,
                GetGUIThreadInfo, GetWindowLongW, GetWindowRect, GetWindowTextW,
                GetWindowThreadProcessId, WindowFromPoint,
            },
        },
    },
    core::{Error, PCWSTR, Result as WinResult},
};

use crate::{
    rime::{
        MAX_DRAFT_BYTES, MAX_EVENT_BYTES, RecentRimeDeduper, RimeComposerEngine, RimeContext,
        RimeOp, RimePipeEvent, WireEvent, parse_wire_event, reconcile_uia_with_commit,
        upgraded_pair_source,
    },
    rime_context::ContextReranker,
    selection_fallback::{
        MouseSelectionAction, MouseSelectionHook, MouseSelectionMachine, SETTLE_UIA_ENABLED,
        SETTLE_UIA_EXCLUDED, SHIFT_RELEASE_WAIT_MAX, SelectionProbeRequest,
        any_modifier_or_mouse_down, is_clipboard_probe_excluded_process, probe_selection_via_copy,
        shift_only_down,
    },
    store::{MIN_FOCUS_DWELL_MS, NewCommit},
    unix_time_ms,
};

const WORKERS: usize = 8;
const POLL: Duration = Duration::from_millis(100);
const ORDERING_WINDOW: Duration = Duration::from_millis(12);
const PEER_TTL: Duration = Duration::from_secs(5);
const UIA_CONTEXT_TTL: Duration = Duration::from_millis(500);
pub(crate) const HIGH_INTEGRITY: u32 = 0x3000; // SECURITY_MANDATORY_HIGH_RID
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

const COMPOSING_UIA_SETTLE: Duration = Duration::from_millis(220);

#[derive(Clone)]
pub(crate) struct InspectedWindow {
    pub app: String,
    pub title: String,
    pub anchor: Option<AnchorRect>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TranslateScopeKind {
    EditableSelection,
    ReadOnlySelection,
    EditableCurrentLine,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TranslatePayload {
    pub kind: TranslateScopeKind,
    pub text: String,
    pub full_text: Option<String>,
    pub multiline: bool,
}

impl TranslatePayload {
    pub(crate) fn current_line(text: &str, full_text: Option<String>, multiline: bool) -> Self {
        Self {
            kind: TranslateScopeKind::EditableCurrentLine,
            text: text.into(),
            full_text,
            multiline,
        }
    }
}

pub(crate) trait RimeTranslateBridge: Send + Sync {
    fn is_injecting(&self) -> bool;
    fn set_composing(&self, _composing: bool) {}
    fn on_draft_changed(
        &self,
        window: WindowKey,
        context: &RimeContext,
        payload: &TranslatePayload,
        anchor: Option<AnchorRect>,
    );
    fn on_clear(&self);
    fn update_context(&self, _window: WindowKey, _context: &RimeContext) {}
    fn update_anchor(
        &self,
        _window: WindowKey,
        _context: &RimeContext,
        _anchor: Option<AnchorRect>,
    ) {
    }
    fn should_intercept_enter(&self, window: WindowKey, context: &RimeContext, draft: &str)
    -> bool;
    fn request_send_translation(
        &self,
        window: WindowKey,
        context: RimeContext,
        draft: String,
        anchor: Option<AnchorRect>,
    );

    // Button sends bypass the physical Enter event that normally empties the composer.
    fn take_draft_reset(&self) -> Option<(RimeContext, Option<usize>)> {
        None
    }

    // Allows fallback clipboard selection probing only when live translation is active and unpaused.
    fn can_probe_selection(&self, _window: WindowKey, _context: &RimeContext) -> bool {
        false
    }

    // Window handle used as the Win32 clipboard owner during non-destructive selection probes.
    fn clipboard_owner_hwnd(&self) -> usize {
        0
    }
}

pub type SharedPeerCache = Arc<Mutex<HashMap<(u64, u32), (String, Instant)>>>;

/// Adapts the existing UIA ContextResolver's publicly emitted snapshots for the pipe.
#[derive(Clone, Default)]
pub struct RimeContextSources {
    peers: SharedPeerCache,
    uia: Arc<Mutex<Option<(WindowKey, ContextSnapshot, Instant)>>>,
    wechat: Arc<Mutex<Option<(WindowKey, String)>>>,
    editable: Arc<Mutex<EditableTracker>>,
    uia_pause: UiaPauseGate,
    focus_clock: Arc<Mutex<Option<FocusClock>>>,
    context_reranker: Arc<Mutex<Option<Arc<ContextReranker>>>>,
    last_rime_window: Arc<Mutex<Option<(WindowKey, Instant)>>>,
    voice_commits: Arc<Mutex<VecDeque<(WindowKey, String, Instant)>>>,
}

pub(crate) const MAX_IDLE_CUTOFF: Duration = Duration::from_secs(300);

pub(crate) struct FocusClock {
    pub window: WindowKey,
    pub peer: Option<String>,
    pub started_at: Instant,
    pub commit_count: Arc<AtomicUsize>,
}

impl FocusClock {
    pub(crate) fn matches(&self, window: WindowKey, peer: Option<&str>) -> bool {
        self.window == window && self.peer.as_deref().zip(peer).is_none_or(|(a, b)| a == b)
    }

    pub(crate) fn elapsed_ms(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.started_at)
            .min(MAX_IDLE_CUTOFF)
            .as_millis() as u64
    }
}

#[derive(Default)]
struct EditableTracker {
    // Only the current foreground control can supply a live buffer. A focus change starts
    // a baseline, even when another window used the same control ID or contained the same text.
    current: Option<EditableBuffer>,
    focused_control: Option<FocusedControl>,
    scope: Option<ObservedScope>,
    edit_seq: u64,
    seen: u64,
    injecting: bool,
    ignore_through: Option<Instant>,
    composing_window: Option<WindowKey>,
    uia_suppress_until: Option<Instant>,
    rime_settle_until: Option<(WindowKey, Instant)>,
}

struct FocusedControl {
    window: WindowKey,
    focus: Option<usize>,
    control_id: u64,
    observed_at: Instant,
}

struct EditableBuffer {
    window: WindowKey,
    focus: Option<usize>,
    control_id: u64,
    peer: Option<String>,
    dialog_title: Option<String>,
    observed_at: Instant,
    text: Option<String>,
    seedable: bool,
    fingerprint: Option<u64>,
}

#[derive(Clone)]
struct ObservedScope {
    window: WindowKey,
    focus: Option<usize>,
    control: Option<u64>,
    peer: Option<String>,
    dialog_title: Option<String>,
    observed_at: Instant,
    scope: FocusTextScope,
    full_text: Option<String>,
}

fn is_blank_text(text: &str) -> bool {
    !text.chars().any(crate::rime::effective_char)
}

pub(crate) fn normalize_dialog_title(title: &str) -> String {
    let mut rest = title.trim();
    loop {
        let stripped = rest.trim_start_matches(['*', '●', '•']).trim_start();
        if stripped.len() != rest.len() && !stripped.is_empty() {
            rest = stripped;
            continue;
        }
        if let Some(badge_rest) = strip_leading_unread_badge(rest) {
            rest = badge_rest;
            continue;
        }
        break;
    }
    rest.trim().to_owned()
}

fn strip_leading_unread_badge(text: &str) -> Option<&str> {
    let close = match text.as_bytes().first()? {
        b'(' => ')',
        b'[' => ']',
        _ => return None,
    };
    let inner = &text[1..];
    let end = inner.find(close)?;
    let badge = &inner[..end];
    let digits = badge.strip_suffix('+').unwrap_or(badge);
    if !(1..=3).contains(&digits.len()) || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let after = &inner[end + 1..];
    if !after.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let remaining = after.trim_start();
    (!remaining.is_empty()).then_some(remaining)
}

fn dialog_scope_title(peer: Option<&str>, context: &ContextSnapshot) -> Option<String> {
    if peer.is_some() {
        return None;
    }
    let raw = context
        .file_name
        .as_deref()
        .or(context.tab_title.as_deref())
        .unwrap_or(&context.window_title);
    let normalized = normalize_dialog_title(raw);
    (!normalized.is_empty()).then_some(normalized)
}

impl ObservedScope {
    fn matches(&self, target: InputFocus, now: Instant) -> bool {
        (self.window, self.focus) == (target.window, target.hwnd)
            && now.saturating_duration_since(self.observed_at) < UIA_CONTEXT_TTL
    }

    fn selection(&self) -> Option<&str> {
        self.scope
            .selection
            .as_deref()
            .filter(|text| !is_blank_text(text))
    }

    fn is_empty_editable(&self) -> bool {
        self.scope.editable && self.full_text.as_deref().is_some_and(is_blank_text)
    }

    fn is_empty_current_line(&self) -> bool {
        self.scope.editable
            && self.full_text.is_none()
            && self
                .scope
                .current_line
                .as_deref()
                .is_some_and(is_blank_text)
    }
}

struct LiveText {
    text: String,
    seq: u64,
    pending: bool,
}

pub(crate) fn is_translatable_uia_buffer(text: &str) -> bool {
    text.len() <= 4096
        && text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .lines()
            .count()
            <= 20
}

impl EditableBuffer {
    fn matches(&self, context: &RimeContext, focus: Option<usize>, now: Instant) -> bool {
        self.window == (context.window_id, context.process_id)
            && self.focus == focus
            && self.peer == context.peer_name
            && now.saturating_duration_since(self.observed_at) < UIA_CONTEXT_TTL
    }
}

impl RimeContextSources {
    pub(crate) fn record_rime_window(&self, window: WindowKey, now: Instant) {
        *self.last_rime_window.lock().unwrap() = Some((window, now));
    }

    pub(crate) fn recent_rime_window(
        &self,
        window: WindowKey,
        now: Instant,
        max_age: Duration,
    ) -> bool {
        self.last_rime_window
            .lock()
            .unwrap()
            .is_some_and(|(last, at)| {
                last == window && now.saturating_duration_since(at) <= max_age
            })
    }

    pub(crate) fn is_composing(&self, window: WindowKey) -> bool {
        self.editable.lock().unwrap().composing_window == Some(window)
    }

    pub(crate) fn push_voice_commit(&self, window: WindowKey, text: String, now: Instant) {
        if is_blank_text(&text) {
            return;
        }
        // Give host UIA a short settle window after SendInput(KEYEVENTF_UNICODE) so a
        // lagging empty UIA snapshot cannot wipe the voice draft or translate bar.
        self.suppress_uia_edit(window, Some(now + COMPOSING_UIA_SETTLE));
        let mut queue = self.voice_commits.lock().unwrap();
        while queue.len() >= 16 {
            queue.pop_front();
        }
        queue.push_back((window, text, now));
    }

    fn take_voice_commits(&self) -> Vec<(WindowKey, String, Instant)> {
        self.voice_commits.lock().unwrap().drain(..).collect()
    }

    pub(crate) fn set_context_reranker(&self, reranker: Arc<ContextReranker>) {
        *self.context_reranker.lock().unwrap() = Some(reranker);
    }

    fn context_reranker(&self) -> Option<Arc<ContextReranker>> {
        self.context_reranker.lock().unwrap().clone()
    }

    pub(crate) fn update_focus_clock(
        &self,
        focus: Option<(WindowKey, Option<String>, Instant, Arc<AtomicUsize>)>,
    ) {
        *self.focus_clock.lock().unwrap() =
            focus.map(|(window, peer, started_at, commit_count)| FocusClock {
                window,
                peer,
                started_at,
                commit_count,
            });
    }

    pub(crate) fn record_commit_dwell(
        &self,
        window: WindowKey,
        peer: Option<&str>,
        now: Instant,
    ) -> Option<u64> {
        let clock = self.focus_clock.lock().unwrap();
        let clock = clock.as_ref().filter(|c| c.matches(window, peer))?;
        clock.commit_count.fetch_add(1, Ordering::Relaxed);
        Some(clock.elapsed_ms(now)).filter(|&ms| ms >= MIN_FOCUS_DWELL_MS)
    }

    #[cfg(test)]
    fn publish_uia_editable(
        &self,
        context: &ContextSnapshot,
        control_id: u64,
        text: &str,
        observed_at: Instant,
    ) {
        self.publish_uia_scope(context, Some((control_id, text)), None, None, observed_at);
    }

    pub(crate) fn publish_uia_scope(
        &self,
        context: &ContextSnapshot,
        editable: Option<(u64, &str)>,
        scope_control_id: Option<u64>,
        scope: Option<FocusTextScope>,
        observed_at: Instant,
    ) {
        let window = (context.window_id, context.process_id);
        if context.access != Access::Normal {
            if is_hard_privacy_denial(context.access)
                && let Some(reranker) = self.context_reranker()
            {
                reranker.set_restricted(true);
            }
            self.publish_uia_non_editable(window);
            return;
        }
        let focus = focus_hwnd(window);
        let peer = self
            .peer_name(window, observed_at)
            .or_else(|| context.peer_name.clone());
        let dialog_title = dialog_scope_title(peer.as_deref(), context);
        let mut reranker_update: Option<Option<String>> = None;
        {
            let mut edits = self.editable.lock().unwrap();
            if edits
                .focused_control
                .as_ref()
                .is_none_or(|prev| observed_at >= prev.observed_at)
            {
                edits.focused_control =
                    editable
                        .map(|(id, _)| id)
                        .or(scope_control_id)
                        .map(|control_id| FocusedControl {
                            window,
                            focus,
                            control_id,
                            observed_at,
                        });
            }
            if edits.injecting || edits.ignore_through.is_some_and(|end| observed_at <= end) {
                return;
            }
            let suppressed = edits.composing_window == Some(window)
                || edits
                    .uia_suppress_until
                    .is_some_and(|until| observed_at <= until);
            let full_text = editable
                .map(|(_, text)| text)
                .filter(|text| is_translatable_uia_buffer(text))
                .map(|text| text.replace("\r\n", "\n").replace('\r', "\n"));
            if !suppressed {
                if let Some(text) = full_text.as_deref() {
                    reranker_update = Some((!text.trim().is_empty()).then(|| text.to_owned()));
                } else if let Some(line) = scope
                    .as_ref()
                    .filter(|s| s.editable)
                    .and_then(|s| s.current_line.as_deref())
                    .filter(|line| !line.trim().is_empty())
                {
                    reranker_update = Some(Some(line.to_owned()));
                }
            }
            edits.scope = scope.map(|scope| ObservedScope {
                window,
                focus,
                control: scope_control_id,
                peer: peer.clone(),
                dialog_title: dialog_title.clone(),
                observed_at,
                scope,
                full_text: full_text.clone(),
            });
            let Some(control_id) =
                editable.map(|(id, _)| id).or(scope_control_id
                    .filter(|_| edits.scope.as_ref().is_some_and(|s| s.scope.editable)))
            else {
                edits.current = None;
                edits.seen = edits.edit_seq;
                drop(edits);
                if let (Some(reranker), Some(update)) = (self.context_reranker(), reranker_update) {
                    match update {
                        Some(text) => {
                            reranker.set_restricted(false);
                            reranker.update_active_for_window(window, &text);
                        }
                        None => reranker.clear_active(),
                    }
                }
                return;
            };
            // Detect edits in readable oversized buffers without retaining them as drafts.
            let fingerprint = editable.map(|(_, text)| {
                let mut hash = DefaultHasher::new();
                text.hash(&mut hash);
                hash.finish()
            });
            if let Some(buffer) = &mut edits.current
                && (buffer.window, buffer.control_id, buffer.focus) == (window, control_id, focus)
                && buffer.peer == peer
                && buffer.dialog_title == dialog_title
            {
                buffer.observed_at = observed_at;
                if !suppressed && buffer.fingerprint != fingerprint {
                    buffer.fingerprint = fingerprint;
                    buffer.text = full_text;
                    buffer.seedable = true;
                    edits.edit_seq += 1;
                } else if suppressed {
                    edits.seen = edits.edit_seq;
                }
            } else {
                edits.seen = edits.edit_seq;
                edits.current = Some(EditableBuffer {
                    window,
                    focus,
                    control_id,
                    peer,
                    dialog_title,
                    observed_at,
                    text: if suppressed { None } else { full_text },
                    seedable: !suppressed,
                    fingerprint: if suppressed { None } else { fingerprint },
                });
            }
        }
        if let (Some(reranker), Some(update)) = (self.context_reranker(), reranker_update) {
            match update {
                Some(text) => {
                    reranker.set_restricted(false);
                    reranker.update_active_for_window(window, &text);
                }
                None => reranker.clear_active(),
            }
        }
    }

    pub(crate) fn publish_uia_non_editable(&self, _window: WindowKey) {
        let mut edits = self.editable.lock().unwrap();
        edits.current = None;
        edits.focused_control = None;
        edits.scope = None;
        edits.rime_settle_until = None;
        edits.seen = edits.edit_seq;
    }

    fn uia_scope(&self, target: InputFocus, now: Instant) -> Option<ObservedScope> {
        self.editable
            .lock()
            .unwrap()
            .scope
            .as_ref()
            .filter(|scope| scope.matches(target, now))
            .cloned()
    }

    fn uia_editable(
        &self,
        context: &RimeContext,
        focus: Option<usize>,
        now: Instant,
    ) -> Option<LiveText> {
        let edits = self.editable.lock().unwrap();
        let buffer = edits
            .current
            .as_ref()
            .filter(|b| b.seedable && b.matches(context, focus, now))?;
        Some(LiveText {
            text: buffer.text.clone()?,
            seq: edits.edit_seq,
            pending: edits.edit_seq != edits.seen,
        })
    }

    fn mark_uia_edit_seen(&self, window: WindowKey, seq: u64) {
        let mut edits = self.editable.lock().unwrap();
        if edits.current.as_ref().is_some_and(|b| b.window == window) {
            edits.seen = edits.seen.max(seq);
        }
    }

    fn invalidate_seed(&self, window: WindowKey) {
        let mut edits = self.editable.lock().unwrap();
        if let Some(buffer) = &mut edits.current
            && buffer.window == window
        {
            // Ignore an unchanged pre-clear sample on the following Ctrl+A replacement.
            buffer.seedable = false;
            edits.seen = edits.edit_seq;
        }
    }

    pub(crate) fn focused_control(
        &self,
        window: WindowKey,
        focus: Option<usize>,
        now: Instant,
    ) -> Option<u64> {
        let edits = self.editable.lock().unwrap();
        edits
            .focused_control
            .as_ref()
            .filter(|c| {
                c.window == window
                    && (c.focus == focus || c.focus.is_none() || focus.is_none())
                    && now.saturating_duration_since(c.observed_at) < UIA_CONTEXT_TTL
            })
            .map(|c| c.control_id)
            .or_else(|| {
                edits
                    .current
                    .as_ref()
                    .filter(|b| {
                        b.window == window
                            && (b.focus == focus || b.focus.is_none() || focus.is_none())
                            && now.saturating_duration_since(b.observed_at) < UIA_CONTEXT_TTL
                    })
                    .map(|b| b.control_id)
            })
    }

    pub(crate) fn has_fresh_uia(&self, window: WindowKey, now: Instant) -> bool {
        self.uia
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(key, context, at)| {
                context.access == Access::Normal
                    && *key == window
                    && now.saturating_duration_since(*at) < UIA_CONTEXT_TTL
            })
    }

    pub(crate) fn dialog_title(&self, window: WindowKey, now: Instant) -> Option<String> {
        let peer = self.peer_name(window, now);
        let uia = self.uia.lock().unwrap();
        let (_, context, observed) = uia.as_ref()?;
        if context.access != Access::Normal
            || (context.window_id, context.process_id) != window
            || now.saturating_duration_since(*observed) >= UIA_CONTEXT_TTL
        {
            return None;
        }
        dialog_scope_title(peer.as_deref().or(context.peer_name.as_deref()), context)
    }

    fn note_rime_edit(&self, window: WindowKey, now: Instant) {
        let mut edits = self.editable.lock().unwrap();
        let deadline = now + COMPOSING_UIA_SETTLE;
        edits.rime_settle_until = Some(match edits.rime_settle_until {
            Some((prev_window, prev_until)) if prev_window == window => {
                (window, prev_until.max(deadline))
            }
            _ => (window, deadline),
        });
    }

    pub(crate) fn is_editable_empty_since(
        &self,
        window: WindowKey,
        focus: Option<usize>,
        since: Instant,
        now: Instant,
    ) -> bool {
        let edits = self.editable.lock().unwrap();
        let in_rime_settle = |observed_at: Instant| {
            edits
                .rime_settle_until
                .is_some_and(|(w, until)| w == window && observed_at <= until)
        };
        if let Some(scope) = edits.scope.as_ref().filter(|s| {
            (s.window, s.focus) == (window, focus)
                && s.observed_at >= since
                && now.saturating_duration_since(s.observed_at) < UIA_CONTEXT_TTL
        }) {
            if in_rime_settle(scope.observed_at) {
                return false;
            }
            return scope.is_empty_editable() || scope.is_empty_current_line();
        }
        edits.current.as_ref().is_some_and(|b| {
            (b.window, b.focus) == (window, focus)
                && b.observed_at >= since
                && now.saturating_duration_since(b.observed_at) < UIA_CONTEXT_TTL
                && !in_rime_settle(b.observed_at)
                && b.text.as_deref().is_some_and(is_blank_text)
        })
    }

    pub(crate) fn uia_pause_gate(&self) -> UiaPauseGate {
        self.uia_pause.clone()
    }

    pub(crate) fn suppress_uia_edit(&self, window: WindowKey, until: Option<Instant>) {
        let mut edits = self.editable.lock().unwrap();
        match until {
            None => {
                edits.composing_window = Some(window);
                edits.uia_suppress_until = None;
                self.uia_pause.set_composing(window, true);
            }
            Some(deadline) => {
                if edits.composing_window == Some(window) {
                    edits.composing_window = None;
                }
                self.uia_pause.set_composing(window, false);
                edits.uia_suppress_until = Some(
                    edits
                        .uia_suppress_until
                        .map_or(deadline, |prev| prev.max(deadline)),
                );
            }
        }
        edits.seen = edits.edit_seq;
    }

    pub(crate) fn uia_suppressed(&self, window: WindowKey, now: Instant) -> bool {
        let edits = self.editable.lock().unwrap();
        edits.composing_window == Some(window)
            || edits.uia_suppress_until.is_some_and(|until| now <= until)
    }

    fn has_uia_edit(&self, window: WindowKey, now: Instant) -> bool {
        let edits = self.editable.lock().unwrap();
        if edits.composing_window == Some(window)
            || edits.uia_suppress_until.is_some_and(|until| now <= until)
        {
            return false;
        }
        edits.seen != edits.edit_seq
            && edits.current.as_ref().is_some_and(|b| {
                b.window == window && now.saturating_duration_since(b.observed_at) < UIA_CONTEXT_TTL
            })
    }

    fn take_uia_edit(
        &self,
        context: &RimeContext,
        focus: Option<usize>,
        now: Instant,
    ) -> Option<String> {
        let mut edits = self.editable.lock().unwrap();
        if edits.composing_window == Some((context.window_id, context.process_id))
            || edits.uia_suppress_until.is_some_and(|until| now <= until)
        {
            edits.seen = edits.edit_seq;
            return None;
        }
        if edits.seen == edits.edit_seq {
            return None;
        }
        let buffer = edits
            .current
            .as_ref()
            .filter(|b| b.matches(context, focus, now))?;
        // Crossing the message size limit also retires a previously visible translation.
        let text = buffer.text.clone().unwrap_or_default();
        edits.seen = edits.edit_seq;
        Some(text)
    }

    pub(crate) fn set_injecting(&self, injecting: bool) {
        let mut edits = self.editable.lock().unwrap();
        edits.injecting = injecting;
        edits.current = None;
        edits.scope = None;
        edits.rime_settle_until = None;
        edits.ignore_through = Some(Instant::now());
    }

    pub(crate) fn ignores_event(&self, received_at: Instant) -> bool {
        let edits = self.editable.lock().unwrap();
        edits.injecting || edits.ignore_through.is_some_and(|end| received_at <= end)
    }

    pub(crate) fn privacy_denied(&self, window: WindowKey, now: Instant) -> bool {
        self.uia
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(key, context, at)| {
                is_hard_privacy_denial(context.access)
                    && *key == window
                    && now.saturating_duration_since(*at) < UIA_CONTEXT_TTL
            })
    }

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
        // Blocked snapshots redact HWND/PID. Bind the veto to the foreground so
        // switching back from a password manager cannot invalidate another app's draft.
        let window = if context.access.blocked() && context.window_id == 0 {
            foreground_window()
        } else {
            (context.window_id, context.process_id)
        };
        *self.uia.lock().unwrap() = Some((window, context.clone(), now));
        if let Some(reranker) = self.context_reranker() {
            if is_hard_privacy_denial(context.access) {
                reranker.set_restricted(true);
            } else if context.access == Access::Normal {
                reranker.set_restricted(false);
            }
        }
    }

    pub(crate) fn publish_wechat(&self, window: WindowKey, peer: Option<String>) {
        let mut current = self.wechat.lock().unwrap();
        update_peer(&self.peers, window, peer.as_deref(), Instant::now());
        *current = peer.map(|peer| (window, peer));
    }

    fn observe_foreground(&self, window: WindowKey, focus: Option<usize>, now: Instant) {
        let mut edits = self.editable.lock().unwrap();
        if edits
            .current
            .as_ref()
            .is_some_and(|b| (b.window, b.focus) != (window, focus))
        {
            edits.current = None;
        }
        if edits
            .focused_control
            .as_ref()
            .is_some_and(|c| (c.window, c.focus) != (window, focus))
        {
            edits.focused_control = None;
        }
        if edits
            .scope
            .as_ref()
            .is_some_and(|s| (s.window, s.focus) != (window, focus))
        {
            edits.scope = None;
        }
        if edits.rime_settle_until.is_some_and(|(w, _)| w != window) {
            edits.rime_settle_until = None;
        }
        drop(edits);
        self.uia_pause.clear_if_not(window);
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
        let context = uia.as_ref().filter(|(key, context, observed)| {
            context.access == Access::Normal
                && *key == window
                && context.window_title == title
                && now.saturating_duration_since(*observed) < UIA_CONTEXT_TTL
        });
        let (peer_name, window_title) =
            context.map_or((peer.clone(), title.clone()), |(_, context, _)| {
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

fn is_hard_privacy_denial(access: Access) -> bool {
    matches!(
        access,
        Access::BlockedPassword | Access::BlockedProcess | Access::Elevated
    )
}

fn peers_conflict(previous: Option<&str>, current: Option<&str>) -> bool {
    matches!((previous, current), (Some(a), Some(b)) if a != b)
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

#[derive(Clone, Copy, PartialEq, Eq)]
struct InputFocus {
    window: WindowKey,
    hwnd: Option<usize>,
    control: Option<u64>,
}

impl InputFocus {
    fn foreground(sources: &RimeContextSources, now: Instant) -> Self {
        let window = foreground_window();
        let hwnd = focus_hwnd(window);
        sources.observe_foreground(window, hwnd, now);
        Self {
            window,
            hwnd,
            control: sources.focused_control(window, hwnd, now),
        }
    }

    fn still_current(self) -> bool {
        foreground_window() == self.window && focus_hwnd(self.window) == self.hwnd
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FallbackSelection {
    window: WindowKey,
    focus: Option<usize>,
    peer: Option<String>,
    dialog_title: Option<String>,
    text: String,
    anchor: AnchorRect,
}

#[derive(Default)]
struct PipeDraft {
    composer: RimeComposerEngine,
    approved_focus: Option<usize>,
    approved_control: Option<u64>,
    approved_dialog_title: Option<String>,
    approved_anchor: Option<AnchorRect>,
    // An intercepted Enter retains its draft until send succeeds, another edit or blur.
    deferred: bool,
    uia_changed_at: Option<Instant>,
    last_rime_input_at: Option<Instant>,
    was_left_down: bool,
    blind_click_reset: bool,
    lua_composing: Option<WindowKey>,
    fallback_composing: bool,
    reported_composing: bool,
    fallback_selection: Option<FallbackSelection>,
    translation: ScopeTranslation,
    reranker: Option<Arc<ContextReranker>>,
}

#[derive(Clone, PartialEq, Eq)]
struct ScopeTarget {
    focus: InputFocus,
    control: Option<u64>,
    peer: Option<String>,
    dialog_title: Option<String>,
}

impl ScopeTarget {
    fn compatible_with(&self, next: &Self, fresh_uia: bool, allow_control_drop: bool) -> bool {
        if self.focus.window != next.focus.window || self.focus.hwnd != next.focus.hwnd {
            return false;
        }
        let focus_ctrl_ok = match (self.focus.control, next.focus.control) {
            (None, _) => true,
            (Some(a), Some(b)) => a == b,
            (Some(_), None) => allow_control_drop && !fresh_uia,
        };
        let scope_ctrl_ok = match (self.control, next.control) {
            (None, _) => true,
            (Some(a), Some(b)) => a == b,
            (Some(_), None) => allow_control_drop && !fresh_uia,
        };
        let peer_ok = match (self.peer.as_deref(), next.peer.as_deref()) {
            (Some(a), Some(b)) => a == b,
            (None, _) => true,
            (Some(_), None) => !fresh_uia,
        };
        let title_ok = self.peer.is_some()
            || next.peer.is_some()
            || self.dialog_title.is_none()
            || next.dialog_title.is_none()
            || self.dialog_title == next.dialog_title;
        focus_ctrl_ok && scope_ctrl_ok && peer_ok && title_ok
    }

    fn merge(&mut self, next: &Self) {
        if self.focus.control.is_none() {
            self.focus.control = next.focus.control;
        }
        if self.control.is_none() {
            self.control = next.control;
        }
        if self.peer.is_none() && next.peer.is_some() {
            self.peer.clone_from(&next.peer);
            self.dialog_title = None;
        } else if self.peer.is_none() && self.dialog_title.is_none() {
            self.dialog_title.clone_from(&next.dialog_title);
        }
    }
}

#[derive(Default)]
struct ScopeTranslation {
    target: Option<ScopeTarget>,
    active: Option<TranslatePayload>,
    selection_anchor: Option<[i32; 4]>,
    edited: bool,
    last_rime_edit: Option<Instant>,
    pending_edit: Option<(Instant, InputFocus, Option<u64>)>,
}

impl ScopeTranslation {
    #[allow(clippy::too_many_arguments)]
    fn update(
        &mut self,
        target: InputFocus,
        scope: Option<&ObservedScope>,
        peer: Option<String>,
        dialog_title: Option<String>,
        draft: Option<&str>,
        edited: bool,
        dragging: bool,
    ) -> Option<Option<TranslatePayload>> {
        let key = ScopeTarget {
            focus: target,
            control: scope.and_then(|s| s.control),
            peer,
            dialog_title,
        };
        let previous = self.active.clone();
        let allow_control_drop = scope.is_some_and(|s| s.scope.editable);
        if let Some(existing) = &mut self.target {
            if existing.compatible_with(&key, false, allow_control_drop) {
                existing.merge(&key);
            } else {
                self.target = Some(key);
                self.active = None;
                self.selection_anchor = None;
                self.edited = false;
            }
        } else {
            self.target = Some(key);
        }
        if scope.is_some_and(ObservedScope::is_empty_editable) {
            self.active = None;
            self.selection_anchor = None;
            return (previous != self.active).then(|| self.active.clone());
        }
        let is_editable = scope.is_none_or(|s| s.scope.editable);
        self.edited |= edited && is_editable;
        let selected = scope.and_then(ObservedScope::selection);
        let was_selected = self
            .active
            .as_ref()
            .is_some_and(|p| p.kind != TranslateScopeKind::EditableCurrentLine);
        if dragging && (selected.is_some() || was_selected) {
            return (previous != self.active).then(|| self.active.clone());
        }
        let full_text = if let Some(scope) = scope {
            // A missing complete UIA buffer identifies an oversized document.
            scope.full_text.clone()
        } else {
            draft
                .filter(|text| is_translatable_uia_buffer(text))
                .map(str::to_owned)
        };
        let multiline = scope.is_some_and(|s| s.scope.multiline)
            || full_text.as_ref().is_some_and(|full| full.contains('\n'));
        self.selection_anchor = scope
            .filter(|_| selected.is_some())
            .and_then(|s| s.scope.anchor);
        if let Some(text) = selected {
            self.active = Some(TranslatePayload {
                kind: if is_editable {
                    TranslateScopeKind::EditableSelection
                } else {
                    TranslateScopeKind::ReadOnlySelection
                },
                text: text.into(),
                full_text: is_editable.then_some(full_text).flatten(),
                multiline: is_editable && multiline,
            });
        } else if is_editable && self.edited && (edited || was_selected) {
            let line = match scope.and_then(|s| s.scope.current_line.as_deref()) {
                Some(line) => (!is_blank_text(line) && line.len() <= 4096).then_some(line),
                None => draft
                    .and_then(|text| text.rsplit('\n').next())
                    .filter(|line| !is_blank_text(line) && line.len() <= 4096),
            };
            self.active =
                line.map(|line| TranslatePayload::current_line(line, full_text, multiline));
        } else if was_selected || !is_editable {
            self.active = None;
        }
        (previous != self.active).then(|| self.active.clone())
    }
}

fn left_button_down() -> bool {
    unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0 }
}

fn cursor_in_host_process(target_pid: u32) -> bool {
    if target_pid == 0 || target_pid == std::process::id() {
        return false;
    }
    unsafe {
        let mut point = POINT::default();
        if GetCursorPos(&mut point).is_err() {
            return false;
        }
        let hwnd = WindowFromPoint(point);
        if hwnd.is_invalid() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        pid == target_pid && pid != std::process::id()
    }
}

enum Edit {
    Rime(RimePipeEvent),
    Uia,
}

impl PipeDraft {
    fn with_reranker(reranker: Option<Arc<ContextReranker>>) -> Self {
        Self {
            reranker,
            ..Self::default()
        }
    }

    fn sync_reranker_active(&self, window: WindowKey, scope: Option<&ObservedScope>) {
        let Some(reranker) = self.reranker.as_ref() else {
            return;
        };
        let draft = self.composer.draft_text().filter(|t| !t.trim().is_empty());
        let current_line = scope
            .filter(|s| s.scope.editable)
            .and_then(|s| s.scope.current_line.as_deref())
            .filter(|t| !t.trim().is_empty());
        let text = match (draft, current_line) {
            (Some(d), Some(line))
                if scope.is_some_and(|s| s.full_text.is_none()) && !d.contains(line) =>
            {
                if line.ends_with(d) { line } else { d }
            }
            (Some(d), _) => d,
            (None, Some(line)) => line,
            (None, None) => {
                reranker.clear_active();
                return;
            }
        };
        reranker.set_restricted(false);
        reranker.update_active_for_window(window, text);
    }

    fn is_composing(&self, window: WindowKey) -> bool {
        self.lua_composing == Some(window) || self.fallback_composing
    }

    fn sync_composing(&mut self, window: WindowKey, bridge: Option<&dyn RimeTranslateBridge>) {
        let active = self.is_composing(window);
        if active != self.reported_composing {
            self.reported_composing = active;
            if let Some(bridge) = bridge {
                bridge.set_composing(active);
            }
        }
    }

    fn set_lua_composing(
        &mut self,
        window: WindowKey,
        active: bool,
        sources: &RimeContextSources,
        now: Instant,
        bridge: Option<&dyn RimeTranslateBridge>,
    ) {
        if active {
            self.lua_composing = Some(window);
            self.fallback_selection = None;
            sources.suppress_uia_edit(window, None);
        } else {
            self.lua_composing = None;
            sources.suppress_uia_edit(window, Some(now + COMPOSING_UIA_SETTLE));
        }
        self.sync_composing(window, bridge);
    }

    fn set_fallback_selection(
        &mut self,
        target: InputFocus,
        sources: &RimeContextSources,
        now: Instant,
        text: String,
        anchor: AnchorRect,
    ) {
        let peer = sources.peer_name(target.window, now);
        let dialog_title = if peer.is_none() {
            sources.dialog_title(target.window, now)
        } else {
            None
        };
        self.translation.last_rime_edit = None;
        self.fallback_selection = Some(FallbackSelection {
            window: target.window,
            focus: target.hwnd,
            peer,
            dialog_title,
            text,
            anchor,
        });
    }

    fn clear_fallback_selection(&mut self, bridge: Option<&dyn RimeTranslateBridge>) {
        if self.fallback_selection.take().is_some()
            && self
                .translation
                .active
                .as_ref()
                .is_some_and(|p| p.kind == TranslateScopeKind::ReadOnlySelection)
        {
            self.translation.active = None;
            self.translation.selection_anchor = None;
            if let Some(bridge) = bridge {
                bridge.on_clear();
            }
        }
    }

    fn clear_composing(
        &mut self,
        window: WindowKey,
        sources: &RimeContextSources,
        now: Instant,
        bridge: Option<&dyn RimeTranslateBridge>,
    ) {
        let was_composing = self.lua_composing.is_some() || self.fallback_composing;
        self.lua_composing = None;
        self.fallback_composing = false;
        if was_composing {
            sources.suppress_uia_edit(window, Some(now + COMPOSING_UIA_SETTLE));
        }
        self.sync_composing(window, bridge);
    }

    fn hide(&mut self, bridge: Option<&dyn RimeTranslateBridge>) {
        self.approved_dialog_title = None;
        self.approved_anchor = None;
        self.fallback_selection = None;
        self.translation = ScopeTranslation::default();
        self.deferred = false;
        self.uia_changed_at = None;
        self.blind_click_reset = false;
        if let Some(bridge) = bridge {
            bridge.on_clear();
        }
    }

    fn clear_window_state(
        &mut self,
        window: WindowKey,
        extra_window: Option<WindowKey>,
        sources: &RimeContextSources,
        now: Instant,
        bridge: Option<&dyn RimeTranslateBridge>,
    ) {
        self.composer.clear_window(window);
        sources.invalidate_seed(window);
        if let Some(other) = extra_window
            && other != window
        {
            self.composer.clear_window(other);
            sources.invalidate_seed(other);
        }
        self.clear_composing(window, sources, now, bridge);
        if let Some(reranker) = &self.reranker {
            reranker.clear_active();
        }
        self.hide(bridge);
    }

    fn handle_resync(
        &mut self,
        target: InputFocus,
        sources: &RimeContextSources,
        now: Instant,
        bridge: Option<&dyn RimeTranslateBridge>,
    ) {
        self.fallback_selection = None;
        if let Some(scope) = sources
            .uia_scope(target, now)
            .filter(|s| s.scope.editable && s.full_text.is_some())
        {
            self.composer.reset_caret();
            self.translation.pending_edit = Some((now, target, scope.control));
        } else {
            self.composer.clear_window(target.window);
            if let Some(reranker) = &self.reranker {
                reranker.clear_active();
            }
            self.hide(bridge);
        }
    }

    fn observe_mouse_click(
        &mut self,
        target: InputFocus,
        sources: &RimeContextSources,
        now: Instant,
        left_down: bool,
        in_host_process: bool,
    ) {
        let clicked = left_down && !self.was_left_down;
        self.was_left_down = left_down;
        if clicked
            && in_host_process
            && self.composer.draft_text().is_some()
            && sources
                .uia_scope(target, now)
                .and_then(|s| s.full_text)
                .is_none()
        {
            self.blind_click_reset = true;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_terminal(
        &mut self,
        event: RimePipeEvent,
        target: InputFocus,
        window: WindowKey,
        reply: Option<mpsc::SyncSender<bool>>,
        sources: &RimeContextSources,
        deduper: &Mutex<RecentRimeDeduper>,
        bridge: Option<&dyn RimeTranslateBridge>,
        now: Instant,
        inspect: impl Fn() -> Option<InspectedWindow>,
        still_current: impl Fn() -> bool,
        mut on_commit: impl FnMut(NewCommit) -> Result<()>,
    ) -> Result<()> {
        let composing =
            self.is_composing(window) || crate::translate_hud::weasel_candidate_visible();
        self.fallback_selection = None;
        self.clear_composing(window, sources, now, bridge);
        // A waiting IME can hold the host UI thread. When there is no
        // active draft, Enter cannot be intercepted — release the IME
        // immediately before any blocking UIA COM inspect().
        let mut reply = reply;
        if event.op == RimeOp::Enter
            && self.composer.context().is_none()
            && let Some(tx) = reply.take()
        {
            let _ = tx.send(false);
        }
        // Only reuse the approval for this active draft and the same
        // focused control without invoking blocking UIA COM inspect()
        // before reply.send().
        let cached_approval = reply.is_some() && self.composer.context().is_some();
        let cached_inspected = if cached_approval {
            self.composer.context().map(|active| InspectedWindow {
                app: active.app.clone(),
                title: window_title(window),
                anchor: self.approved_anchor,
            })
        } else {
            None
        };
        // A menu paste can be observed between the last poll and Enter.
        // Consume it under cached/fresh inspection before deciding which text to send.
        if event.op == RimeOp::Enter
            && reply.is_some()
            && !self.deferred
            && !composing
            && sources.has_uia_edit(window, now)
        {
            self.edit(
                Edit::Uia,
                target,
                sources,
                deduper,
                bridge,
                now,
                || {
                    if cached_approval {
                        cached_inspected.clone()
                    } else {
                        inspect()
                    }
                },
                || None,
            );
        }
        let inspected = if cached_approval {
            cached_inspected
        } else {
            inspect()
        };
        let Some(inspected) =
            inspected.filter(|_| still_current() && !sources.privacy_denied(window, now))
        else {
            self.composer.clear_window(window);
            self.reject(target, sources, bridge);
            return Ok(());
        };
        let context = self.context(target, &inspected, sources, now, bridge);
        let draft = self.composer.draft_text().unwrap_or("");
        if event.op == RimeOp::Enter {
            let intercept = bridge.is_some_and(|b| {
                !composing
                    && !sources.uia_scope(target, now).is_some_and(|scope| {
                        scope.selection().is_some() || scope.full_text.is_none()
                    })
                    && b.should_intercept_enter(window, &context, draft)
            });
            let intercepted = reply.is_some_and(|reply| reply.send(intercept).is_ok() && intercept);
            // Answer before querying UIA, so the IME can release the UI
            // thread. A shared native HWND alone cannot authorize sending
            // or storing a draft after focus moves to a password field.
            if cached_approval {
                let Some(current) = inspect() else {
                    self.composer.clear_window(window);
                    self.reject(target, sources, bridge);
                    return Ok(());
                };
                let current = sources.resolve(window, current.app, current.title, Instant::now());
                if !current.same_scope(&context) {
                    self.clear_window_state(window, None, sources, now, bridge);
                    return Ok(());
                }
            }
            if intercepted && let Some(bridge) = bridge {
                self.deferred = true;
                if let Some(reranker) = &self.reranker {
                    if !draft.trim().is_empty() {
                        reranker.record_commit(draft);
                    }
                    reranker.clear_active();
                }
                deduper.lock().unwrap().record_clear(&context.app, now);
                bridge.request_send_translation(
                    window,
                    context,
                    draft.to_owned(),
                    inspected.anchor,
                );
                return Ok(());
            }
        } else {
            let mut deduper = deduper.lock().unwrap();
            deduper.record(&context.app, draft, now);
            deduper.record_clear(&context.app, now);
        }
        sources.invalidate_seed(window);
        self.hide(bridge);
        let commit = self
            .composer
            .ingest_focused(context, event, target.hwnd, now);
        // Ensure no earlier suspended tuple for this window survives Enter/Clear/Cancel.
        self.composer.clear_window(window);
        if let Some(mut commit) = commit {
            if let Some(reranker) = &self.reranker {
                reranker.record_commit(&commit.text);
                reranker.clear_active();
            }
            deduper
                .lock()
                .unwrap()
                .record(&commit.app, &commit.text, now);
            commit.dwell_ms = sources.record_commit_dwell(window, commit.peer_name.as_deref(), now);
            on_commit(commit)?;
        } else if let Some(reranker) = &self.reranker {
            reranker.clear_active();
        }
        Ok(())
    }

    fn suspend(&mut self, now: Instant, bridge: Option<&dyn RimeTranslateBridge>) {
        self.composer.suspend(self.approved_focus, now);
        if let Some(reranker) = &self.reranker {
            reranker.clear_active();
        }
        self.hide(bridge);
    }

    fn observe(
        &mut self,
        target: InputFocus,
        sources: &RimeContextSources,
        now: Instant,
        bridge: Option<&dyn RimeTranslateBridge>,
    ) {
        self.composer.expire(now);
        if let Some(window) = self.lua_composing
            && window != target.window
        {
            self.lua_composing = None;
            sources.suppress_uia_edit(window, Some(now + COMPOSING_UIA_SETTLE));
            self.sync_composing(target.window, bridge);
        }
        if let Some((context, focus)) = bridge.and_then(RimeTranslateBridge::take_draft_reset) {
            if self.approved_focus == focus
                && self
                    .composer
                    .context()
                    .is_some_and(|active| active.same_scope(&context))
            {
                self.composer.clear_scope(Some(&context), focus);
                if let Some(reranker) = &self.reranker {
                    reranker.clear_active();
                }
                self.hide(bridge);
            } else {
                self.composer.forget_suspended(&context, focus);
            }
        }
        let Some(active) = self.composer.context() else {
            if sources.privacy_denied(target.window, now) {
                self.composer.reject_focus(target.window, target.hwnd);
                if let Some(reranker) = &self.reranker {
                    reranker.set_restricted(true);
                }
                self.hide(bridge);
            }
            return;
        };
        let same_target = target.window == (active.window_id, active.process_id)
            && (target.hwnd == self.approved_focus || target.hwnd.is_none());
        if same_target && sources.privacy_denied(target.window, now) {
            self.reject(target, sources, bridge);
        } else if !same_target
            || matches!(
                (self.approved_control, target.control),
                (Some(old), Some(new)) if old != new
            )
        {
            self.suspend(now, bridge);
        } else {
            let active_peer = active.peer_name.clone();
            let active_app = active.app.clone();
            let updated =
                sources.resolve(target.window, active_app, window_title(target.window), now);
            let peer_changed = peers_conflict(active_peer.as_deref(), updated.peer_name.as_deref())
                || (active_peer.is_some()
                    && updated.peer_name.is_none()
                    && sources.has_fresh_uia(target.window, now));
            let live_title = if active_peer.is_none() && updated.peer_name.is_none() {
                sources.dialog_title(target.window, now)
            } else {
                None
            };
            let title_changed = self.approved_dialog_title.is_some()
                && live_title.is_some()
                && self.approved_dialog_title != live_title;
            if peer_changed || title_changed {
                self.suspend(now, bridge);
            } else {
                if active_peer.is_none()
                    && let Some(peer) = updated.peer_name.clone()
                {
                    self.composer.adopt_peer(peer.clone());
                    if let Some(saved) = &mut self.translation.target {
                        saved.peer = Some(peer);
                        saved.dialog_title = None;
                    }
                    self.approved_dialog_title = None;
                    if let Some(bridge) = bridge {
                        bridge.update_context(target.window, &updated);
                    }
                }
                if target.control.is_some() {
                    self.approved_control = target.control;
                }
                if self.approved_dialog_title.is_none() {
                    self.approved_dialog_title = live_title;
                }
            }
        }
    }

    fn reject(
        &mut self,
        target: InputFocus,
        sources: &RimeContextSources,
        bridge: Option<&dyn RimeTranslateBridge>,
    ) {
        self.composer.reject_focus(target.window, target.hwnd);
        if let Some(reranker) = &self.reranker {
            reranker.set_restricted(true);
        }
        sources.invalidate_seed(target.window);
        self.clear_composing(target.window, sources, Instant::now(), bridge);
        self.hide(bridge);
    }

    fn context(
        &mut self,
        target: InputFocus,
        inspected: &InspectedWindow,
        sources: &RimeContextSources,
        now: Instant,
        bridge: Option<&dyn RimeTranslateBridge>,
    ) -> RimeContext {
        let mut context = sources.resolve(
            target.window,
            inspected.app.clone(),
            inspected.title.clone(),
            now,
        );
        if let Some(active) = self.composer.context() {
            if (active.window_id, active.process_id) != target.window
                || peers_conflict(active.peer_name.as_deref(), context.peer_name.as_deref())
                || (active.peer_name.is_some()
                    && context.peer_name.is_none()
                    && sources.has_fresh_uia(target.window, now))
            {
                self.suspend(now, bridge);
            } else if active.peer_name.is_none()
                && let Some(peer) = context.peer_name.clone()
            {
                self.composer.adopt_peer(peer.clone());
                if let Some(saved) = &mut self.translation.target {
                    saved.peer = Some(peer);
                    saved.dialog_title = None;
                }
                self.approved_dialog_title = None;
                if let Some(bridge) = bridge {
                    bridge.update_context(target.window, &context);
                }
            } else if active.peer_name.is_some() && context.peer_name.is_none() {
                context.peer_name = active.peer_name.clone();
            }
        }
        self.approved_focus = target.hwnd;
        if target.control.is_some() || self.composer.context().is_none() {
            self.approved_control = target.control;
        }
        self.approved_dialog_title = if context.peer_name.is_none() {
            sources.dialog_title(target.window, now)
        } else {
            None
        };
        context
    }

    #[allow(clippy::too_many_arguments)]
    fn edit(
        &mut self,
        edit: Edit,
        target: InputFocus,
        sources: &RimeContextSources,
        deduper: &Mutex<RecentRimeDeduper>,
        bridge: Option<&dyn RimeTranslateBridge>,
        now: Instant,
        inspect: impl Fn() -> Option<InspectedWindow>,
        read_paste: impl FnOnce() -> Option<String>,
    ) {
        if bridge.is_some_and(RimeTranslateBridge::is_injecting)
            || self.deferred && matches!(edit, Edit::Uia)
        {
            return;
        }
        self.fallback_selection = None;
        let Some(inspected) = inspect().filter(|_| !sources.privacy_denied(target.window, now))
        else {
            self.reject(target, sources, bridge);
            return;
        };
        if bridge.is_some_and(RimeTranslateBridge::is_injecting) {
            return;
        }
        let scope = sources.uia_scope(target, now);
        if scope.as_ref().is_some_and(|s| !s.scope.editable) {
            return;
        }
        let context = self.context(target, &inspected, sources, now, bridge);
        let from_rime = matches!(edit, Edit::Rime(_));
        let is_backspace = matches!(&edit, Edit::Rime(event) if event.op == RimeOp::Backspace);
        match edit {
            Edit::Uia => {
                let Some(text) = sources.take_uia_edit(&context, target.hwnd, now) else {
                    return;
                };
                self.blind_click_reset = false;
                if is_blank_text(&text) {
                    self.composer.clear_scope(Some(&context), target.hwnd);
                } else if !self
                    .composer
                    .sync_from_uia_edit(context.clone(), &text, target.hwnd)
                {
                    return;
                }
                self.uia_changed_at = Some(now);
            }
            Edit::Rime(mut event) => {
                self.deferred = false;
                self.last_rime_input_at = Some(now);
                let paste = event.op == RimeOp::Paste;
                let mut live = sources.uia_editable(&context, target.hwnd, now);
                if paste
                    && let Some(snapshot) = &mut live
                    && snapshot.text.contains("\r\n")
                {
                    snapshot.text = snapshot.text.replace("\r\n", "\n");
                }
                let live_text = live.as_ref().map(|s| s.text.as_str());
                let pending = live.as_ref().is_some_and(|s| s.pending);
                if matches!(
                    event.op,
                    RimeOp::Commit
                        | RimeOp::Ascii
                        | RimeOp::Pair
                        | RimeOp::PairUpgrade
                        | RimeOp::Paste
                ) && self.blind_click_reset
                    && live_text.is_none()
                {
                    self.composer.clear_window(target.window);
                    self.blind_click_reset = false;
                }
                let seed_needed = self.composer.draft_text().is_none();
                if paste {
                    self.composer
                        .restore_or_seed(&context, target.hwnd, live_text, now);
                    let Some(text) = read_paste() else {
                        if inspect().is_none() {
                            self.reject(target, sources, bridge);
                        }
                        return;
                    };
                    if bridge.is_some_and(RimeTranslateBridge::is_injecting) {
                        return;
                    }
                    event.op = RimeOp::Commit;
                    event.text = text;
                }
                let active = self.composer.draft_text();
                let previous =
                    active.or_else(|| self.composer.suspended_text(&context, target.hwnd, now));
                let just_synced = self
                    .uia_changed_at
                    .take()
                    .is_some_and(|at| now.saturating_duration_since(at) < POLL);
                let merged = match (event.op, live_text) {
                    (RimeOp::Commit | RimeOp::Ascii, Some(text))
                        if self.composer.caret_from_end() == 0
                            && (seed_needed
                                || pending && active != Some(text)
                                || just_synced
                                    && active == Some(text)
                                    && text.ends_with(&event.text)) =>
                    {
                        Some(reconcile_uia_with_commit(text, &event.text))
                    }
                    (RimeOp::Backspace, Some(text))
                        if self.composer.caret_from_end() == 0
                            && previous.is_some_and(|before| {
                                before
                                    .char_indices()
                                    .next_back()
                                    .is_some_and(|(i, _)| &before[..i] == text)
                            })
                            && (active.is_none() || pending) =>
                    {
                        Some(text.to_owned())
                    }
                    _ => None,
                };
                if matches!(
                    event.op,
                    RimeOp::Commit | RimeOp::Pair | RimeOp::PairUpgrade
                ) {
                    deduper
                        .lock()
                        .unwrap()
                        .record(&context.app, &event.text, now);
                }
                let is_direct_insert = matches!(
                    event.op,
                    RimeOp::Commit | RimeOp::Ascii | RimeOp::Pair | RimeOp::PairUpgrade
                );
                let was_merged = merged.is_some();
                if let Some(text) = merged {
                    self.composer
                        .sync_from_uia_edit(context.clone(), &text, target.hwnd);
                } else {
                    self.composer
                        .restore_or_seed(&context, target.hwnd, live_text, now);
                    self.composer
                        .ingest_focused(context.clone(), event, target.hwnd, now);
                }
                if let Some(live) = live
                    && (was_merged || self.composer.draft_text() == Some(live.text.as_str()))
                {
                    sources.mark_uia_edit_seen(target.window, live.seq);
                }
                if !self.is_composing(target.window)
                    && is_direct_insert
                    && self
                        .composer
                        .draft_text()
                        .is_some_and(|text| !is_blank_text(text))
                {
                    sources.note_rime_edit(target.window, now);
                }
            }
        }
        if is_backspace
            && self.composer.draft_text().is_none_or(is_blank_text)
            && scope.as_ref().is_none_or(|s| {
                s.full_text.as_deref().is_some_and(|full| {
                    is_blank_text(full)
                        || full
                            .chars()
                            .filter(|&c| crate::rime::effective_char(c))
                            .count()
                            <= 1
                })
            })
        {
            self.composer.clear_scope(Some(&context), target.hwnd);
            if let Some(reranker) = &self.reranker {
                reranker.clear_active();
            }
            self.translation.active = None;
            self.translation.selection_anchor = None;
            self.translation.pending_edit = None;
            if let Some(bridge) = bridge {
                bridge.on_clear();
            }
            return;
        }
        self.sync_reranker_active(target.window, scope.as_ref());
        self.approved_anchor = inspected.anchor;
        if from_rime
            && scope
                .as_ref()
                .is_some_and(|s| s.full_text.is_none() || s.scope.multiline)
        {
            // The key hint may arrive before the host updates its UIA range.
            self.translation.pending_edit =
                Some((now, target, scope.as_ref().and_then(|s| s.control)));
        } else {
            self.translation.pending_edit = None;
            self.translation.last_rime_edit = from_rime.then_some(now);
            let translation_scope = (!from_rime).then_some(scope.as_ref()).flatten();
            self.update_translation(
                target,
                translation_scope,
                &context,
                inspected.anchor,
                true,
                left_button_down(),
                bridge,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn update_translation(
        &mut self,
        target: InputFocus,
        scope: Option<&ObservedScope>,
        context: &RimeContext,
        anchor: Option<AnchorRect>,
        edited: bool,
        dragging: bool,
        bridge: Option<&dyn RimeTranslateBridge>,
    ) {
        let Some(bridge) = bridge else { return };
        let draft = self
            .composer
            .context()
            .filter(|active| active.same_scope(context))
            .and_then(|_| self.composer.draft_text());
        let peer = scope
            .and_then(|s| s.peer.clone())
            .or_else(|| context.peer_name.clone());
        let dialog_title = if peer.is_some() {
            None
        } else {
            scope.and_then(|s| s.dialog_title.clone())
        };
        let previous_anchor = self.translation.selection_anchor;
        let change =
            self.translation
                .update(target, scope, peer, dialog_title, draft, edited, dragging);
        let selection_anchor =
            self.translation
                .selection_anchor
                .map(|[left, top, right, bottom]| AnchorRect {
                    left,
                    top,
                    right,
                    bottom,
                });
        let anchor = match self.translation.active.as_ref().map(|p| p.kind) {
            Some(TranslateScopeKind::ReadOnlySelection) => selection_anchor,
            Some(TranslateScopeKind::EditableSelection) => selection_anchor.or(anchor),
            _ => anchor,
        };
        match change {
            Some(Some(payload)) => {
                bridge.on_draft_changed(target.window, context, &payload, anchor)
            }
            Some(None) => bridge.on_clear(),
            None if self.translation.selection_anchor != previous_anchor => {
                bridge.update_anchor(target.window, context, anchor);
            }
            None => {}
        }
    }

    #[cfg(test)]
    fn poll_translation(
        &mut self,
        target: InputFocus,
        sources: &RimeContextSources,
        now: Instant,
        bridge: Option<&dyn RimeTranslateBridge>,
        inspect: impl FnOnce() -> Option<InspectedWindow>,
    ) {
        self.poll_translation_checked(target, sources, now, bridge, || {
            inspect().map_or(InspectOutcome::Denied, InspectOutcome::Approved)
        });
    }

    fn poll_translation_checked(
        &mut self,
        target: InputFocus,
        sources: &RimeContextSources,
        now: Instant,
        bridge: Option<&dyn RimeTranslateBridge>,
        inspect: impl FnOnce() -> InspectOutcome,
    ) {
        let Some(bridge) = bridge.filter(|_| !self.deferred) else {
            return;
        };
        if sources.privacy_denied(target.window, now) {
            self.fallback_selection = None;
            if self.translation.active.is_some() {
                bridge.on_clear();
            }
            self.translation = ScopeTranslation::default();
            return;
        }
        let uia_scope = sources.uia_scope(target, now);
        let scope_control = uia_scope.as_ref().and_then(|scope| scope.control);
        let peer = uia_scope
            .as_ref()
            .and_then(|scope| scope.peer.clone())
            .or_else(|| sources.peer_name(target.window, now));
        let dialog_title = if peer.is_some() {
            None
        } else {
            uia_scope
                .as_ref()
                .and_then(|scope| scope.dialog_title.clone())
                .or_else(|| sources.dialog_title(target.window, now))
        };
        let fresh_uia = sources.has_fresh_uia(target.window, now);
        if uia_scope
            .as_ref()
            .and_then(ObservedScope::selection)
            .is_some()
        {
            // Native UIA TextPattern selection supersedes any clipboard fallback.
            self.fallback_selection = None;
        } else if let Some(fb) = self.fallback_selection.as_mut() {
            let same_window = fb.window == target.window;
            let same_focus = fb.focus == target.hwnd || fb.focus.is_none() || target.hwnd.is_none();
            let peer_ok = !(peers_conflict(fb.peer.as_deref(), peer.as_deref())
                || (fb.peer.is_some() && peer.is_none() && fresh_uia));
            let title_ok = fb.peer.is_some()
                || peer.is_some()
                || fb.dialog_title.is_none()
                || dialog_title.is_none()
                || fb.dialog_title == dialog_title;
            if !same_window || !same_focus || !peer_ok || !title_ok {
                self.fallback_selection = None;
            } else if fb.peer.is_none() && peer.is_some() {
                fb.peer.clone_from(&peer);
                fb.dialog_title = None;
            } else if fb.peer.is_none() && fb.dialog_title.is_none() {
                fb.dialog_title.clone_from(&dialog_title);
            }
        }
        let scope = if let Some(fb) = self.fallback_selection.as_ref() {
            Some(ObservedScope {
                window: target.window,
                focus: target.hwnd,
                control: scope_control,
                peer: peer.clone(),
                dialog_title: dialog_title.clone(),
                observed_at: now,
                scope: FocusTextScope {
                    editable: false,
                    selection: Some(fb.text.clone()),
                    current_line: None,
                    multiline: fb.text.contains('\n'),
                    anchor: Some([
                        fb.anchor.left,
                        fb.anchor.top,
                        fb.anchor.right,
                        fb.anchor.bottom,
                    ]),
                },
                full_text: None,
            })
        } else {
            uia_scope
        };
        let current_target = ScopeTarget {
            focus: target,
            control: scope_control,
            peer,
            dialog_title,
        };
        let allow_control_drop = scope.as_ref().is_some_and(|s| s.scope.editable)
            && self.composer.draft_text().is_some()
            && !self.translation.active.as_ref().is_some_and(|active| {
                active.full_text.is_none() || active.kind != TranslateScopeKind::EditableCurrentLine
            });
        let switched_non_editable = self
            .translation
            .active
            .as_ref()
            .is_some_and(|p| p.kind == TranslateScopeKind::EditableCurrentLine)
            && scope.as_ref().is_some_and(|s| !s.scope.editable);
        if self.translation.target.as_ref().is_some_and(|previous| {
            !previous.compatible_with(&current_target, fresh_uia, allow_control_drop)
        }) || switched_non_editable
        {
            self.translation = ScopeTranslation::default();
            bridge.on_clear();
        } else if let Some(previous) = &mut self.translation.target {
            previous.merge(&current_target);
        }
        if let Some(rime_at) = self.translation.last_rime_edit
            && scope.as_ref().is_some_and(|s| s.observed_at <= rime_at)
        {
            return;
        }
        self.translation.last_rime_edit = None;
        let has_pending = self
            .translation
            .pending_edit
            .is_some_and(|(at, focus, control)| {
                focus.window == target.window
                    && focus.hwnd == target.hwnd
                    && !matches!((focus.control, target.control), (Some(a), Some(b)) if a != b)
                    && !matches!((control, scope_control), (Some(a), Some(b)) if a != b)
                    && (scope.as_ref().is_some_and(|s| s.observed_at >= at)
                        || now.saturating_duration_since(at) >= Duration::from_millis(150))
            });
        if self.is_composing(target.window)
            || (!has_pending
                && sources.uia_suppressed(
                    target.window,
                    scope.as_ref().map_or(now, |scope| scope.observed_at),
                ))
        {
            return;
        }
        let edited = has_pending;
        if (self.translation.pending_edit.is_none() || edited)
            && self.translation.active.is_some()
            && scope
                .as_ref()
                .is_some_and(|s| s.is_empty_editable() || s.is_empty_current_line())
        {
            if scope.as_ref().is_some_and(ObservedScope::is_empty_editable)
                && self
                    .composer
                    .context()
                    .is_some_and(|active| (active.window_id, active.process_id) == target.window)
            {
                self.composer.clear_scope(None, target.hwnd);
                if let Some(reranker) = &self.reranker {
                    reranker.clear_active();
                }
            }
            self.translation.active = None;
            self.translation.selection_anchor = None;
            self.translation.pending_edit = None;
            bridge.on_clear();
            return;
        }
        let selection = scope.as_ref().and_then(ObservedScope::selection);
        let prior_selection = self
            .translation
            .active
            .as_ref()
            .filter(|p| p.kind != TranslateScopeKind::EditableCurrentLine)
            .map(|p| p.text.as_str());
        let dragging = left_button_down();
        let anchor = scope
            .as_ref()
            .filter(|_| selection.is_some())
            .and_then(|s| s.scope.anchor);
        let reconcile_text = if !self.is_composing(target.window)
            && !self.deferred
            && !sources.uia_suppressed(target.window, now)
            && let Some(scope) = scope.as_ref()
            && scope.scope.editable
            && let Some(actual) = scope.full_text.as_deref()
            && !is_blank_text(actual)
            && self
                .last_rime_input_at
                .is_none_or(|at| scope.observed_at >= at + COMPOSING_UIA_SETTLE)
            && (self.composer.draft_text().is_some_and(|buf| buf != actual)
                || self.translation.active.as_ref().is_some_and(|p| {
                    p.kind == TranslateScopeKind::EditableCurrentLine
                        && p.full_text.as_deref() != Some(actual)
                })) {
            Some(actual)
        } else {
            None
        };
        if !edited
            && reconcile_text.is_none()
            && (dragging
                || selection == prior_selection && anchor == self.translation.selection_anchor)
        {
            return;
        }
        if sources.privacy_denied(target.window, now) {
            self.fallback_selection = None;
            self.translation = ScopeTranslation::default();
            bridge.on_clear();
            return;
        }
        let inspected = match inspect() {
            InspectOutcome::Approved(inspected) => inspected,
            InspectOutcome::Transient => return,
            InspectOutcome::Denied => {
                self.fallback_selection = None;
                self.translation = ScopeTranslation::default();
                bridge.on_clear();
                return;
            }
        };
        let edited = edited || reconcile_text.is_some();
        if edited && !dragging {
            self.translation.pending_edit = None;
        }
        let context = sources.resolve(target.window, inspected.app, inspected.title, now);
        if let Some(actual) = reconcile_text {
            self.composer
                .sync_from_uia_edit(context.clone(), actual, target.hwnd);
            self.sync_reranker_active(target.window, scope.as_ref());
        }
        self.update_translation(
            target,
            scope.as_ref(),
            &context,
            inspected.anchor,
            edited,
            dragging,
            Some(bridge),
        );
    }
}

fn decode_clipboard(units: &[u16]) -> Option<String> {
    let end = units.iter().position(|&unit| unit == 0)?;
    let mut text = String::new();
    let mut full = false;
    let mut chars = char::decode_utf16(units[..end].iter().copied()).peekable();
    while let Some(ch) = chars.next() {
        let mut ch = ch.ok()?;
        if ch == '\r' && chars.next_if_eq(&Ok('\n')).is_some() {
            ch = '\n';
        }
        if ch.is_control() && !matches!(ch, '\r' | '\n' | '\t') {
            return None;
        }
        full |= text.len() + ch.len_utf8() > MAX_DRAFT_BYTES;
        if !full {
            text.push(ch);
        }
    }
    (!text.is_empty()).then_some(text)
}

fn read_clipboard_text(still_allowed: impl Fn() -> bool) -> Option<String> {
    let _open =
        crate::translate_hud::OpenClipboardGuard::open(HWND::default(), Duration::from_millis(24))
            .ok()?;
    if !still_allowed() {
        return None;
    }
    let text = unsafe {
        let handle = HGLOBAL(GetClipboardData(u32::from(CF_UNICODETEXT.0)).ok()?.0);
        let size = GlobalSize(handle);
        if size < 2 || size > isize::MAX as usize {
            return None;
        }
        let ptr = GlobalLock(handle).cast::<u16>();
        if ptr.is_null() {
            return None;
        }
        let text = decode_clipboard(std::slice::from_raw_parts(ptr, size / 2));
        let _ = GlobalUnlock(handle);
        text
    };
    drop(_open);
    text.filter(|_| still_allowed())
}

struct PendingSelectionProbe {
    request: SelectionProbeRequest,
    ready_at: Instant,
    deadline: Instant,
}

fn schedule_selection_probe(
    request: SelectionProbeRequest,
    inspector: &ForegroundInspector,
) -> Option<PendingSelectionProbe> {
    let process = inspector.allowed_process(request.window).ok()??;
    if is_clipboard_probe_excluded_process(&process) {
        return None;
    }
    let settle = if is_uia_excluded_process(&process) {
        SETTLE_UIA_EXCLUDED
    } else {
        SETTLE_UIA_ENABLED
    };
    let ready_at = request.released_at + settle;
    let grace = if request.wait_for_shift {
        SHIFT_RELEASE_WAIT_MAX
    } else {
        Duration::from_millis(80)
    };
    Some(PendingSelectionProbe {
        request,
        ready_at,
        deadline: ready_at + grace,
    })
}

fn try_run_selection_probe(
    mut probe: PendingSelectionProbe,
    now: Instant,
    state: &mut PipeDraft,
    sources: &RimeContextSources,
    inspector: &ForegroundInspector,
    bridge: Option<&dyn RimeTranslateBridge>,
) -> Option<PendingSelectionProbe> {
    let bridge = bridge?;
    if bridge.is_injecting() || sources.ignores_event(now) || state.deferred {
        return None;
    }
    let target = InputFocus::foreground(sources, now);
    if target.window != probe.request.window {
        return None;
    }
    if state.is_composing(target.window)
        || crate::translate_hud::weasel_candidate_visible()
        || sources.privacy_denied(target.window, now)
    {
        return None;
    }
    // Native UIA TextPattern always wins with zero clipboard touch when available.
    if sources
        .uia_scope(target, now)
        .as_ref()
        .and_then(ObservedScope::selection)
        .is_some()
    {
        return None;
    }
    if probe.request.wait_for_shift && shift_only_down() {
        let next_try = now + Duration::from_millis(20);
        if next_try <= probe.deadline {
            probe.ready_at = next_try;
            return Some(probe);
        }
        return None;
    }
    if any_modifier_or_mouse_down() {
        return None;
    }
    let InspectOutcome::Approved(inspected) = inspector.inspect_outcome(target.window) else {
        return None;
    };
    if !target.still_current()
        || is_clipboard_probe_excluded_process(&inspected.app)
        || is_win32_password_window(target.window, &inspected.title)
    {
        return None;
    }
    let context = sources.resolve(
        target.window,
        inspected.app.clone(),
        inspected.title.clone(),
        now,
    );
    if !bridge.can_probe_selection(target.window, &context) {
        return None;
    }
    let owner = HWND(bridge.clipboard_owner_hwnd() as *mut _);
    let text = probe_selection_via_copy(owner, target.window, MAX_PROBE_TEXT_BYTES)?;
    let after = Instant::now();
    if !target.still_current()
        || bridge.is_injecting()
        || sources.privacy_denied(target.window, after)
        || state.is_composing(target.window)
        || sources
            .uia_scope(target, after)
            .as_ref()
            .and_then(ObservedScope::selection)
            .is_some()
    {
        return None;
    }
    state.set_fallback_selection(target, sources, after, text, probe.request.anchor);
    state.poll_translation_checked(target, sources, after, Some(bridge), || {
        if !target.still_current() {
            return InspectOutcome::Denied;
        }
        inspector.inspect_outcome(target.window)
    });
    None
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_rime_pipe_loop_with_translate(
    pipe_name: &str,
    stop: Arc<AtomicBool>,
    telemetry: Arc<RimeTelemetry>,
    sources: RimeContextSources,
    deduper: Arc<Mutex<RecentRimeDeduper>>,
    translate: Option<Arc<dyn RimeTranslateBridge>>,
    context_reranker: Option<Arc<ContextReranker>>,
    extra_blocked: Vec<String>,
    adapters_path: Option<PathBuf>,
    mut on_commit: impl FnMut(NewCommit) -> Result<()>,
) -> Result<()> {
    let apartment = Apartment::enter().context("initialize RIME password inspection")?;
    let inspector = ForegroundInspector::with_adapters(adapters_path.as_deref(), &extra_blocked)
        .context("start RIME password inspection")?;
    let mut state = PipeDraft::with_reranker(context_reranker.clone());
    let bridge = translate.as_deref();
    let mouse_hook = bridge.and_then(|_| MouseSelectionHook::start());
    let mut mouse_machine = MouseSelectionMachine::from_system_metrics();
    let mut pending_probe: Option<PendingSelectionProbe> = None;
    let result = with_pipe_workers_with_context(
        pipe_name,
        &telemetry,
        context_reranker,
        Some(sources.clone()),
        |receive| {
            let mut next_poll = Instant::now() + POLL;
            while !stop.load(Ordering::Relaxed) {
                let wake_at = pending_probe
                    .as_ref()
                    .map_or(next_poll, |probe| next_poll.min(probe.ready_at));
                let wait = wake_at.saturating_duration_since(Instant::now());
                match receive.recv_timeout(wait) {
                    Ok(first) => {
                        pending_probe = None;
                        for Received {
                            wire,
                            window,
                            reply,
                            received_at,
                        } in receive_ordered(first, &receive, &telemetry)
                        {
                            if bridge.is_some_and(RimeTranslateBridge::is_injecting)
                                || sources.ignores_event(received_at)
                            {
                                if let Some(reply) = reply {
                                    let _ = reply.send(false);
                                }
                                continue;
                            }
                            let now = Instant::now();
                            let target = InputFocus::foreground(&sources, now);
                            state.observe(target, &sources, now, bridge);
                            let is_terminal = matches!(
                                wire.event.op,
                                RimeOp::Enter | RimeOp::Clear | RimeOp::Cancel
                            );
                            if target.window != window {
                                if is_terminal {
                                    let extra =
                                        matches!(wire.event.op, RimeOp::Clear | RimeOp::Cancel)
                                            .then_some(target.window);
                                    state.clear_window_state(window, extra, &sources, now, bridge);
                                    if let Some(reply) = reply {
                                        let _ = reply.send(false);
                                    }
                                } else if state
                                    .translation
                                    .target
                                    .as_ref()
                                    .is_some_and(|t| t.focus.window != target.window)
                                {
                                    state.translation = ScopeTranslation::default();
                                    if let Some(bridge) = bridge {
                                        bridge.on_clear();
                                    }
                                }
                                continue;
                            }
                            sources.record_rime_window(window, now);
                            if sources
                                .uia_scope(target, now)
                                .is_some_and(|scope| !scope.scope.editable)
                            {
                                if is_terminal {
                                    let extra =
                                        matches!(wire.event.op, RimeOp::Clear | RimeOp::Cancel)
                                            .then_some(target.window);
                                    state.clear_window_state(window, extra, &sources, now, bridge);
                                }
                                if let Some(reply) = reply {
                                    let _ = reply.send(false);
                                }
                                continue;
                            }
                            let inspect = || {
                                inspector
                                    .inspect(window)
                                    .ok()
                                    .flatten()
                                    .filter(|_| target.still_current())
                            };
                            match wire.event.op {
                                RimeOp::Context => {}
                                RimeOp::Resync => {
                                    state.handle_resync(target, &sources, now, bridge);
                                }
                                RimeOp::Composing => {
                                    state.set_lua_composing(
                                        window,
                                        wire.event.text == "1",
                                        &sources,
                                        now,
                                        bridge,
                                    );
                                }
                                RimeOp::Commit
                                | RimeOp::Ascii
                                | RimeOp::Pair
                                | RimeOp::PairUpgrade
                                | RimeOp::Backspace
                                | RimeOp::Paste => {
                                    let is_pair = wire.event.op == RimeOp::Pair;
                                    let mut event = wire.event;
                                    let mut upgrade_action = None;
                                    if event.op == RimeOp::PairUpgrade {
                                        let can_upgrade = !state.blind_click_reset
                                            && state.composer.can_upgrade_empty_pair(&event.text);
                                        if can_upgrade {
                                            upgrade_action = Some((true, event.text.clone()));
                                        } else if let Some((_, _, base_pair)) =
                                            upgraded_pair_source(&event.text)
                                        {
                                            event.op = RimeOp::Pair;
                                            event.text = base_pair.to_owned();
                                            upgrade_action = Some((false, event.text.clone()));
                                        }
                                    }
                                    state.edit(
                                        Edit::Rime(event),
                                        target,
                                        &sources,
                                        &deduper,
                                        bridge,
                                        now,
                                        inspect,
                                        || {
                                            read_clipboard_text(|| {
                                                !bridge
                                                    .is_some_and(RimeTranslateBridge::is_injecting)
                                                    && inspect().is_some()
                                            })
                                        },
                                    );
                                    if state.composer.caret_from_end() > 0
                                        && !bridge.is_some_and(RimeTranslateBridge::is_injecting)
                                        && target.still_current()
                                    {
                                        if let Some((replace_existing, text)) = upgrade_action {
                                            inject_pair_upgrade_for_window(
                                                window,
                                                &text,
                                                replace_existing,
                                            );
                                        } else if is_pair {
                                            inject_cursor_left_for_pair(window);
                                        }
                                    }
                                }
                                RimeOp::Clear | RimeOp::Cancel | RimeOp::Enter => {
                                    state.handle_terminal(
                                        wire.event,
                                        target,
                                        window,
                                        reply,
                                        &sources,
                                        &deduper,
                                        bridge,
                                        now,
                                        inspect,
                                        || target.still_current(),
                                        &mut on_commit,
                                    )?;
                                }
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(anyhow!("all RIME pipe listeners stopped"));
                    }
                }
                if let Some(hook) = &mouse_hook {
                    while let Ok(ev) = hook.try_recv() {
                        match mouse_machine.handle(ev) {
                            MouseSelectionAction::None => {}
                            MouseSelectionAction::ClearFallback => {
                                pending_probe = None;
                                state.clear_fallback_selection(bridge);
                            }
                            MouseSelectionAction::ScheduleProbe(req) => {
                                pending_probe = schedule_selection_probe(req, &inspector);
                            }
                        }
                    }
                }
                let now = Instant::now();
                if let Some(probe) = pending_probe.take() {
                    if now < probe.ready_at {
                        pending_probe = Some(probe);
                    } else if now <= probe.deadline
                        && let Some(deferred) = try_run_selection_probe(
                            probe,
                            now,
                            &mut state,
                            &sources,
                            &inspector,
                            bridge,
                        )
                    {
                        pending_probe = Some(deferred);
                    }
                }
                let now = Instant::now();
                if now >= next_poll {
                    next_poll = now + POLL;
                    if bridge.is_some_and(RimeTranslateBridge::is_injecting) {
                        continue;
                    }
                    let target = InputFocus::foreground(&sources, now);
                    state.observe(target, &sources, now, bridge);
                    let left_down = left_button_down();
                    let in_host = left_down
                        && !state.was_left_down
                        && state.composer.draft_text().is_some()
                        && sources
                            .uia_scope(target, now)
                            .and_then(|s| s.full_text)
                            .is_none()
                        && cursor_in_host_process(target.window.1);
                    state.observe_mouse_click(target, &sources, now, left_down, in_host);
                    let weasel_open = crate::translate_hud::weasel_candidate_visible();
                    if weasel_open != state.fallback_composing {
                        state.fallback_composing = weasel_open;
                        if weasel_open {
                            sources.suppress_uia_edit(target.window, None);
                        } else {
                            sources
                                .suppress_uia_edit(target.window, Some(now + COMPOSING_UIA_SETTLE));
                        }
                        state.sync_composing(target.window, bridge);
                    }
                    let inspect = || {
                        inspector
                            .inspect(target.window)
                            .ok()
                            .flatten()
                            .filter(|_| target.still_current())
                    };
                    for (voice_window, voice_text, voice_at) in sources.take_voice_commits() {
                        if voice_window != target.window
                            || state.deferred
                            || now.saturating_duration_since(voice_at) > Duration::from_secs(2)
                        {
                            continue;
                        }
                        state.edit(
                            Edit::Rime(RimePipeEvent {
                                v: 1,
                                op: RimeOp::Commit,
                                text: voice_text,
                            }),
                            target,
                            &sources,
                            &deduper,
                            bridge,
                            now,
                            inspect,
                            || None,
                        );
                    }
                    if state.is_composing(target.window) {
                        sources.suppress_uia_edit(target.window, None);
                    } else if !state.deferred && sources.has_uia_edit(target.window, now) {
                        state.edit(
                            Edit::Uia,
                            target,
                            &sources,
                            &deduper,
                            bridge,
                            now,
                            inspect,
                            || None,
                        );
                    }
                    state.poll_translation_checked(target, &sources, now, bridge, || {
                        if !target.still_current() {
                            return InspectOutcome::Denied;
                        }
                        inspector.inspect_outcome(target.window)
                    });
                }
            }
            Ok(())
        },
    );
    drop(inspector);
    drop(apartment);
    if let Some(reranker) = &state.reranker {
        reranker.clear_active();
    }
    if let Some(bridge) = bridge {
        bridge.on_clear();
    }
    result
}

struct Received {
    wire: WireEvent,
    window: WindowKey,
    received_at: Instant,
    reply: Option<mpsc::SyncSender<bool>>,
}

fn receive_ordered(
    first: Received,
    receive: &Receiver<Received>,
    telemetry: &RimeTelemetry,
) -> Vec<Received> {
    telemetry.received();
    let ordered = first.wire.order.is_some();
    let has_sync_reply = first.reply.is_some();
    let mut events = vec![first];
    if !ordered {
        return events;
    }
    if has_sync_reply {
        // Never stall a synchronous Enter query waiting for future pipe events.
        while events.len() < 16 {
            let Ok(next) = receive.try_recv() else {
                break;
            };
            telemetry.received();
            events.push(next);
        }
    } else {
        let deadline = Instant::now() + ORDERING_WINDOW;
        // Reads from separate connections can complete out of order even when Lua opens them serially.
        while events.len() < 16 && Instant::now() < deadline {
            let Ok(next) = receive.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            else {
                break;
            };
            let urgent = next.reply.is_some();
            telemetry.received();
            events.push(next);
            if urgent {
                break;
            }
        }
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

struct CurrentUserPipeSecurity {
    _token_buf: Vec<u8>,
    _acl_words: Vec<u32>,
    descriptor: SECURITY_DESCRIPTOR,
}

impl CurrentUserPipeSecurity {
    fn new() -> Result<Self> {
        const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
        const ACL_REVISION: u32 = 2;

        let mut raw_token = HANDLE::default();
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) }
            .context("open current process token for pipe ACL")?;
        let token = unsafe { OwnedHandle::from_raw_handle(raw_token.0) };

        let mut needed = 0u32;
        let _ = unsafe { GetTokenInformation(handle(&token), TokenUser, None, 0, &mut needed) };
        if needed == 0 {
            return Err(Error::from_thread()).context("size TokenUser for pipe ACL");
        }
        let mut token_buf = vec![0u8; needed as usize];
        unsafe {
            GetTokenInformation(
                handle(&token),
                TokenUser,
                Some(token_buf.as_mut_ptr().cast()),
                needed,
                &mut needed,
            )
        }
        .context("read TokenUser for pipe ACL")?;
        let user = unsafe { &*token_buf.as_ptr().cast::<TOKEN_USER>() };
        let sid = user.User.Sid;
        anyhow::ensure!(unsafe { IsValidSid(sid) }.as_bool(), "invalid user SID");

        let sid_len = unsafe { GetLengthSid(sid) } as usize;
        let acl_bytes =
            size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>() + sid_len;
        let mut acl_words = vec![0u32; acl_bytes.div_ceil(size_of::<u32>())];
        let acl_ptr = acl_words.as_mut_ptr().cast::<ACL>();
        let acl_cap = u32::try_from(acl_words.len() * size_of::<u32>())?;
        unsafe { InitializeAcl(acl_ptr, acl_cap, ACE_REVISION(ACL_REVISION)) }
            .context("initialize pipe ACL")?;
        unsafe { AddAccessAllowedAce(acl_ptr, ACE_REVISION(ACL_REVISION), FILE_ALL_ACCESS.0, sid) }
            .context("add current-user ACE to pipe ACL")?;

        let mut descriptor = SECURITY_DESCRIPTOR::default();
        let sd_ptr = PSECURITY_DESCRIPTOR((&raw mut descriptor).cast());
        unsafe { InitializeSecurityDescriptor(sd_ptr, SECURITY_DESCRIPTOR_REVISION) }
            .context("initialize pipe security descriptor")?;
        unsafe { SetSecurityDescriptorDacl(sd_ptr, true, Some(acl_ptr), false) }
            .context("attach DACL to pipe security descriptor")?;

        Ok(Self {
            _token_buf: token_buf,
            _acl_words: acl_words,
            descriptor,
        })
    }

    fn attributes(&mut self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: (&raw mut self.descriptor).cast(),
            bInheritHandle: false.into(),
        }
    }
}

fn create_pipe(name: PCWSTR, first: bool) -> Result<OwnedHandle> {
    let mut security = CurrentUserPipeSecurity::new()?;
    let sa = security.attributes();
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
            WORKERS as u32,
            4096,
            MAX_EVENT_BYTES as u32,
            0,
            Some(&sa),
        )
    };
    if pipe.is_invalid() {
        return Err(Error::from_thread()).context("create local RIME named pipe");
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

#[cfg(test)]
fn with_pipe_workers(
    name: &str,
    telemetry: &RimeTelemetry,
    consume: impl FnOnce(Receiver<Received>) -> Result<()>,
) -> Result<()> {
    with_pipe_workers_with_context(name, telemetry, None, None, consume)
}

fn with_pipe_workers_with_context(
    name: &str,
    telemetry: &RimeTelemetry,
    context: Option<Arc<ContextReranker>>,
    sources: Option<RimeContextSources>,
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
            let context = context.clone();
            let sources = sources.clone();
            thread::Builder::new()
                .name(format!("RIME pipe {}", index + 1))
                .spawn_scoped(scope, move || {
                    pipe_worker(
                        pipe,
                        ready,
                        shutdown,
                        telemetry,
                        context.as_deref(),
                        sources.as_ref(),
                        send,
                    )
                })?;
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
    telemetry: &RimeTelemetry,
    context: Option<&ContextReranker>,
    sources: Option<&RimeContextSources>,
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
        read_events(pipe, ready, shutdown, telemetry, context, sources, &send);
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

fn write_pipe_reply(pipe: HANDLE, ready: HANDLE, shutdown: HANDLE, response: &[u8]) {
    let mut written = 0;
    while written < response.len() {
        let Some(count) = transfer(pipe, ready, shutdown, 80, |count, io| unsafe {
            WriteFile(pipe, Some(&response[written..]), Some(count), Some(io))
        }) else {
            return;
        };
        if count == 0 {
            return;
        }
        written += count;
    }
    // Give the client time to read the buffered response and close.
    let mut eof = [0];
    let _ = transfer(pipe, ready, shutdown, 10, |count, io| unsafe {
        ReadFile(pipe, Some(&mut eof), Some(count), Some(io))
    });
}

fn read_events(
    pipe: HANDLE,
    ready: HANDLE,
    shutdown: HANDLE,
    telemetry: &RimeTelemetry,
    context: Option<&ContextReranker>,
    sources: Option<&RimeContextSources>,
    send: &Sender<Received>,
) {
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
        let received_at = Instant::now();
        let window = foreground_window();
        for chunk in buffer[..read].split_inclusive(|&byte| byte == b'\n') {
            line.extend_from_slice(chunk);
            if let Some(raw) = line.strip_suffix(b"\n") {
                if let Ok(text) = std::str::from_utf8(raw)
                    && let Ok(wire) = parse_wire_event(text)
                {
                    if wire.event.op == RimeOp::Context {
                        telemetry.received();
                        if wire.reply {
                            let response =
                                if sources.is_some_and(|s| s.privacy_denied(window, received_at)) {
                                    "\n".to_owned()
                                } else if let Some(reranker) = context {
                                    reranker.format_reply_for_window(window)
                                } else {
                                    "\n".to_owned()
                                };
                            write_pipe_reply(pipe, ready, shutdown, response.as_bytes());
                            return;
                        }
                        line.clear();
                        continue;
                    }
                    if wire.reply && wire.event.op == RimeOp::Enter {
                        let (tx, rx) = mpsc::sync_channel(1);
                        if send
                            .send(Received {
                                wire,
                                window,
                                received_at,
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
                            write_pipe_reply(pipe, ready, shutdown, response);
                        }
                        return;
                    }
                    if send
                        .send(Received {
                            wire,
                            window,
                            received_at,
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

fn focus_hwnd(window: WindowKey) -> Option<usize> {
    gui_thread_info(window)
        .map(|info| info.hwndFocus.0 as usize)
        .filter(|&hwnd| hwnd != 0)
}

pub(crate) fn current_process_integrity() -> Result<u32> {
    Ok(integrity_level(unsafe { GetCurrentProcess() })?)
}

fn inject_cursor_left_for_pair(expected_window: WindowKey) {
    thread::sleep(Duration::from_millis(15));
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_invalid() {
        return;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if (hwnd.0 as usize as u64, pid) != expected_window {
        return;
    }
    let vk_input = |vk, flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    let mut events = Vec::with_capacity(4);
    if unsafe { GetAsyncKeyState(i32::from(VK_LSHIFT.0)) } < 0 {
        events.push(vk_input(VK_LSHIFT, KEYEVENTF_KEYUP));
    }
    if unsafe { GetAsyncKeyState(i32::from(VK_RSHIFT.0)) } < 0 {
        events.push(vk_input(VK_RSHIFT, KEYEVENTF_KEYUP));
    }
    events.push(vk_input(VK_LEFT, KEYEVENTF_EXTENDEDKEY));
    events.push(vk_input(VK_LEFT, KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP));
    let _ = unsafe { SendInput(&events, size_of::<INPUT>() as i32) };
}

fn inject_pair_upgrade_for_window(
    expected_window: WindowKey,
    pair_text: &str,
    replace_enclosing_pair: bool,
) {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_invalid() {
        return;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if (hwnd.0 as usize as u64, pid) != expected_window {
        return;
    }
    let vk_input = |vk, flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    let unicode_input = |unit: u16, up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: unit,
                dwFlags: if up {
                    KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
                } else {
                    KEYEVENTF_UNICODE
                },
                ..Default::default()
            },
        },
    };
    let mut events = Vec::with_capacity(12);
    // Release Shift before VK_DELETE / VK_LEFT so editors never interpret Shift+Delete as Cut.
    if unsafe { GetAsyncKeyState(i32::from(VK_LSHIFT.0)) } < 0 {
        events.push(vk_input(VK_LSHIFT, KEYEVENTF_KEYUP));
    }
    if unsafe { GetAsyncKeyState(i32::from(VK_RSHIFT.0)) } < 0 {
        events.push(vk_input(VK_RSHIFT, KEYEVENTF_KEYUP));
    }
    if replace_enclosing_pair {
        events.push(vk_input(VK_BACK, Default::default()));
        events.push(vk_input(VK_BACK, KEYEVENTF_KEYUP));
        events.push(vk_input(VK_DELETE, KEYEVENTF_EXTENDEDKEY));
        events.push(vk_input(VK_DELETE, KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP));
    }
    for unit in pair_text.encode_utf16() {
        events.push(unicode_input(unit, false));
        events.push(unicode_input(unit, true));
    }
    events.push(vk_input(VK_LEFT, KEYEVENTF_EXTENDEDKEY));
    events.push(vk_input(VK_LEFT, KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP));
    let _ = unsafe { SendInput(&events, size_of::<INPUT>() as i32) };
}

pub(crate) fn check_sensor_integrity() -> Result<()> {
    // WindowsSensor rejects targets above its own integrity. Running it as admin
    // would make elevated editable values readable before they reached the daemon.
    anyhow::ensure!(
        integrity_level(unsafe { GetCurrentProcess() })
            .context("check_sensor_integrity: integrity_level")?
            < HIGH_INTEGRITY,
        "UIA capture requires a non-elevated Typeriary process"
    );
    Ok(())
}

fn window_title(window: WindowKey) -> String {
    let mut title = [0; 1024];
    let length = unsafe { GetWindowTextW(HWND(window.0 as usize as _), &mut title) };
    String::from_utf16_lossy(&title[..length.max(0) as usize])
}

fn is_win32_edit_password_control(hwnd: HWND) -> bool {
    const ES_PASSWORD: u32 = 0x0020;
    if hwnd.is_invalid() {
        return false;
    }
    let mut class_buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut class_buf) };
    if len <= 0 {
        return false;
    }
    let class = String::from_utf16_lossy(&class_buf[..len as usize]).to_ascii_lowercase();
    if !(class == "edit" || class.contains("richedit") || class == "tedit") {
        return false;
    }
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
    (style & ES_PASSWORD) != 0
}

fn is_win32_password_window(window: WindowKey, title: &str) -> bool {
    if is_sensitive_window_title(title) {
        return true;
    }
    gui_thread_info(window)
        .map(|info| info.hwndFocus)
        .is_some_and(is_win32_edit_password_control)
}

#[derive(Clone)]
pub(crate) enum InspectOutcome {
    Approved(InspectedWindow),
    Denied,
    Transient,
}

pub(crate) struct ForegroundInspector {
    automation: IUIAutomation,
    focus_cache_req: IUIAutomationCacheRequest,
    ancestor_cache_req: IUIAutomationCacheRequest,
    integrity: u32,
    guard: LocalPrivacyGuard,
    pid_cache: std::cell::RefCell<std::collections::HashMap<u32, (Instant, Option<String>)>>,
    focus_cache: std::cell::RefCell<Option<CachedFocusInspection>>,
    transient_cooldown: std::cell::RefCell<Option<(WindowKey, Instant)>>,
}

struct CachedFocusInspection {
    window: WindowKey,
    element: IUIAutomationElement,
    inspected: InspectedWindow,
    at: Instant,
}

const INSPECTOR_COM_TIMEOUT_MS: u32 = 100;
const INSPECTOR_PID_TTL: Duration = Duration::from_secs(2);
const INSPECTOR_FOCUS_TTL: Duration = Duration::from_millis(3000);
const INSPECTOR_BUDGET: Duration = Duration::from_millis(150);
const INSPECTOR_TRANSIENT_COOLDOWN: Duration = Duration::from_millis(400);
const INSPECTOR_MAX_ANCESTORS: usize = 96;
const INSPECTOR_PID_CACHE_MAX: usize = 32;
const INSPECTOR_TIMEOUT_HR: windows::core::HRESULT = windows::core::HRESULT(UIA_E_TIMEOUT as i32);
const INSPECTOR_ERROR_TIMEOUT: windows::core::HRESULT =
    windows::core::HRESULT(0x8007_05B4u32 as i32);

fn is_inspector_stall_error(error: &Error) -> bool {
    let code = error.code();
    code == INSPECTOR_TIMEOUT_HR
        || code == RPC_E_CALL_REJECTED
        || code == RPC_E_SERVERCALL_RETRYLATER
        || code == INSPECTOR_ERROR_TIMEOUT
}

fn create_inspector_cache_request(
    automation: &IUIAutomation,
    props: &[UIA_PROPERTY_ID],
) -> Result<IUIAutomationCacheRequest> {
    unsafe {
        let req = automation
            .CreateCacheRequest()
            .context("create UIA cache request")?;
        req.SetTreeScope(TreeScope_Element)
            .context("set UIA cache request scope")?;
        for &prop in props {
            req.AddProperty(prop).context("add UIA cache property")?;
        }
        Ok(req)
    }
}

impl ForegroundInspector {
    #[cfg(test)]
    pub(crate) fn new() -> Result<Self> {
        Self::with_adapters(None, &[])
    }

    pub(crate) fn with_adapters(path: Option<&Path>, extra_blocked: &[String]) -> Result<Self> {
        let mut blocked = crate::daemon::load_adapters(path, extra_blocked)?.blocked_processes;
        blocked.extend(EXCLUDED_PROCESSES.map(str::to_owned));
        let automation =
            create_automation(INSPECTOR_COM_TIMEOUT_MS).context("create UIA automation (100ms)")?;
        let focus_cache_req = create_inspector_cache_request(
            &automation,
            &[
                UIA_ProcessIdPropertyId,
                UIA_IsPasswordPropertyId,
                UIA_BoundingRectanglePropertyId,
                UIA_NativeWindowHandlePropertyId,
            ],
        )?;
        let ancestor_cache_req = create_inspector_cache_request(
            &automation,
            &[UIA_IsPasswordPropertyId, UIA_NativeWindowHandlePropertyId],
        )?;
        unsafe {
            Ok(Self {
                automation,
                focus_cache_req,
                ancestor_cache_req,
                integrity: integrity_level(GetCurrentProcess()).context("integrity_level")?,
                guard: LocalPrivacyGuard::new(blocked),
                pid_cache: std::cell::RefCell::new(std::collections::HashMap::new()),
                focus_cache: std::cell::RefCell::new(None),
                transient_cooldown: std::cell::RefCell::new(None),
            })
        }
    }

    fn allowed_pid(&self, pid: u32) -> WinResult<Option<String>> {
        if pid == 0 || pid == std::process::id() {
            return Ok(None);
        }
        let now = Instant::now();
        if let Some((at, allowed)) = self.pid_cache.borrow().get(&pid)
            && now.saturating_duration_since(*at) < INSPECTOR_PID_TTL
        {
            return Ok(allowed.clone());
        }
        let (process, integrity) = process_identity_for_pid(pid)?;
        let allowed = (integrity < HIGH_INTEGRITY
            && window_access(self.integrity, integrity, false) == Access::Normal
            && self.guard.check(&process, false) == Access::Normal)
            .then_some(process);
        let mut cache = self.pid_cache.borrow_mut();
        if cache.len() >= INSPECTOR_PID_CACHE_MAX {
            cache.retain(|_, (at, _)| now.saturating_duration_since(*at) < INSPECTOR_PID_TTL);
            if cache.len() >= INSPECTOR_PID_CACHE_MAX {
                cache.clear();
            }
        }
        cache.insert(pid, (now, allowed.clone()));
        Ok(allowed)
    }

    fn allowed_process(&self, window: WindowKey) -> WinResult<Option<String>> {
        self.allowed_pid(window.1)
    }

    fn is_allowed_element_pid(&self, window: WindowKey, elem_pid: u32) -> WinResult<bool> {
        if elem_pid == window.1 {
            return Ok(true);
        }
        Ok(self.allowed_pid(elem_pid)?.is_some())
    }

    fn is_password_cached(&self, element: &IUIAutomationElement) -> WinResult<bool> {
        let value = unsafe { element.GetCachedPropertyValue(UIA_IsPasswordPropertyId)? };
        let value = unsafe { &value.Anonymous.Anonymous };
        Ok(value.vt != VT_BOOL || unsafe { value.Anonymous.boolVal.as_bool() })
    }

    fn in_transient_cooldown(&self, window: WindowKey, now: Instant) -> bool {
        self.transient_cooldown
            .borrow()
            .is_some_and(|(w, until)| w == window && now < until)
    }

    fn record_transient_cooldown(&self, window: WindowKey) {
        *self.transient_cooldown.borrow_mut() =
            Some((window, Instant::now() + INSPECTOR_TRANSIENT_COOLDOWN));
    }

    pub(crate) fn inspect(&self, window: WindowKey) -> WinResult<Option<InspectedWindow>> {
        match self.inspect_outcome(window) {
            InspectOutcome::Approved(inspected) => Ok(Some(inspected)),
            InspectOutcome::Denied => Ok(None),
            InspectOutcome::Transient => Err(Error::from(E_FAIL)),
        }
    }

    pub(crate) fn inspect_outcome(&self, window: WindowKey) -> InspectOutcome {
        let process = match self.allowed_process(window) {
            Ok(Some(process)) => process,
            Ok(None) => {
                self.focus_cache.borrow_mut().take();
                return InspectOutcome::Denied;
            }
            Err(err) if is_inspector_stall_error(&err) => {
                self.record_transient_cooldown(window);
                return InspectOutcome::Transient;
            }
            Err(_) => {
                self.focus_cache.borrow_mut().take();
                return InspectOutcome::Denied;
            }
        };
        // Zero-UIA path for processes with fragile Qt/CEF accessibility bridges (e.g. DingTalk):
        // validate purely via Win32 foreground, integrity, process list, and login/password title guards.
        if is_uia_excluded_process(&process) {
            self.focus_cache.borrow_mut().take();
            *self.transient_cooldown.borrow_mut() = None;
            if foreground_window() != window {
                return InspectOutcome::Denied;
            }
            let title = window_title(window);
            if is_win32_password_window(window, &title) {
                return InspectOutcome::Denied;
            }
            return InspectOutcome::Approved(InspectedWindow {
                app: process,
                title,
                anchor: None,
            });
        }
        let now = Instant::now();
        // Fast path: verify password status and CompareElements against the cached element
        // before walking up to 96 UIA ancestors. Do NOT require CurrentHasKeyboardFocus()
        // because Qt/CEF input widgets frequently report false while genuinely focused.
        let cached_hit = {
            let guard = self.focus_cache.borrow();
            guard
                .as_ref()
                .filter(|cached| {
                    cached.window == window
                        && now.saturating_duration_since(cached.at) < INSPECTOR_FOCUS_TTL
                })
                .map(|cached| (cached.element.clone(), cached.inspected.clone()))
        };
        if let Some((cached_element, cached_inspected)) = cached_hit {
            match unsafe {
                self.automation
                    .GetFocusedElementBuildCache(&self.focus_cache_req)
            } {
                Ok(current) => {
                    let elem_pid = unsafe { current.CachedProcessId() }
                        .ok()
                        .map(|pid| pid as u32);
                    if foreground_window() == window
                        && elem_pid.is_some_and(|pid| {
                            self.is_allowed_element_pid(window, pid).unwrap_or(false)
                        })
                    {
                        if self.is_password_cached(&current).unwrap_or(true) {
                            self.focus_cache.borrow_mut().take();
                            return InspectOutcome::Denied;
                        }
                        if unsafe { self.automation.CompareElements(&cached_element, &current) }
                            .ok()
                            .is_some_and(|same| same.as_bool())
                        {
                            let mut result = cached_inspected;
                            result.title = window_title(window);
                            return InspectOutcome::Approved(result);
                        }
                    }
                }
                Err(err) if is_inspector_stall_error(&err) => {
                    self.record_transient_cooldown(window);
                    return InspectOutcome::Transient;
                }
                Err(_) => {}
            }
        }
        if self.in_transient_cooldown(window, Instant::now()) {
            return InspectOutcome::Transient;
        }
        let started = Instant::now();
        let deadline = started + INSPECTOR_BUDGET;
        let focused = match self.approved_element_checked(window, deadline) {
            Ok(element) => element,
            Err(ApprovalError::Transient(_))
                if started.elapsed() < Duration::from_millis(60)
                    && foreground_window() == window =>
            {
                thread::sleep(Duration::from_millis(10));
                match self.approved_element_checked(window, started + INSPECTOR_BUDGET) {
                    Ok(element) => element,
                    Err(ApprovalError::Transient(_)) => {
                        self.record_transient_cooldown(window);
                        return InspectOutcome::Transient;
                    }
                    Err(ApprovalError::Denied) => {
                        self.focus_cache.borrow_mut().take();
                        return InspectOutcome::Denied;
                    }
                }
            }
            Err(ApprovalError::Transient(_)) => {
                self.record_transient_cooldown(window);
                return InspectOutcome::Transient;
            }
            Err(ApprovalError::Denied) => {
                self.focus_cache.borrow_mut().take();
                return InspectOutcome::Denied;
            }
        };
        let anchor = focused_anchor_cached(&focused, window, deadline);
        let title = window_title(window);
        if foreground_window() != window {
            self.focus_cache.borrow_mut().take();
            return InspectOutcome::Denied;
        }
        let inspected = InspectedWindow {
            app: process,
            title,
            anchor,
        };
        *self.transient_cooldown.borrow_mut() = None;
        *self.focus_cache.borrow_mut() = Some(CachedFocusInspection {
            window,
            element: focused,
            inspected: inspected.clone(),
            at: Instant::now(),
        });
        InspectOutcome::Approved(inspected)
    }

    pub(crate) fn validate_send(
        &self,
        window: WindowKey,
        required_selection: Option<&str>,
        expected_full: Option<&str>,
    ) -> Result<()> {
        let Some(process) = self.allowed_process(window)? else {
            anyhow::bail!("无法确认当前输入焦点");
        };
        if is_uia_excluded_process(&process) {
            anyhow::ensure!(required_selection.is_none(), "当前应用暂不支持选区替换");
            anyhow::ensure!(foreground_window() == window, "输入焦点已改变");
            let title = window_title(window);
            anyhow::ensure!(
                !is_win32_password_window(window, &title),
                "无法确认当前输入焦点"
            );
            return Ok(());
        }
        let focused = self.approved_element(window)?;
        let check_focus = || -> Result<()> {
            let current = self.approved_element(window)?;
            anyhow::ensure!(
                unsafe { self.automation.CompareElements(&current, &focused)? }.as_bool(),
                "输入焦点已改变"
            );
            Ok(())
        };
        let normalize = |text: &str| text.replace("\r\n", "\n").replace('\r', "\n");
        unsafe {
            let text_pattern =
                focused.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId);
            if let Some(selection) = required_selection {
                let ranges = text_pattern?.GetSelection()?;
                let mut matched = false;
                for index in 0..ranges.Length()? {
                    let range = ranges.GetElement(index)?;
                    let data = range.GetText(4097)?;
                    check_focus()?;
                    let text = data.to_string();
                    if text.trim().is_empty() {
                        continue;
                    }
                    anyhow::ensure!(
                        data.len() <= 4096 && normalize(&text) == selection,
                        "选区已改变"
                    );
                    let value = range.GetAttributeValue(UIA_IsReadOnlyAttributeId)?;
                    let value = &value.Anonymous.Anonymous;
                    let range_read_only =
                        (value.vt == VT_BOOL).then(|| value.Anonymous.boolVal.as_bool());
                    let value_read_only = if range_read_only.is_none() {
                        match focused
                            .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                        {
                            Ok(pattern) => Some(pattern.CurrentIsReadOnly()?.as_bool()),
                            Err(error) if error.code() == E_ACCESSDENIED => {
                                return Err(error.into());
                            }
                            Err(_) => None,
                        }
                    } else {
                        None
                    };
                    let role = focused.CurrentControlType()?;
                    anyhow::ensure!(
                        selection_is_writable(role, range_read_only, value_read_only),
                        "无法确认选区可替换"
                    );
                    matched = true;
                    break;
                }
                anyhow::ensure!(matched, "选区已改变");
            } else if let Some(full) = expected_full {
                let value_pattern =
                    focused.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId);
                let mut value_read_only = false;
                let value = match value_pattern {
                    Ok(value) => {
                        value_read_only = value.CurrentIsReadOnly()?.as_bool();
                        if value_read_only {
                            None
                        } else {
                            Some(value.CurrentValue()?)
                        }
                    }
                    Err(error) if error.code() == E_ACCESSDENIED => return Err(error.into()),
                    Err(_) => None,
                };
                let text = if let Some(value) = value {
                    Some(value)
                } else {
                    match text_pattern {
                        Ok(pattern) => {
                            let range = pattern.DocumentRange()?;
                            let value = range.GetAttributeValue(UIA_IsReadOnlyAttributeId)?;
                            let value = &value.Anonymous.Anonymous;
                            let writable = if value.vt == VT_BOOL {
                                !value.Anonymous.boolVal.as_bool()
                            } else {
                                !value_read_only
                            };
                            anyhow::ensure!(writable, "当前输入框为只读");
                            Some(range.GetText(4097)?)
                        }
                        Err(error) if error.code() == E_ACCESSDENIED => return Err(error.into()),
                        Err(_) => {
                            anyhow::ensure!(!value_read_only, "当前输入框为只读");
                            // Some RIME chat editors expose neither text pattern.
                            None
                        }
                    }
                };
                anyhow::ensure!(
                    is_translatable_uia_buffer(full)
                        && text.is_none_or(|data| {
                            data.len() <= 4096 && normalize(&data.to_string()) == normalize(full)
                        }),
                    "输入内容已改变或超出发送范围"
                );
            }
        }
        check_focus()
    }

    fn approved_element(&self, window: WindowKey) -> WinResult<IUIAutomationElement> {
        self.approved_element_checked(window, Instant::now() + INSPECTOR_BUDGET)
            .map_err(|error| match error {
                ApprovalError::Denied => Error::from(E_FAIL),
                ApprovalError::Transient(error) => error,
            })
    }

    fn approved_element_checked(
        &self,
        window: WindowKey,
        deadline: Instant,
    ) -> std::result::Result<IUIAutomationElement, ApprovalError> {
        let map_com = |error: Error| {
            if error.code() == E_ACCESSDENIED {
                ApprovalError::Denied
            } else {
                ApprovalError::Transient(error)
            }
        };
        unsafe {
            let focused = self
                .automation
                .GetFocusedElementBuildCache(&self.focus_cache_req)
                .map_err(map_com)?;
            let elem_pid = focused.CachedProcessId().map_err(map_com)? as u32;
            if !self
                .is_allowed_element_pid(window, elem_pid)
                .map_err(map_com)?
                || foreground_window() != window
            {
                return Err(ApprovalError::Denied);
            }
            if self.is_password_cached(&focused).map_err(map_com)? {
                return Err(ApprovalError::Denied);
            }
            // Composite controls can expose IsPassword on the parent of the focused node.
            let target_hwnd = HWND(window.0 as usize as _);
            let root = self
                .automation
                .ElementFromHandle(target_hwnd)
                .map_err(map_com)?;
            if focused
                .CachedNativeWindowHandle()
                .is_ok_and(|h| h == target_hwnd)
                && self
                    .automation
                    .CompareElements(&focused, &root)
                    .map_err(map_com)?
                    .as_bool()
            {
                return Ok(focused);
            }
            let walker = self.automation.RawViewWalker().map_err(map_com)?;
            let mut element = focused.clone();
            for _ in 0..INSPECTOR_MAX_ANCESTORS {
                if Instant::now() >= deadline {
                    return Err(ApprovalError::Transient(Error::from(INSPECTOR_TIMEOUT_HR)));
                }
                element = walker
                    .GetParentElementBuildCache(&element, &self.ancestor_cache_req)
                    .map_err(map_com)?;
                if self.is_password_cached(&element).map_err(map_com)? {
                    return Err(ApprovalError::Denied);
                }
                if element
                    .CachedNativeWindowHandle()
                    .is_ok_and(|h| h == target_hwnd)
                    && self
                        .automation
                        .CompareElements(&element, &root)
                        .map_err(map_com)?
                        .as_bool()
                {
                    return Ok(focused);
                }
            }
            Err(ApprovalError::Denied)
        }
    }
}

enum ApprovalError {
    Denied,
    Transient(Error),
}

fn selection_is_writable(
    role: UIA_CONTROLTYPE_ID,
    range_read_only: Option<bool>,
    value_read_only: Option<bool>,
) -> bool {
    match range_read_only.or(value_read_only) {
        Some(read_only) => !read_only,
        None => role != UIA_DocumentControlTypeId,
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

fn usable_control_anchor(element: AnchorRect, window: RECT, dpi: u32) -> Option<AnchorRect> {
    let scale = |dip: i32| ((i64::from(dip) * i64::from(dpi.max(96)) + 48) / 96) as i32;
    let win_w = window.right.saturating_sub(window.left);
    let win_h = window.bottom.saturating_sub(window.top);
    let el_w = element.right.saturating_sub(element.left);
    let el_h = element.bottom.saturating_sub(element.top);
    if el_w <= 0 || el_h <= 0 || win_w <= 0 || win_h <= 0 {
        return None;
    }
    let too_tall_for_window =
        win_h > scale(320) && el_h > scale(260) && i64::from(el_h) * 100 >= i64::from(win_h) * 60;
    let matches_window_frame = win_h > scale(260)
        && i64::from(el_w) * 100 >= i64::from(win_w) * 90
        && i64::from(el_h) * 100 >= i64::from(win_h) * 85;
    (!too_tall_for_window && !matches_window_frame).then_some(element)
}

fn focused_anchor_cached(
    focused: &IUIAutomationElement,
    window: WindowKey,
    deadline: Instant,
) -> Option<AnchorRect> {
    let _dpi = typeriary_poc_wechat_ocr::window::PerMonitorDpi::enter().ok()?;
    let mut bounds = RECT::default();
    let hwnd = HWND(window.0 as usize as _);
    unsafe { GetWindowRect(hwnd, &mut bounds) }.ok()?;
    let element = validated_anchor(unsafe { focused.CachedBoundingRectangle() }.ok()?, bounds)?;
    if element.bottom.saturating_sub(element.top) > 220
        && Instant::now() < deadline
        && let Some(line) = selection_anchor(focused, bounds)
    {
        return Some(line);
    }
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    usable_control_anchor(element, bounds, dpi)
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
    if width < 0.0
        || height <= 0.0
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[derive(Default)]
    struct TestBridge {
        injecting: AtomicBool,
        drafts: Mutex<Vec<String>>,
        payloads: Mutex<Vec<TranslatePayload>>,
        anchors: Mutex<Vec<Option<AnchorRect>>>,
        clears: AtomicU64,
        contexts: Mutex<Vec<Option<String>>>,
        reset: Mutex<Option<(RimeContext, Option<usize>)>>,
        composing_events: Mutex<Vec<bool>>,
    }

    impl RimeTranslateBridge for TestBridge {
        fn take_draft_reset(&self) -> Option<(RimeContext, Option<usize>)> {
            self.reset.lock().unwrap().take()
        }
        fn is_injecting(&self) -> bool {
            self.injecting.load(Ordering::Relaxed)
        }
        fn set_composing(&self, composing: bool) {
            self.composing_events.lock().unwrap().push(composing);
        }
        fn on_clear(&self) {
            self.clears.fetch_add(1, Ordering::Relaxed);
        }
        fn update_context(&self, _: WindowKey, context: &RimeContext) {
            self.contexts
                .lock()
                .unwrap()
                .push(context.peer_name.clone());
        }
        fn on_draft_changed(
            &self,
            _: WindowKey,
            _: &RimeContext,
            payload: &TranslatePayload,
            anchor: Option<AnchorRect>,
        ) {
            self.drafts.lock().unwrap().push(payload.text.clone());
            self.payloads.lock().unwrap().push(payload.clone());
            self.anchors.lock().unwrap().push(anchor);
        }
        fn should_intercept_enter(&self, _: WindowKey, _: &RimeContext, _: &str) -> bool {
            false
        }
        fn request_send_translation(
            &self,
            _: WindowKey,
            _: RimeContext,
            _: String,
            _: Option<AnchorRect>,
        ) {
            unreachable!()
        }
    }

    fn sample() -> ContextSnapshot {
        ContextSnapshot {
            window_id: u64::MAX,
            process_id: 123,
            process_name: "editor.exe".into(),
            ..Default::default()
        }
    }

    fn target() -> InputFocus {
        InputFocus {
            window: (u64::MAX, 123),
            hwnd: None,
            control: Some(7),
        }
    }

    fn inspected() -> Option<InspectedWindow> {
        Some(InspectedWindow {
            app: "editor.exe".into(),
            title: String::new(),
            anchor: None,
        })
    }

    fn hint(op: RimeOp, text: &str) -> Edit {
        Edit::Rime(RimePipeEvent {
            v: 1,
            op,
            text: text.into(),
        })
    }

    #[test]
    fn an_explicitly_empty_uia_line_clears_translation_without_using_the_draft() {
        let target = target();
        let mut translation = ScopeTranslation::default();
        let mut observed = ObservedScope {
            window: target.window,
            focus: target.hwnd,
            control: target.control,
            peer: None,
            dialog_title: None,
            observed_at: Instant::now(),
            scope: FocusTextScope {
                editable: true,
                multiline: true,
                current_line: Some("当前行".into()),
                ..Default::default()
            },
            full_text: None,
        };
        let draft = Some("旧草稿");
        assert_eq!(
            translation.update(target, Some(&observed), None, None, draft, true, false),
            Some(Some(TranslatePayload::current_line("当前行", None, true)))
        );

        observed.scope.current_line = Some(String::new());
        assert_eq!(
            translation.update(target, Some(&observed), None, None, draft, true, false),
            Some(None)
        );
        assert!(translation.active.is_none());

        observed.scope.current_line = None;
        assert_eq!(
            translation.update(target, Some(&observed), None, None, draft, true, false),
            Some(Some(TranslatePayload::current_line("旧草稿", None, true)))
        );
    }

    #[test]
    fn uia_placeholder_reported_as_empty_clears_the_draft_and_translation() {
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut state = PipeDraft::default();
        let target = target();
        let now = Instant::now();
        let publish = |text, line, observed_at| {
            sources.publish_uia_scope(
                &sample(),
                Some((7, text)),
                target.control,
                Some(FocusTextScope {
                    editable: true,
                    current_line: line,
                    ..FocusTextScope::default()
                }),
                observed_at,
            );
        };
        let edit = |state: &mut PipeDraft, now| {
            state.edit(
                Edit::Uia,
                target,
                &sources,
                &deduper,
                Some(&bridge),
                now,
                inspected,
                || unreachable!(),
            );
        };

        publish("", None, now);
        state.poll_translation(target, &sources, now, Some(&bridge), inspected);
        assert!(!sources.has_uia_edit(target.window, now));
        assert!(state.composer.draft_text().is_none());
        assert!(bridge.payloads.lock().unwrap().is_empty());

        let text = "消息正文";
        let typed_at = now + Duration::from_millis(1);
        publish(text, Some(text.into()), typed_at);
        edit(&mut state, typed_at);
        assert_eq!(state.composer.draft_text(), Some(text));
        assert!(state.translation.active.is_some());

        let cleared_at = now + Duration::from_millis(2);
        publish("", None, cleared_at);
        let observed = sources.uia_scope(target, cleared_at).unwrap();
        assert_eq!(observed.full_text.as_deref(), Some(""));
        assert_eq!(observed.scope.current_line, None);
        assert!(sources.has_uia_edit(target.window, cleared_at));
        edit(&mut state, cleared_at);
        state.poll_translation(target, &sources, cleared_at, Some(&bridge), inspected);
        assert!(!sources.has_uia_edit(target.window, cleared_at));
        assert!(state.composer.draft_text().is_none());
        assert!(state.translation.active.is_none());
        assert_eq!(bridge.drafts.lock().unwrap().as_slice(), [text]);
        assert_eq!(bridge.clears.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn selection_writability_prefers_the_range_and_falls_back_to_value_then_role() {
        use windows::Win32::UI::Accessibility::UIA_EditControlTypeId;

        for role in [UIA_EditControlTypeId, UIA_DocumentControlTypeId] {
            assert!(!selection_is_writable(role, Some(true), Some(false)));
            assert!(selection_is_writable(role, Some(false), Some(true)));
            assert!(!selection_is_writable(role, None, Some(true)));
            assert!(selection_is_writable(role, None, Some(false)));
        }
        assert!(selection_is_writable(UIA_EditControlTypeId, None, None));
        assert!(!selection_is_writable(
            UIA_DocumentControlTypeId,
            None,
            None
        ));
    }

    #[test]
    fn scope_prefers_selection_and_ignores_caret_only_movement() {
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut state = PipeDraft::default();
        let start = Instant::now();
        let full = "第一行\n第二行";
        let publish = |scope, text, ms| {
            sources.publish_uia_scope(
                &sample(),
                Some((7, text)),
                Some(7),
                Some(scope),
                start + Duration::from_millis(ms),
            );
        };
        let mut scope = FocusTextScope {
            editable: true,
            multiline: true,
            current_line: Some("第一行".into()),
            ..Default::default()
        };
        publish(scope.clone(), full, 0);
        scope.current_line = Some("第二行".into());
        publish(scope.clone(), full, 1);
        state.poll_translation(
            target(),
            &sources,
            start + Duration::from_millis(1),
            Some(&bridge),
            inspected,
        );
        assert!(!sources.has_uia_edit(target().window, start + Duration::from_millis(1)));
        assert!(bridge.payloads.lock().unwrap().is_empty());
        assert!(state.composer.draft_text().is_none());

        scope.current_line = Some("第二行已编辑".into());
        let edited = "第一行\n第二行已编辑";
        publish(scope.clone(), edited, 2);
        state.edit(
            Edit::Uia,
            target(),
            &sources,
            &deduper,
            Some(&bridge),
            start + Duration::from_millis(2),
            inspected,
            || None,
        );
        assert_eq!(state.composer.draft_text(), Some(edited));
        assert_eq!(
            bridge.payloads.lock().unwrap()[0],
            TranslatePayload::current_line("第二行已编辑", Some(edited.into()), true)
        );

        scope.selection = Some("第一行".into());
        publish(scope.clone(), edited, 3);
        let now = start + Duration::from_millis(3);
        let observed = sources.uia_scope(target(), now).unwrap();
        assert_eq!(
            state.translation.update(
                target(),
                Some(&observed),
                observed.peer.clone(),
                observed.dialog_title.clone(),
                Some(edited),
                false,
                true
            ),
            None
        );
        state.poll_translation(target(), &sources, now, Some(&bridge), inspected);
        assert_eq!(
            bridge.payloads.lock().unwrap()[1].kind,
            TranslateScopeKind::EditableSelection
        );
        assert_eq!(bridge.payloads.lock().unwrap()[1].text, "第一行");
        assert_eq!(state.composer.draft_text(), Some(edited));
        assert!(
            !deduper
                .lock()
                .unwrap()
                .is_duplicate("editor.exe", "第一行", now)
        );

        scope.selection = None;
        publish(scope, edited, 4);
        state.poll_translation(
            target(),
            &sources,
            start + Duration::from_millis(4),
            Some(&bridge),
            inspected,
        );
        assert_eq!(
            bridge.payloads.lock().unwrap()[2].kind,
            TranslateScopeKind::EditableCurrentLine
        );
        assert_eq!(bridge.clears.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn readonly_and_unedited_selections_clear_without_seeding_memory() {
        for editable in [false, true] {
            let sources = RimeContextSources::default();
            let bridge = TestBridge::default();
            let deduper = Mutex::default();
            let mut state = PipeDraft::default();
            let now = Instant::now();
            let publish = |selection, observed| {
                sources.publish_uia_scope(
                    &sample(),
                    editable.then_some((7, "已有草稿")),
                    Some(7),
                    Some(FocusTextScope {
                        editable,
                        selection,
                        ..Default::default()
                    }),
                    observed,
                )
            };
            publish(Some("已有文字".into()), now);
            state.poll_translation(target(), &sources, now, Some(&bridge), inspected);
            assert_eq!(
                bridge.payloads.lock().unwrap()[0],
                TranslatePayload {
                    kind: if editable {
                        TranslateScopeKind::EditableSelection
                    } else {
                        TranslateScopeKind::ReadOnlySelection
                    },
                    text: "已有文字".into(),
                    full_text: editable.then_some("已有草稿".into()),
                    multiline: false,
                }
            );
            if !editable {
                state.edit(
                    hint(RimeOp::Commit, "已有文字"),
                    target(),
                    &sources,
                    &deduper,
                    Some(&bridge),
                    now,
                    inspected,
                    || None,
                );
                assert!(!sources.has_uia_edit(target().window, now));
            }
            assert!(state.composer.context().is_none());
            assert!(
                !deduper
                    .lock()
                    .unwrap()
                    .is_duplicate("editor.exe", "已有文字", now)
            );
            publish(None, now + Duration::from_millis(1));
            state.poll_translation(
                target(),
                &sources,
                now + Duration::from_millis(1),
                Some(&bridge),
                inspected,
            );
            assert_eq!(bridge.clears.load(Ordering::Relaxed), 1);
            assert_eq!(bridge.payloads.lock().unwrap().len(), 1);
            assert!(state.composer.draft_text().is_none());
        }
    }

    #[test]
    fn long_document_scope_can_translate_without_a_memory_buffer() {
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut state = PipeDraft::default();
        let now = Instant::now();
        let mut scope = FocusTextScope {
            editable: true,
            multiline: true,
            selection: Some("正文".into()),
            current_line: Some("当前行".into()),
            ..Default::default()
        };
        sources.publish_uia_scope(&sample(), None, Some(7), Some(scope.clone()), now);
        state.poll_translation(target(), &sources, now, Some(&bridge), inspected);
        assert_eq!(bridge.payloads.lock().unwrap()[0].full_text, None);
        state.edit(
            hint(RimeOp::Ascii, "a"),
            target(),
            &sources,
            &deduper,
            Some(&bridge),
            now,
            inspected,
            || None,
        );
        let after = now + Duration::from_millis(1);
        scope.selection = None;
        scope.current_line = Some("当前行a".into());
        sources.publish_uia_scope(&sample(), None, Some(7), Some(scope), after);
        state.poll_translation(target(), &sources, after, Some(&bridge), inspected);
        assert_eq!(
            bridge.payloads.lock().unwrap()[1],
            TranslatePayload::current_line("当前行a", None, true)
        );
        assert_eq!(state.composer.draft_text(), Some("a"));
        sources.publish_uia_non_editable(target().window);
        state.poll_translation(target(), &sources, after, Some(&bridge), inspected);
        assert_eq!(bridge.clears.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn editable_focus_baselines_changes_consumption_and_expiration() {
        let sources = RimeContextSources::default();
        let now = Instant::now();
        let window = target().window;
        let context = sources.resolve(window, "editor.exe".into(), String::new(), now);
        let publish = |id, text| sources.publish_uia_editable(&sample(), id, text, now);
        publish(7, "原文");
        let baseline = sources.uia_editable(&context, None, now).unwrap();
        assert_eq!((baseline.text.as_str(), baseline.seq), ("原文", 0));
        assert_eq!(sources.take_uia_edit(&context, None, now), None);
        publish(7, "原文修改");
        publish(7, "原文修改");
        assert_eq!(
            sources.take_uia_edit(&context, None, now).as_deref(),
            Some("原文修改")
        );
        assert_eq!(sources.take_uia_edit(&context, None, now), None);
        publish(7, "上一控件的未处理编辑");
        publish(8, "新控件");
        assert_eq!(sources.take_uia_edit(&context, None, now), None);
        assert_eq!(sources.uia_editable(&context, None, now).unwrap().seq, 2);
        sources.publish_uia_non_editable(window);
        assert!(sources.uia_editable(&context, None, now).is_none());
        publish(7, "切回");
        assert_eq!(sources.take_uia_edit(&context, None, now), None);
        publish(7, "");
        assert_eq!(
            sources.take_uia_edit(&context, None, now).as_deref(),
            Some("")
        );
        assert!(
            sources
                .uia_editable(&context, None, now + UIA_CONTEXT_TTL)
                .is_none()
        );
        for access in [
            Access::BlockedProcess,
            Access::BlockedPassword,
            Access::Elevated,
            Access::Unavailable,
        ] {
            publish(7, "基线");
            sources.publish_uia_editable(&ContextSnapshot { access, ..sample() }, 7, "私密", now);
            assert!(sources.uia_editable(&context, None, now).is_none());
        }
    }

    #[test]
    fn message_limits_count_bytes_and_line_breaks() {
        assert!(is_translatable_uia_buffer(&"x".repeat(4096)));
        assert!(!is_translatable_uia_buffer(&"中".repeat(1366)));
        assert!(is_translatable_uia_buffer(&"\n".repeat(20)));
        assert!(!is_translatable_uia_buffer(&"\n".repeat(21)));
    }

    #[test]
    fn clipboard_decoding_validates_and_bounds_unicode_text() {
        let decode = |s: &str| decode_clipboard(&s.encode_utf16().chain([0]).collect::<Vec<_>>());
        assert_eq!(decode("甲\r\n乙\t😀\r").as_deref(), Some("甲\n乙\t😀\r"));
        assert_eq!(
            decode(&format!("{}😀x", "a".repeat(MAX_DRAFT_BYTES - 1)))
                .unwrap()
                .len(),
            MAX_DRAFT_BYTES - 1
        );
        assert!(decode("x\u{7f}").is_none());
        assert!(decode_clipboard(&[0xd800, 0]).is_none());
        assert!(decode_clipboard(&[65]).is_none());
    }

    #[test]
    fn paste_and_uia_edits_share_a_complete_draft_and_blur_only_hides() {
        let now = Instant::now();
        let target = target();
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut state = PipeDraft::default();
        let publish = |text| sources.publish_uia_editable(&sample(), 7, text, now);
        publish("原稿");
        state.edit(
            hint(RimeOp::Paste, ""),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now,
            inspected,
            || Some("粘贴".into()),
        );
        assert_eq!(state.composer.draft_text(), Some("原稿粘贴"));
        assert!(
            deduper
                .lock()
                .unwrap()
                .is_duplicate("editor.exe", "粘贴", now)
        );
        state.suspend(now, Some(&bridge));
        sources.publish_uia_non_editable(target.window);
        publish("原稿粘贴");
        assert!(!sources.has_uia_edit(target.window, now));
        assert_eq!(bridge.drafts.lock().unwrap().len(), 1);
        publish("原稿粘贴右键");
        state.edit(
            Edit::Uia,
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now,
            inspected,
            || unreachable!(),
        );
        assert_eq!(state.composer.draft_text(), Some("原稿粘贴右键"));
        publish("原稿粘贴右键已粘");
        state.edit(
            hint(RimeOp::Paste, ""),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now,
            inspected,
            || Some("已粘".into()),
        );
        assert_eq!(state.composer.draft_text(), Some("原稿粘贴右键已粘"));
        assert!(!sources.has_uia_edit(target.window, now));
        publish("");
        state.edit(
            Edit::Uia,
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now,
            inspected,
            || unreachable!(),
        );
        assert!(state.composer.draft_text().is_none());
        assert_eq!(bridge.clears.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn privacy_denial_and_injection_skip_paste_reads_and_uia_sync() {
        let now = Instant::now();
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let mut state = PipeDraft::default();
        let deduper = Mutex::default();
        for access in [
            Access::BlockedPassword,
            Access::BlockedProcess,
            Access::Elevated,
        ] {
            sources.publish_uia_editable(&sample(), 7, "基线", now);
            sources.publish_uia_editable(&sample(), 7, "编辑", now);
            sources.publish_uia(&ContextSnapshot { access, ..sample() }, now);
            for edit in [hint(RimeOp::Paste, ""), Edit::Uia] {
                state.edit(
                    edit,
                    target(),
                    &sources,
                    &deduper,
                    Some(&bridge),
                    now,
                    inspected,
                    || panic!("denied clipboard read"),
                );
                assert!(state.composer.draft_text().is_none());
            }
        }
        sources.publish_uia(&sample(), now);
        for edit in [hint(RimeOp::Paste, ""), Edit::Uia] {
            state.edit(
                edit,
                target(),
                &sources,
                &deduper,
                Some(&bridge),
                now,
                || None,
                || panic!("unapproved read"),
            );
        }
        bridge.injecting.store(true, Ordering::Relaxed);
        for edit in [hint(RimeOp::Paste, ""), Edit::Uia] {
            state.edit(
                edit,
                target(),
                &sources,
                &deduper,
                Some(&bridge),
                now,
                || panic!("injection should skip inspection"),
                || panic!("injected clipboard read"),
            );
        }
        sources.set_injecting(true);
        sources.publish_uia_editable(&sample(), 7, "注入译文", now);
        sources.set_injecting(false);
        sources.publish_uia_editable(&sample(), 7, "延迟到达的样本", now);
        assert!(sources.ignores_event(now));
        assert!(sources.editable.lock().unwrap().current.is_none());
        assert!(bridge.drafts.lock().unwrap().is_empty());
    }

    #[test]
    fn injection_preserves_and_tracks_focused_control_while_suppressing_text_edits() {
        let t0 = Instant::now();
        let sources = RimeContextSources::default();
        let snap = sample();
        let window = (snap.window_id, snap.process_id);
        let focus = focus_hwnd(window);

        sources.publish_uia(&snap, t0);
        sources.publish_uia_scope(&snap, Some((7, "原文")), Some(7), None, t0);
        assert_eq!(sources.focused_control(window, focus, t0), Some(7));
        assert!(sources.has_fresh_uia(window, t0));

        // Begin injection: text/scope buffers clear, focused_control identity stays intact.
        sources.set_injecting(true);
        assert_eq!(sources.focused_control(window, focus, t0), Some(7));
        {
            let edits = sources.editable.lock().unwrap();
            assert!(edits.current.is_none());
            assert!(edits.scope.is_none());
        }

        // Same control during injection keeps focused_control and drops text edits.
        let t1 = t0 + Duration::from_millis(20);
        sources.publish_uia_scope(&snap, Some((7, "注入译文")), Some(7), None, t1);
        assert_eq!(sources.focused_control(window, focus, t1), Some(7));
        assert!(sources.editable.lock().unwrap().current.is_none());

        // Real focus switch during injection updates focused_control so send aborts safely.
        let t2 = t0 + Duration::from_millis(40);
        sources.publish_uia_scope(&snap, Some((99, "别的框")), Some(99), None, t2);
        assert_eq!(sources.focused_control(window, focus, t2), Some(99));
        assert!(sources.editable.lock().unwrap().current.is_none());

        // Out-of-order stale timestamp must not overwrite control 99.
        sources.publish_uia_scope(&snap, Some((7, "旧样本")), Some(7), None, t1);
        assert_eq!(sources.focused_control(window, focus, t2), Some(99));

        sources.set_injecting(false);
        assert_eq!(sources.focused_control(window, focus, t2), Some(99));
        assert!(sources.editable.lock().unwrap().current.is_none());
    }

    #[test]
    fn select_all_paste_cannot_seed_from_the_pre_clear_buffer() {
        let now = Instant::now();
        let target = target();
        let sources = RimeContextSources::default();
        let deduper = Mutex::default();
        let mut state = PipeDraft::default();
        let context = sources.resolve(target.window, "editor.exe".into(), String::new(), now);
        sources.publish_uia_editable(&sample(), 7, "被选中的旧文", now);
        state
            .composer
            .restore_or_seed(&context, None, Some("被选中的旧文"), now);
        state.composer.clear_scope(Some(&context), None);
        sources.invalidate_seed(target.window);
        sources.publish_uia_editable(&sample(), 7, "被选中的旧文", now);
        state.edit(
            hint(RimeOp::Paste, ""),
            target,
            &sources,
            &deduper,
            None,
            now,
            inspected,
            || Some("替换".into()),
        );
        let commit = state
            .composer
            .ingest(
                context,
                RimePipeEvent {
                    v: 1,
                    op: RimeOp::Enter,
                    text: String::new(),
                },
                now,
            )
            .unwrap();
        assert_eq!(commit.text, "替换");
    }

    #[test]
    fn send_reset_after_blur_only_destroys_the_sent_scope() {
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let now = Instant::now();
        let a = target();
        let b = InputFocus {
            window: (a.window.0 - 1, 123),
            ..a
        };
        let original = sources.resolve(a.window, "editor.exe".into(), String::new(), now);
        let other = sources.resolve(b.window, "editor.exe".into(), String::new(), now);
        let mut state = PipeDraft::default();
        state
            .composer
            .restore_or_seed(&original, a.hwnd, Some("已发送"), now);
        state.observe(b, &sources, now, Some(&bridge));
        assert!(state.composer.draft_text().is_none());
        assert_eq!(bridge.clears.load(Ordering::Relaxed), 1);
        state
            .composer
            .restore_or_seed(&other, b.hwnd, Some("另一草稿"), now);
        *bridge.reset.lock().unwrap() = Some((original.clone(), a.hwnd));
        state.observe(b, &sources, now, Some(&bridge));
        assert_eq!(state.composer.draft_text(), Some("另一草稿"));
        state.observe(a, &sources, now, Some(&bridge));
        // take_draft_reset cleared only `original` and preserved `other` in suspended storage.
        assert_eq!(state.composer.suspended_text(&original, a.hwnd, now), None);
        assert_eq!(
            state.composer.suspended_text(&other, b.hwnd, now),
            Some("另一草稿")
        );
        // Blind restore_or_seed (None) never resurrects stale suspended drafts.
        state.composer.restore_or_seed(&original, a.hwnd, None, now);
        assert!(state.composer.draft_text().is_none());
        state.composer.restore_or_seed(&other, b.hwnd, None, now);
        assert!(state.composer.draft_text().is_none());
        assert_eq!(state.composer.suspended_text(&other, b.hwnd, now), None);
    }

    #[test]
    fn resumed_backspace_handles_both_sides_of_the_host_edit() {
        let now = Instant::now();
        let target = target();
        let deduper = Mutex::default();
        for sample_text in ["保留字", "保留"] {
            let sources = RimeContextSources::default();
            let mut state = PipeDraft::default();
            let context = sources.resolve(target.window, "editor.exe".into(), String::new(), now);
            state
                .composer
                .restore_or_seed(&context, None, Some("保留字"), now);
            state.suspend(now, None);
            sources.publish_uia_editable(&sample(), 7, sample_text, now);
            state.edit(
                hint(RimeOp::Backspace, ""),
                target,
                &sources,
                &deduper,
                None,
                now,
                inspected,
                || unreachable!(),
            );
            assert_eq!(state.composer.draft_text(), Some("保留"));
        }
    }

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
                received_at: Instant::now(),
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

    #[test]
    fn create_pipe_sets_current_user_dacl_and_enforces_worker_instance_cap() -> Result<()> {
        let name = format!(
            r"\\.\pipe\typeriary-dacl-test-{}-{}",
            std::process::id(),
            crate::unix_time_ms()
        );
        let wide: Vec<_> = name.encode_utf16().chain([0]).collect();
        let mut instances = Vec::new();
        for index in 0..WORKERS {
            instances.push(create_pipe(PCWSTR(wide.as_ptr()), index == 0)?);
        }
        assert!(create_pipe(PCWSTR(wide.as_ptr()), false).is_err());

        // Verify the current user can open a client handle against the explicit DACL.
        let client = OpenOptions::new().read(true).write(true).open(&name)?;
        drop(client);
        drop(instances);
        Ok(())
    }

    #[test]
    fn composing_suppresses_uia_preedit_and_syncs_bridge_state() {
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut draft = PipeDraft::default();
        let now = Instant::now();
        let target = target();
        let context = sources.resolve(target.window, "editor.exe".into(), String::new(), now);

        // Pre-compose clean buffer exists ("Hello "), then user enters Rime candidate box.
        sources.publish_uia_editable(&sample(), 7, "Hello ", now);
        draft.set_lua_composing(target.window, true, &sources, now, Some(&bridge));
        assert_eq!(*bridge.composing_events.lock().unwrap(), [true]);

        // Inline preedit typed while composing must NOT surface via Edit::Uia or corrupt baseline.
        let during = now + Duration::from_millis(50);
        sources.publish_uia_editable(&sample(), 7, "Hello shijie", during);
        assert!(!sources.has_uia_edit(target.window, during));
        assert_eq!(sources.take_uia_edit(&context, None, during), None);

        // Selecting candidate commits clean Chinese without dragging in "shijie".
        draft.edit(
            hint(RimeOp::Commit, "世界"),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            during,
            inspected,
            || None,
        );
        assert_eq!(*bridge.drafts.lock().unwrap(), ["Hello 世界"]);

        // Exiting composing leaves UIA suppressed during settle window, then clears after settle.
        draft.set_lua_composing(target.window, false, &sources, during, Some(&bridge));
        assert_eq!(*bridge.composing_events.lock().unwrap(), [true, false]);
        assert!(!sources.has_uia_edit(target.window, during + Duration::from_millis(50)));
        sources.publish_uia_editable(
            &sample(),
            7,
            "Hello 世界",
            during + COMPOSING_UIA_SETTLE + Duration::from_millis(10),
        );
        assert!(sources.has_uia_edit(
            target.window,
            during + COMPOSING_UIA_SETTLE + Duration::from_millis(10)
        ));

        // Window change / reject resets active composing state to false.
        draft.set_lua_composing(target.window, true, &sources, now, Some(&bridge));
        draft.clear_composing(target.window, &sources, now, Some(&bridge));
        assert_eq!(
            *bridge.composing_events.lock().unwrap(),
            [true, false, true, false]
        );
    }

    #[test]
    fn duplex_context_query_replies_immediately_and_respects_privacy_lock() -> Result<()> {
        use std::io::{BufRead, BufReader};

        let name = format!(
            r"\\.\pipe\typeriary-rime-context-test-{}-{}",
            std::process::id(),
            hex::encode(typeriary_poc_privacy_gateway::vault::Vault::generate_key().as_ref())
        );
        let reranker = Arc::new(ContextReranker::default());
        reranker.record_commit("昨天修复了命名管道超时问题");
        reranker.update_active_text("排查命名管道");

        let query_context = |seq: u64| -> Result<String> {
            let mut pipe = OpenOptions::new().read(true).write(true).open(&name)?;
            writeln!(
                pipe,
                r#"{{"v":1,"op":"context","reply":true,"source":"ctx-test","sequence":{seq}}}"#
            )?;
            pipe.flush()?;
            let mut reader = BufReader::new(pipe);
            let mut line = String::new();
            reader.read_line(&mut line)?;
            Ok(line)
        };

        with_pipe_workers_with_context(
            &name,
            &RimeTelemetry::default(),
            Some(Arc::clone(&reranker)),
            None,
            |receive| {
                // 1. Active context + session co-occurrence replied directly without touching `receive`.
                let line = query_context(1)?;
                assert!(line.ends_with('\n'));
                assert!(line.len() <= crate::rime_context::MAX_REPLY_BYTES);
                assert!(line.contains("命名管道\t"));
                assert!(line.contains("超时\t"));
                assert!(receive.try_recv().is_err());

                // 2. Privacy lock immediately returns empty "\n".
                reranker.set_privacy_locked(true);
                assert_eq!(query_context(2)?, "\n");

                // 3. Unlocking stays empty until new active text is observed.
                reranker.set_privacy_locked(false);
                assert_eq!(query_context(3)?, "\n");

                // 4. Unlocking cleared prior session commits; new active text still works and restricted focus returns empty "\n".
                reranker.update_active_text("排查命名管道");
                let unlocked = query_context(4)?;
                assert!(unlocked.contains("命名管道\t"));
                assert!(!unlocked.contains("超时\t"));
                reranker.record_commit("重新复现命名管道超时问题");
                assert!(query_context(5)?.contains("超时\t"));
                reranker.set_restricted(true);
                assert_eq!(query_context(6)?, "\n");

                // 5. Existing Enter duplex reply continues to work identically on the same pipe.
                thread::scope(|scope| {
                    let client = scope.spawn(|| -> Result<()> {
                        let mut pipe = OpenOptions::new().read(true).write(true).open(&name)?;
                        writeln!(pipe, r#"{{"v":1,"op":"enter","reply":true}}"#)?;
                        pipe.flush()?;
                        let mut response = [0; 2];
                        pipe.read_exact(&mut response)?;
                        assert_eq!(&response, b"1\n");
                        Ok(())
                    });
                    let event = receive.recv_timeout(Duration::from_secs(1))?;
                    assert_eq!(event.wire.event.op, RimeOp::Enter);
                    event.reply.unwrap().send(true)?;
                    client.join().unwrap()
                })
            },
        )
    }

    #[test]
    fn pipe_draft_and_uia_sources_sync_and_clear_context_reranker() {
        let now = Instant::now();
        let target = target();
        let sources = RimeContextSources::default();
        let reranker = Arc::new(ContextReranker::default());
        sources.set_context_reranker(Arc::clone(&reranker));
        reranker.record_commit("命名管道超时导致阻塞");

        let deduper = Mutex::default();
        let mut draft = PipeDraft::with_reranker(Some(Arc::clone(&reranker)));

        // Rime Commit updates active context for the target window.
        draft.edit(
            hint(RimeOp::Commit, "命名管道"),
            target,
            &sources,
            &deduper,
            None,
            now,
            inspected,
            || None,
        );
        let reply = reranker.format_reply_for_window(target.window);
        assert!(reply.contains("命名管道\t"));
        assert!(reply.contains("超时\t"));

        // Restricted UIA snapshot immediately clears active context.
        sources.publish_uia(
            &ContextSnapshot {
                access: Access::BlockedPassword,
                ..sample()
            },
            now + Duration::from_millis(1),
        );
        assert_eq!(reranker.format_reply(), "\n");

        // Normal UIA editable text restores active context for that window.
        let normal_at = now + Duration::from_millis(2);
        sources.publish_uia(&sample(), normal_at);
        sources.publish_uia_editable(&sample(), 7, "命名管道", normal_at);
        assert!(
            reranker
                .format_reply_for_window(target.window)
                .contains("超时\t")
        );

        // Rejecting focus clears active context immediately.
        draft.reject(target, &sources, None);
        assert_eq!(reranker.format_reply(), "\n");
    }

    #[test]
    fn usable_control_anchor_filters_oversized_containers_and_keeps_inputs() {
        let win = RECT {
            left: 100,
            top: 80,
            right: 1100,
            bottom: 800,
        };
        let to_rect = |l, t, r, b| AnchorRect {
            left: l,
            top: t,
            right: r,
            bottom: b,
        };
        assert_eq!(
            usable_control_anchor(to_rect(100, 80, 1100, 800), win, 96),
            None
        );
        assert_eq!(
            usable_control_anchor(to_rect(420, 80, 1100, 780), win, 96),
            None
        );
        let input_box = to_rect(420, 620, 1080, 780);
        assert_eq!(usable_control_anchor(input_box, win, 96), Some(input_box));

        let compact_win = RECT {
            left: 100,
            top: 100,
            right: 400,
            bottom: 280,
        };
        let compact_input = to_rect(120, 160, 380, 260);
        assert_eq!(
            usable_control_anchor(compact_input, compact_win, 96),
            Some(compact_input)
        );
    }

    #[test]
    fn transient_unavailable_access_does_not_trip_privacy_denied() {
        let now = Instant::now();
        let sources = RimeContextSources::default();
        sources.publish_uia(
            &ContextSnapshot {
                access: Access::Unavailable,
                ..sample()
            },
            now,
        );
        assert!(!sources.privacy_denied(target().window, now));

        for denied in [
            Access::BlockedPassword,
            Access::BlockedProcess,
            Access::Elevated,
        ] {
            sources.publish_uia(
                &ContextSnapshot {
                    access: denied,
                    ..sample()
                },
                now,
            );
            assert!(sources.privacy_denied(target().window, now));
        }
    }

    #[test]
    fn late_wechat_peer_and_transient_drop_preserve_active_draft() {
        let now = Instant::now();
        let target = target();
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut draft = PipeDraft::default();

        draft.edit(
            hint(RimeOp::Commit, "你好"),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now,
            inspected,
            || None,
        );
        assert_eq!(draft.composer.context().unwrap().peer_name, None);
        assert_eq!(bridge.clears.load(Ordering::Relaxed), 0);

        sources.publish_wechat(target.window, Some("张三".into()));
        draft.edit(
            hint(RimeOp::Commit, "世界"),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now + Duration::from_millis(10),
            inspected,
            || None,
        );
        assert_eq!(draft.composer.draft_text(), Some("你好世界"));
        assert_eq!(
            draft.composer.context().unwrap().peer_name.as_deref(),
            Some("张三")
        );
        assert_eq!(bridge.clears.load(Ordering::Relaxed), 0);
        assert_eq!(
            bridge.contexts.lock().unwrap().as_slice(),
            [Some("张三".to_owned())]
        );

        // Transient OCR miss must not clear or reset active peer.
        sources.publish_wechat(target.window, None);
        draft.edit(
            hint(RimeOp::Commit, "！"),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now + Duration::from_millis(20),
            inspected,
            || None,
        );
        assert_eq!(draft.composer.draft_text(), Some("你好世界！"));
        assert_eq!(
            draft.composer.context().unwrap().peer_name.as_deref(),
            Some("张三")
        );
        assert_eq!(bridge.clears.load(Ordering::Relaxed), 0);

        // Switching to a genuinely different peer suspends and clears.
        sources.publish_wechat(target.window, Some("李四".into()));
        draft.edit(
            hint(RimeOp::Commit, "嗨"),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now + Duration::from_millis(30),
            inspected,
            || None,
        );
        assert_eq!(draft.composer.draft_text(), Some("嗨"));
        assert_eq!(
            draft.composer.context().unwrap().peer_name.as_deref(),
            Some("李四")
        );
        assert_eq!(bridge.clears.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn single_line_rime_commit_triggers_immediately_while_multiline_recovers_if_control_drops() {
        let now = Instant::now();
        let target_full = target();
        let target_no_ctrl = InputFocus {
            control: None,
            ..target_full
        };
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut draft = PipeDraft::default();

        // Single-line UIA scope + composing settle window still summons immediately on Commit.
        sources.publish_uia_scope(
            &sample(),
            Some((7, "")),
            Some(7),
            Some(FocusTextScope {
                editable: true,
                multiline: false,
                current_line: Some(String::new()),
                ..Default::default()
            }),
            now,
        );
        draft.set_lua_composing(target_full.window, true, &sources, now, Some(&bridge));
        draft.set_lua_composing(
            target_full.window,
            false,
            &sources,
            now + Duration::from_millis(10),
            Some(&bridge),
        );
        draft.edit(
            hint(RimeOp::Commit, "测试"),
            target_full,
            &sources,
            &deduper,
            Some(&bridge),
            now + Duration::from_millis(10),
            inspected,
            || None,
        );
        assert_eq!(bridge.drafts.lock().unwrap().as_slice(), ["测试"]);

        // Multiline/oversized doc defers to pending_edit and still recovers even if control drops.
        let t2 = now + Duration::from_millis(50);
        sources.publish_uia_scope(
            &sample(),
            None,
            Some(7),
            Some(FocusTextScope {
                editable: true,
                multiline: true,
                current_line: Some("第一行".into()),
                ..Default::default()
            }),
            t2,
        );
        draft.edit(
            hint(RimeOp::Commit, "加字"),
            target_full,
            &sources,
            &deduper,
            Some(&bridge),
            t2,
            inspected,
            || None,
        );
        assert_eq!(bridge.drafts.lock().unwrap().len(), 1);
        sources.publish_uia_scope(
            &sample(),
            None,
            None,
            Some(FocusTextScope {
                editable: true,
                multiline: true,
                current_line: Some("第一行加字".into()),
                ..Default::default()
            }),
            t2 + Duration::from_millis(10),
        );
        draft.poll_translation(
            target_no_ctrl,
            &sources,
            t2 + Duration::from_millis(160),
            Some(&bridge),
            inspected,
        );
        assert_eq!(
            bridge.drafts.lock().unwrap().as_slice(),
            ["测试", "第一行加字"]
        );
    }

    #[test]
    fn voice_commit_queue_bounds_skips_empty_and_drains_in_order() {
        let now = Instant::now();
        let window = (100u64, 42u32);
        let sources = RimeContextSources::default();
        sources.push_voice_commit(window, "   ".into(), now);
        assert!(sources.take_voice_commits().is_empty());

        for i in 0..20 {
            sources.push_voice_commit(window, format!("词{i}"), now);
        }
        let drained = sources.take_voice_commits();
        assert_eq!(drained.len(), 16);
        assert_eq!(drained.first().unwrap().1, "词4");
        assert_eq!(drained.last().unwrap().1, "词19");
        assert!(sources.take_voice_commits().is_empty());

        assert!(!sources.recent_rime_window(window, now, Duration::from_secs(5)));
        sources.record_rime_window(window, now);
        assert!(sources.recent_rime_window(window, now, Duration::from_secs(5)));
    }

    #[test]
    fn normalize_dialog_title_strips_badges_and_dirty_markers_without_touching_years() {
        assert_eq!(normalize_dialog_title("  * (1) Chat A  "), "Chat A");
        assert_eq!(normalize_dialog_title("●• [999+] * Chat A"), "Chat A");
        assert_eq!(normalize_dialog_title("(12) Chat A"), "Chat A");
        assert_eq!(normalize_dialog_title("(2026) Roadmap"), "(2026) Roadmap");
        assert_eq!(normalize_dialog_title("(1)Roadmap"), "(1)Roadmap");
        assert_eq!(normalize_dialog_title("(1)"), "(1)");
        assert_eq!(normalize_dialog_title("* "), "*");
    }

    #[test]
    fn scope_translation_never_falls_back_to_draft_when_uia_full_text_is_empty() {
        let target = target();
        let mut translation = ScopeTranslation::default();
        let mut observed = ObservedScope {
            window: target.window,
            focus: target.hwnd,
            control: target.control,
            peer: None,
            dialog_title: None,
            observed_at: Instant::now(),
            scope: FocusTextScope {
                editable: true,
                current_line: Some("你好".into()),
                ..Default::default()
            },
            full_text: Some("你好".into()),
        };
        assert_eq!(
            translation.update(
                target,
                Some(&observed),
                None,
                None,
                Some("你好"),
                true,
                false
            ),
            Some(Some(TranslatePayload::current_line(
                "你好",
                Some("你好".into()),
                false
            )))
        );
        for blank in ["", "  \n", "\u{200b}\u{feff} "] {
            observed.full_text = Some(blank.into());
            observed.scope.current_line = None;
            let was_active = translation.active.is_some();
            assert_eq!(
                translation.update(
                    target,
                    Some(&observed),
                    None,
                    None,
                    Some("旧草稿"),
                    false,
                    false
                ),
                was_active.then_some(None)
            );
            assert!(translation.active.is_none());
        }
    }

    #[test]
    fn empty_box_clears_even_without_uia_fingerprint_change_or_full_text() {
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut state = PipeDraft::default();
        let target = target();
        let now = Instant::now();

        // Baseline buffer fingerprint is hash("").
        sources.publish_uia_scope(
            &sample(),
            Some((7, "")),
            target.control,
            Some(FocusTextScope {
                editable: true,
                ..Default::default()
            }),
            now,
        );
        // Simulate Rime typing while UIA still reports empty text (same fingerprint).
        state.edit(
            hint(RimeOp::Commit, "你好"),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now,
            inspected,
            || None,
        );
        state.translation.pending_edit = None;
        state.translation.active = Some(TranslatePayload::current_line("你好", None, false));
        state.translation.target = Some(ScopeTarget {
            focus: target,
            control: target.control,
            peer: None,
            dialog_title: None,
        });
        // Post-edit UIA poll still observes empty text (same fingerprint as baseline "").
        let t1 = now + Duration::from_millis(1);
        sources.publish_uia_scope(
            &sample(),
            Some((7, "")),
            target.control,
            Some(FocusTextScope {
                editable: true,
                ..Default::default()
            }),
            t1,
        );
        assert!(!sources.has_uia_edit(target.window, t1));
        state.poll_translation(target, &sources, t1, Some(&bridge), inspected);
        assert!(state.translation.active.is_none());
        assert!(state.composer.draft_text().is_none());
        assert_eq!(bridge.clears.load(Ordering::Relaxed), 1);

        // Full text None (oversized doc) with empty current_line also clears.
        let t2 = now + Duration::from_millis(5);
        sources.publish_uia_scope(
            &sample(),
            None,
            target.control,
            Some(FocusTextScope {
                editable: true,
                current_line: Some("".into()),
                ..Default::default()
            }),
            t2,
        );
        state.translation.active = Some(TranslatePayload::current_line("旧行", None, true));
        state.translation.target = Some(ScopeTarget {
            focus: target,
            control: target.control,
            peer: None,
            dialog_title: None,
        });
        state.poll_translation(target, &sources, t2, Some(&bridge), inspected);
        assert!(state.translation.active.is_none());
        assert_eq!(bridge.clears.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn single_char_backspace_clears_translation_immediately() {
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut state = PipeDraft::default();
        let target = target();
        let now = Instant::now();
        sources.publish_uia_scope(
            &sample(),
            Some((7, "a")),
            target.control,
            Some(FocusTextScope {
                editable: true,
                current_line: Some("a".into()),
                ..Default::default()
            }),
            now,
        );
        state.edit(
            Edit::Uia,
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now,
            inspected,
            || None,
        );
        let typed = now + Duration::from_millis(1);
        sources.publish_uia_scope(
            &sample(),
            Some((7, "你")),
            target.control,
            Some(FocusTextScope {
                editable: true,
                current_line: Some("你".into()),
                ..Default::default()
            }),
            typed,
        );
        state.edit(
            Edit::Uia,
            target,
            &sources,
            &deduper,
            Some(&bridge),
            typed,
            inspected,
            || None,
        );
        assert!(state.translation.active.is_some());
        state.edit(
            hint(RimeOp::Backspace, ""),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            typed + Duration::from_millis(1),
            inspected,
            || None,
        );
        assert!(state.translation.active.is_none());
        assert!(state.composer.draft_text().is_none());
        assert!(state.translation.pending_edit.is_none());
        assert_eq!(bridge.clears.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn focus_control_peer_and_dialog_title_switches_clear_without_fake_edits() {
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut state = PipeDraft::default();
        let target = target();
        let now = Instant::now();
        let snap = |title: &str, peer: Option<&str>| ContextSnapshot {
            window_title: title.into(),
            peer_name: peer.map(str::to_owned),
            ..sample()
        };
        let seed_editable = |state: &mut PipeDraft, snap: &ContextSnapshot, text: &str, at| {
            sources.publish_uia(snap, at);
            sources.publish_uia_scope(
                snap,
                Some((7, "")),
                Some(7),
                Some(FocusTextScope {
                    editable: true,
                    ..Default::default()
                }),
                at,
            );
            sources.publish_uia_scope(
                snap,
                Some((7, text)),
                Some(7),
                Some(FocusTextScope {
                    editable: true,
                    current_line: Some(text.into()),
                    ..Default::default()
                }),
                at,
            );
            state.edit(
                Edit::Uia,
                target,
                &sources,
                &deduper,
                Some(&bridge),
                at,
                inspected,
                || None,
            );
            assert!(state.translation.active.is_some());
        };

        // 1. Seed in Chat A.
        let t0 = now;
        sources.publish_uia(&snap("Chat A", None), t0);
        sources.publish_uia_scope(
            &snap("Chat A", None),
            Some((7, "")),
            Some(7),
            Some(FocusTextScope {
                editable: true,
                ..Default::default()
            }),
            t0,
        );
        seed_editable(
            &mut state,
            &snap("Chat A", None),
            "你好",
            t0 + Duration::from_millis(1),
        );
        assert!(state.translation.active.is_some());

        // 2. Dirty marker and unread badge keep the same dialog open.
        let t1 = t0 + Duration::from_millis(2);
        sources.publish_uia(&snap("(1) * Chat A", None), t1);
        sources.publish_uia_scope(
            &snap("(1) * Chat A", None),
            Some((7, "你好")),
            Some(7),
            Some(FocusTextScope {
                editable: true,
                current_line: Some("你好".into()),
                ..Default::default()
            }),
            t1,
        );
        state.observe(target, &sources, t1, Some(&bridge));
        state.poll_translation(target, &sources, t1, Some(&bridge), inspected);
        assert!(state.translation.active.is_some());
        assert_eq!(bridge.clears.load(Ordering::Relaxed), 0);

        // 3. Dialog title switches to Chat B reusing control_id 7: clears & does NOT fire fake edit.
        let t2 = t0 + Duration::from_millis(3);
        sources.publish_uia(&snap("Chat B", None), t2);
        sources.publish_uia_scope(
            &snap("Chat B", None),
            Some((7, "已有草稿")),
            Some(7),
            Some(FocusTextScope {
                editable: true,
                current_line: Some("已有草稿".into()),
                ..Default::default()
            }),
            t2,
        );
        assert!(!sources.has_uia_edit(target.window, t2));
        state.observe(target, &sources, t2, Some(&bridge));
        state.poll_translation(target, &sources, t2, Some(&bridge), inspected);
        assert!(state.translation.active.is_none());
        let clears_after_title = bridge.clears.load(Ordering::Relaxed);
        assert!(clears_after_title >= 1);

        // 4. Switching to a custom non-editable control with text_scope: None via scope_control_id clears.
        let t3 = t0 + Duration::from_millis(4);
        seed_editable(&mut state, &snap("Chat B", None), "再见", t3);
        let t4 = t0 + Duration::from_millis(5);
        sources.publish_uia_scope(&snap("Chat B", None), None, Some(99), None, t4);
        let moved = InputFocus {
            control: sources.focused_control(target.window, target.hwnd, t4),
            ..target
        };
        assert_eq!(moved.control, Some(99));
        state.poll_translation(moved, &sources, t4, Some(&bridge), inspected);
        assert!(state.translation.active.is_none());
        assert!(bridge.clears.load(Ordering::Relaxed) > clears_after_title);

        // 5. Switching to FocusTextScope { editable: false, .. } clears.
        let t5 = t0 + Duration::from_millis(6);
        let clears_before_ro = bridge.clears.load(Ordering::Relaxed);
        seed_editable(&mut state, &snap("Chat B", None), "继续", t5);
        let t6 = t0 + Duration::from_millis(7);
        sources.publish_uia_scope(
            &snap("Chat B", None),
            None,
            Some(7),
            Some(FocusTextScope {
                editable: false,
                ..Default::default()
            }),
            t6,
        );
        state.poll_translation(target, &sources, t6, Some(&bridge), inspected);
        assert!(state.translation.active.is_none());
        assert!(bridge.clears.load(Ordering::Relaxed) > clears_before_ro);

        // 6. Peer switching Some("甲") -> Some("乙") and Some("甲") -> None clears.
        let t7 = t0 + Duration::from_millis(8);
        let clears_before_peer = bridge.clears.load(Ordering::Relaxed);
        sources.publish_wechat(target.window, Some("甲".into()));
        seed_editable(&mut state, &snap("WeChat", Some("甲")), "你好甲", t7);
        assert!(state.translation.active.is_some());
        let t8 = t0 + Duration::from_millis(9);
        sources.publish_wechat(target.window, Some("乙".into()));
        sources.publish_uia(&snap("WeChat", Some("乙")), t8);
        sources.publish_uia_scope(
            &snap("WeChat", Some("乙")),
            Some((7, "你好乙")),
            Some(7),
            Some(FocusTextScope {
                editable: true,
                current_line: Some("你好乙".into()),
                ..Default::default()
            }),
            t8,
        );
        state.observe(target, &sources, t8, Some(&bridge));
        state.poll_translation(target, &sources, t8, Some(&bridge), inspected);
        assert!(state.translation.active.is_none());
        let clears_after_peer_b = bridge.clears.load(Ordering::Relaxed);
        assert!(clears_after_peer_b > clears_before_peer);

        let t9 = t0 + Duration::from_millis(10);
        seed_editable(&mut state, &snap("WeChat", Some("乙")), "你好乙二", t9);
        assert!(state.translation.active.is_some());
        let t10 = t0 + Duration::from_millis(11);
        sources.publish_wechat(target.window, None);
        sources.publish_uia(&snap("WeChat", None), t10);
        sources.publish_uia_scope(
            &snap("WeChat", None),
            Some((7, "无联系人")),
            Some(7),
            Some(FocusTextScope {
                editable: true,
                current_line: Some("无联系人".into()),
                ..Default::default()
            }),
            t10,
        );
        state.observe(target, &sources, t10, Some(&bridge));
        state.poll_translation(target, &sources, t10, Some(&bridge), inspected);
        assert!(state.translation.active.is_none());
        assert!(bridge.clears.load(Ordering::Relaxed) > clears_after_peer_b);
    }

    #[test]
    fn focused_control_tolerates_none_hwnd_while_separating_distinct_hwnds() {
        let sources = RimeContextSources::default();
        let now = Instant::now();
        let ctx = ContextSnapshot {
            window_id: 100,
            process_id: 200,
            process_name: "dingtalk.exe".into(),
            window_title: "钉钉".into(),
            access: Access::Normal,
            ..Default::default()
        };
        sources.publish_uia_scope(
            &ctx,
            Some((42, "hello")),
            Some(42),
            Some(FocusTextScope {
                editable: true,
                current_line: Some("hello".into()),
                ..Default::default()
            }),
            now,
        );
        // Same window with None focus HWND should still resolve control 42.
        let got_none = sources.focused_control((100, 200), None, now);
        assert_eq!(got_none, Some(42));
        // If current focus HWND is explicitly different from a stored non-zero HWND, return None.
        {
            let mut edits = sources.editable.lock().unwrap();
            edits.focused_control.as_mut().unwrap().focus = Some(11);
            edits.current.as_mut().unwrap().focus = Some(11);
        }
        assert_eq!(sources.focused_control((100, 200), Some(11), now), Some(42));
        assert_eq!(sources.focused_control((100, 200), None, now), Some(42));
        assert_eq!(sources.focused_control((100, 200), Some(22), now), None);
    }

    #[test]
    fn poll_translation_checked_preserves_draft_on_transient_and_clears_on_denied() {
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let mut state = PipeDraft::default();
        let target = target();
        let t0 = Instant::now();

        let snap = sample();
        sources.publish_uia(&snap, t0);
        sources.publish_uia_scope(
            &snap,
            Some((7, "你好")),
            Some(7),
            Some(FocusTextScope {
                editable: true,
                current_line: Some("你好".into()),
                ..Default::default()
            }),
            t0,
        );
        let deduper = Mutex::default();
        state.edit(
            hint(RimeOp::Commit, "你好"),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            t0,
            inspected,
            || None,
        );
        assert!(state.translation.active.is_some());
        let clears_before = bridge.clears.load(Ordering::Relaxed);

        // Trigger a selection update that invokes inspect_outcome during polling.
        let t1 = t0 + COMPOSING_UIA_SETTLE + Duration::from_millis(50);
        sources.publish_uia(&snap, t1);
        sources.publish_uia_scope(
            &snap,
            Some((7, "你好世界")),
            Some(7),
            Some(FocusTextScope {
                editable: true,
                current_line: Some("你好世界".into()),
                ..Default::default()
            }),
            t1,
        );

        // Transient stall keeps active translation and emits zero clears.
        state.poll_translation_checked(target, &sources, t1, Some(&bridge), || {
            InspectOutcome::Transient
        });
        assert!(state.translation.active.is_some());
        assert_eq!(bridge.clears.load(Ordering::Relaxed), clears_before);

        // Explicit Denied clears active translation immediately.
        state.poll_translation_checked(target, &sources, t1, Some(&bridge), || {
            InspectOutcome::Denied
        });
        assert!(state.translation.active.is_none());
        assert!(bridge.clears.load(Ordering::Relaxed) > clears_before);
    }

    #[test]
    fn voice_commit_survives_lagging_empty_uia_during_settle_then_clears_when_truly_emptied() {
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut state = PipeDraft::default();
        let target = target();
        let t0 = Instant::now();

        // Empty editable input box before speaking.
        sources.publish_uia(&sample(), t0);
        sources.publish_uia_scope(
            &sample(),
            Some((7, "")),
            Some(7),
            Some(FocusTextScope {
                editable: true,
                ..Default::default()
            }),
            t0,
        );

        // Voice input injects text and pushes a voice commit.
        let t1 = t0 + Duration::from_millis(5);
        sources.push_voice_commit(target.window, "明天开会".into(), t1);
        let commits = sources.take_voice_commits();
        assert_eq!(commits.len(), 1);
        state.edit(
            hint(RimeOp::Commit, &commits[0].1),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            t1,
            inspected,
            || None,
        );
        assert_eq!(bridge.drafts.lock().unwrap().as_slice(), ["明天开会"]);
        assert!(state.translation.active.is_some());

        // Lagging empty UIA snapshot during settle window must NOT wipe the voice translation.
        let t2 = t1 + Duration::from_millis(30);
        sources.publish_uia_scope(
            &sample(),
            Some((7, "")),
            Some(7),
            Some(FocusTextScope {
                editable: true,
                ..Default::default()
            }),
            t2,
        );
        state.poll_translation(target, &sources, t2, Some(&bridge), inspected);
        assert!(state.translation.active.is_some());
        assert_eq!(bridge.clears.load(Ordering::Relaxed), 0);

        // After the settle window, a genuine empty UIA snapshot clears the translation.
        let t3 = t1 + COMPOSING_UIA_SETTLE + Duration::from_millis(20);
        sources.publish_uia_scope(
            &sample(),
            Some((7, "")),
            Some(7),
            Some(FocusTextScope {
                editable: true,
                ..Default::default()
            }),
            t3,
        );
        state.poll_translation(target, &sources, t3, Some(&bridge), inspected);
        assert!(state.translation.active.is_none());
        assert_eq!(bridge.clears.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn receive_ordered_does_not_stall_sync_reply_events() {
        let (_tx, rx) = mpsc::channel();
        let (reply_tx, _reply_rx) = mpsc::sync_channel(1);
        let telemetry = RimeTelemetry::default();
        let first = Received {
            wire: parse_wire_event(
                r#"{"v":1,"op":"enter","reply":true,"source":"s","sequence":1}"#,
            )
            .unwrap(),
            window: (1, 1),
            received_at: Instant::now(),
            reply: Some(reply_tx),
        };
        let start = Instant::now();
        let batch = receive_ordered(first, &rx, &telemetry);
        let elapsed = start.elapsed();
        assert_eq!(batch.len(), 1);
        assert!(
            elapsed < ORDERING_WINDOW,
            "sync reply waited {elapsed:?} >= {ORDERING_WINDOW:?}"
        );
    }

    #[test]
    fn unavailable_access_does_not_report_fresh_uia_while_password_denies() {
        let now = Instant::now();
        let sources = RimeContextSources::default();
        let window = target().window;

        sources.publish_uia(&sample(), now);
        assert!(sources.has_fresh_uia(window, now));
        assert!(!sources.privacy_denied(window, now));

        sources.publish_uia(
            &ContextSnapshot {
                access: Access::Unavailable,
                ..sample()
            },
            now,
        );
        assert!(!sources.has_fresh_uia(window, now));
        assert!(!sources.privacy_denied(window, now));

        sources.publish_uia(
            &ContextSnapshot {
                access: Access::BlockedPassword,
                ..sample()
            },
            now,
        );
        assert!(!sources.has_fresh_uia(window, now));
        assert!(sources.privacy_denied(window, now));
    }

    #[test]
    fn observe_tolerates_transient_none_hwnd_and_suspends_on_different_hwnd() {
        let now = Instant::now();
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut draft = PipeDraft::default();
        let initial = InputFocus {
            window: (u64::MAX, 123),
            hwnd: Some(0x1111),
            control: Some(7),
        };

        draft.edit(
            hint(RimeOp::Commit, "你好"),
            initial,
            &sources,
            &deduper,
            Some(&bridge),
            now,
            inspected,
            || None,
        );
        assert_eq!(draft.approved_focus, Some(0x1111));
        assert_eq!(draft.composer.draft_text(), Some("你好"));

        // Transient hwndFocus == 0 (None) micro-bounce keeps active draft and approved_focus.
        let bounced = InputFocus {
            hwnd: None,
            control: None,
            ..initial
        };
        draft.observe(
            bounced,
            &sources,
            now + Duration::from_millis(5),
            Some(&bridge),
        );
        assert_eq!(draft.approved_focus, Some(0x1111));
        assert_eq!(draft.approved_control, Some(7));
        assert_eq!(draft.composer.draft_text(), Some("你好"));
        assert_eq!(bridge.clears.load(Ordering::Relaxed), 0);

        // Switching to a different non-zero child HWND suspends immediately.
        let other_hwnd = InputFocus {
            hwnd: Some(0x2222),
            ..initial
        };
        draft.observe(
            other_hwnd,
            &sources,
            now + Duration::from_millis(10),
            Some(&bridge),
        );
        assert!(draft.composer.draft_text().is_none());
        assert_eq!(bridge.clears.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn direct_rime_edit_settle_prevents_lagging_empty_uia_from_clearing_draft() {
        let now = Instant::now();
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut draft = PipeDraft::default();
        let target = target();

        sources.publish_uia(&sample(), now);
        sources.publish_uia_scope(
            &sample(),
            Some((7, "")),
            Some(7),
            Some(FocusTextScope {
                editable: true,
                ..Default::default()
            }),
            now,
        );

        // Direct ASCII/Commit without RimeOp::Composing sets the Rime settle window.
        draft.edit(
            hint(RimeOp::Ascii, "hi"),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now,
            inspected,
            || None,
        );
        let during_settle = now + Duration::from_millis(30);
        sources.publish_uia_scope(
            &sample(),
            Some((7, "")),
            Some(7),
            Some(FocusTextScope {
                editable: true,
                ..Default::default()
            }),
            during_settle,
        );
        assert!(!sources.is_editable_empty_since(target.window, target.hwnd, now, during_settle));

        // After COMPOSING_UIA_SETTLE expires, a freshly observed empty UIA snapshot clears.
        let after_settle = now + COMPOSING_UIA_SETTLE + Duration::from_millis(20);
        sources.publish_uia_scope(
            &sample(),
            Some((7, "")),
            Some(7),
            Some(FocusTextScope {
                editable: true,
                ..Default::default()
            }),
            after_settle,
        );
        assert!(sources.is_editable_empty_since(target.window, target.hwnd, now, after_settle));
    }

    #[test]
    fn enter_clears_window_on_cached_approval_peer_mismatch_and_non_editable_early_exit() {
        let now = Instant::now();
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut draft = PipeDraft::default();
        let target = target();

        // 1. Enter with cached_approval peer mismatch clears the window instead of suspending it.
        sources.publish_wechat(target.window, Some("甲".into()));
        draft.edit(
            hint(RimeOp::Commit, "敏感旧消息"),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now,
            inspected,
            || None,
        );
        assert_eq!(draft.composer.draft_text(), Some("敏感旧消息"));

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let inspect_calls = AtomicUsize::new(0);
        let mut committed = Vec::new();
        draft
            .handle_terminal(
                RimePipeEvent {
                    v: 1,
                    op: RimeOp::Enter,
                    text: String::new(),
                },
                target,
                target.window,
                Some(reply_tx),
                &sources,
                &deduper,
                Some(&bridge),
                now,
                || {
                    if inspect_calls.fetch_add(1, Ordering::Relaxed) == 0 {
                        // Simulate peer switching between IME reply and post-reply UIA check.
                        sources.publish_wechat(target.window, Some("乙".into()));
                    }
                    inspected()
                },
                || true,
                |c| {
                    committed.push(c);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(reply_rx.try_recv().ok(), Some(false));
        assert!(committed.is_empty());
        assert!(draft.composer.draft_text().is_none());
        let old_ctx = RimeContext {
            window_id: target.window.0,
            process_id: target.window.1,
            app: "editor.exe".into(),
            window_title: String::new(),
            peer_name: Some("甲".into()),
        };
        assert_eq!(
            draft.composer.suspended_text(&old_ctx, target.hwnd, now),
            None
        );
        assert!(bridge.clears.load(Ordering::Relaxed) >= 1);

        // 2. Non-editable early exit clears window draft and invalidates seed.
        sources.publish_wechat(target.window, Some("乙".into()));
        sources.publish_uia_editable(&sample(), 7, "残余文本", now);
        draft.edit(
            hint(RimeOp::Commit, "残余文本"),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now,
            inspected,
            || None,
        );
        assert!(draft.composer.draft_text().is_some());
        let clears_before = bridge.clears.load(Ordering::Relaxed);
        draft.clear_window_state(
            target.window,
            Some(target.window),
            &sources,
            now,
            Some(&bridge),
        );
        assert!(draft.composer.draft_text().is_none());
        assert!(sources.uia_editable(&old_ctx, target.hwnd, now).is_none());
        assert!(bridge.clears.load(Ordering::Relaxed) > clears_before);
    }

    #[test]
    fn enter_purges_all_suspended_tuples_for_window_across_peers_and_focus() {
        let now = Instant::now();
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut draft = PipeDraft::default();
        let target = target();

        let other_window = (target.window.0 - 10, target.window.1);
        let other_ctx = RimeContext {
            window_id: other_window.0,
            process_id: other_window.1,
            app: "other.exe".into(),
            window_title: "Other".into(),
            peer_name: Some("他窗".into()),
        };
        draft.composer.ingest_focused(
            other_ctx.clone(),
            RimePipeEvent {
                v: 1,
                op: RimeOp::Commit,
                text: "保留他窗".into(),
            },
            Some(99),
            now,
        );
        draft.composer.suspend(Some(99), now);

        let peer_a = RimeContext {
            window_id: target.window.0,
            process_id: target.window.1,
            app: "editor.exe".into(),
            window_title: String::new(),
            peer_name: Some("甲".into()),
        };
        let peer_b = RimeContext {
            peer_name: Some("乙".into()),
            ..peer_a.clone()
        };
        draft.composer.ingest_focused(
            peer_a.clone(),
            RimePipeEvent {
                v: 1,
                op: RimeOp::Commit,
                text: "旧甲".into(),
            },
            Some(1),
            now,
        );
        draft.composer.suspend(Some(1), now);
        draft.composer.ingest_focused(
            peer_b.clone(),
            RimePipeEvent {
                v: 1,
                op: RimeOp::Commit,
                text: "旧乙".into(),
            },
            Some(2),
            now,
        );
        draft.composer.suspend(Some(2), now);

        // Active draft under peer C.
        sources.publish_wechat(target.window, Some("丙".into()));
        draft.edit(
            hint(RimeOp::Commit, "新消息"),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now,
            inspected,
            || None,
        );
        let mut committed = Vec::new();
        draft
            .handle_terminal(
                RimePipeEvent {
                    v: 1,
                    op: RimeOp::Enter,
                    text: String::new(),
                },
                target,
                target.window,
                None,
                &sources,
                &deduper,
                Some(&bridge),
                now,
                inspected,
                || true,
                |c| {
                    committed.push(c.text);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(committed, ["新消息"]);
        assert!(draft.composer.draft_text().is_none());
        assert_eq!(draft.composer.suspended_text(&peer_a, Some(1), now), None);
        assert_eq!(draft.composer.suspended_text(&peer_b, Some(2), now), None);
        // Other window's suspended draft is unaffected.
        assert_eq!(
            draft.composer.suspended_text(&other_ctx, Some(99), now),
            Some("保留他窗")
        );
    }

    #[test]
    fn post_settle_uia_reconciliation_overwrites_drifted_draft_and_updates_translation() {
        let t0 = Instant::now();
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut draft = PipeDraft::default();
        let target = target();

        // Start with UIA baseline and type via Rime.
        sources.publish_uia(&sample(), t0);
        sources.publish_uia_scope(
            &sample(),
            Some((7, "开头")),
            target.control,
            Some(FocusTextScope {
                editable: true,
                current_line: Some("开头".into()),
                ..Default::default()
            }),
            t0,
        );
        draft.edit(
            hint(RimeOp::Commit, "幽灵结尾"),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            t0,
            inspected,
            || None,
        );
        assert_eq!(draft.composer.draft_text(), Some("开头幽灵结尾"));

        // User deletes "幽灵" in the middle of the box; UIA shows ground truth "开头结尾".
        // Before settle deadline, reconciliation waits.
        let before_settle = t0 + COMPOSING_UIA_SETTLE - Duration::from_millis(20);
        sources.publish_uia_scope(
            &sample(),
            Some((7, "开头结尾")),
            target.control,
            Some(FocusTextScope {
                editable: true,
                current_line: Some("开头结尾".into()),
                ..Default::default()
            }),
            before_settle,
        );
        // Simulate suppress having already cleared `seen = edit_seq`.
        sources.suppress_uia_edit(target.window, Some(t0 + Duration::from_millis(1)));
        draft.poll_translation(target, &sources, before_settle, Some(&bridge), inspected);
        assert_eq!(draft.composer.draft_text(), Some("开头幽灵结尾"));

        // After settle deadline, poll_translation reconciles draft and updates translation bar.
        let after_settle = t0 + COMPOSING_UIA_SETTLE + Duration::from_millis(20);
        sources.publish_uia_scope(
            &sample(),
            Some((7, "开头结尾")),
            target.control,
            Some(FocusTextScope {
                editable: true,
                current_line: Some("开头结尾".into()),
                ..Default::default()
            }),
            after_settle,
        );
        draft.poll_translation(target, &sources, after_settle, Some(&bridge), inspected);
        assert_eq!(draft.composer.draft_text(), Some("开头结尾"));
        assert_eq!(
            draft.translation.active.as_ref().map(|p| p.text.as_str()),
            Some("开头结尾")
        );
        assert_eq!(
            draft
                .translation
                .active
                .as_ref()
                .and_then(|p| p.full_text.as_deref()),
            Some("开头结尾")
        );
        assert_eq!(
            bridge.drafts.lock().unwrap().last().map(String::as_str),
            Some("开头结尾")
        );
    }

    #[test]
    fn unmerged_rime_edit_does_not_mark_live_uia_correction_seen() {
        let t0 = Instant::now();
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut draft = PipeDraft::default();
        let target = target();

        // Active composer holds drifted text "旧甲乙".
        draft.edit(
            hint(RimeOp::Commit, "旧甲乙"),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            t0,
            inspected,
            || None,
        );
        // Host UIA reports a new edit "甲乙" (not matching draft + commit).
        let t1 = t0 + Duration::from_millis(10);
        sources.publish_uia_editable(&sample(), 7, "甲", t1);
        let t2 = t1 + Duration::from_millis(10);
        sources.publish_uia_editable(&sample(), 7, "甲乙", t2);
        assert!(sources.has_uia_edit(target.window, t2));

        // A Rime Backspace that doesn't match the live text must NOT discard the pending UIA edit.
        draft.edit(
            hint(RimeOp::Backspace, ""),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            t2,
            inspected,
            || None,
        );
        // draft is "旧甲" != "甲乙", and merged was None, so live UIA edit stays pending!
        assert!(sources.has_uia_edit(target.window, t2));
    }

    #[test]
    fn resync_schedules_reconcile_in_uia_mode_and_clears_blind_composer() {
        let now = Instant::now();
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut draft = PipeDraft::default();
        let target = target();

        // 1. UIA mode: editable with full_text -> schedules pending_edit without clearing HUD.
        sources.publish_uia_scope(
            &sample(),
            Some((7, "你好")),
            target.control,
            Some(FocusTextScope {
                editable: true,
                current_line: Some("你好".into()),
                ..Default::default()
            }),
            now,
        );
        draft.edit(
            hint(RimeOp::Commit, "你好"),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now,
            inspected,
            || None,
        );
        let clears_before = bridge.clears.load(Ordering::Relaxed);
        draft.translation.pending_edit = None;
        draft.handle_resync(target, &sources, now, Some(&bridge));
        assert!(draft.translation.pending_edit.is_some());
        assert_eq!(draft.composer.draft_text(), Some("你好"));
        assert_eq!(bridge.clears.load(Ordering::Relaxed), clears_before);

        // 2. Blind mode: full_text is None -> clears composer and hides HUD immediately.
        sources.publish_uia_scope(
            &sample(),
            None,
            target.control,
            Some(FocusTextScope {
                editable: true,
                current_line: Some("你好".into()),
                ..Default::default()
            }),
            now + Duration::from_millis(5),
        );
        draft.handle_resync(
            target,
            &sources,
            now + Duration::from_millis(5),
            Some(&bridge),
        );
        assert!(draft.composer.draft_text().is_none());
        assert!(bridge.clears.load(Ordering::Relaxed) > clears_before);
    }

    #[test]
    fn blind_click_reset_clears_stale_buffer_on_next_rime_commit_without_gluing() {
        let now = Instant::now();
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut draft = PipeDraft::default();
        let target = target();

        // Blind mode: no full_text.
        draft.edit(
            hint(RimeOp::Commit, "旧消息"),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now,
            inspected,
            || None,
        );
        assert_eq!(draft.composer.draft_text(), Some("旧消息"));

        // Clicking outside host process (e.g. Typeriary Translate HUD) must NOT arm reset.
        draft.observe_mouse_click(target, &sources, now, true, false);
        assert!(!draft.blind_click_reset);
        draft.observe_mouse_click(target, &sources, now, false, false);

        // Clicking inside host process arms blind_click_reset on false -> true edge.
        draft.observe_mouse_click(target, &sources, now, true, true);
        assert!(draft.blind_click_reset);
        // Holding mouse down does not re-trigger.
        draft.observe_mouse_click(target, &sources, now, true, true);
        assert!(draft.blind_click_reset);

        // Next Rime commit clears stale blind buffer instead of gluing old text.
        draft.edit(
            hint(RimeOp::Commit, "新消息"),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now + Duration::from_millis(10),
            inspected,
            || None,
        );
        assert_eq!(draft.composer.draft_text(), Some("新消息"));
        assert!(!draft.blind_click_reset);

        // Paste in blind mode also respects blind_click_reset.
        draft.observe_mouse_click(target, &sources, now, false, false);
        draft.observe_mouse_click(target, &sources, now, true, true);
        assert!(draft.blind_click_reset);
        draft.edit(
            hint(RimeOp::Paste, ""),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now + Duration::from_millis(20),
            inspected,
            || Some("粘贴新文".into()),
        );
        assert_eq!(draft.composer.draft_text(), Some("粘贴新文"));
        assert!(!draft.blind_click_reset);
    }

    #[test]
    fn pair_event_inserts_text_inside_brackets_even_with_live_uia_snapshot() {
        let now = Instant::now();
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let deduper = Mutex::default();
        let mut draft = PipeDraft::default();
        let target = target();

        draft.edit(
            hint(RimeOp::Pair, "【】"),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now,
            inspected,
            || None,
        );
        assert_eq!(draft.composer.draft_text(), Some("【】"));
        assert_eq!(draft.composer.caret_from_end(), "】".len());

        // Host UIA reports the newly committed "【】" snapshot.
        let mut ctx = ContextSnapshot::restricted(target.window.0, target.window.1, Access::Normal);
        ctx.process_name = "notepad.exe".into();
        sources.publish_uia_scope(&ctx, Some((1, "【】")), Some(1), None, now);

        // Next commit must be inserted at caret (inside 【】), NOT tail-appended after 】.
        draft.edit(
            hint(RimeOp::Commit, "重要"),
            target,
            &sources,
            &deduper,
            Some(&bridge),
            now + Duration::from_millis(10),
            inspected,
            || None,
        );
        assert_eq!(draft.composer.draft_text(), Some("【重要】"));
        assert_eq!(draft.composer.caret_from_end(), "】".len());
    }

    #[test]
    fn composing_suppress_drives_uia_pause_gate_and_foreground_switch_clears_it() {
        let sources = RimeContextSources::default();
        let gate = sources.uia_pause_gate();
        let win_a = (10, 100);
        let win_b = (20, 200);
        let now = Instant::now();

        assert!(!gate.is_paused_for(win_a, now));
        sources.suppress_uia_edit(win_a, None);
        assert!(gate.is_paused_for(win_a, Instant::now()));
        assert!(!gate.is_paused_for(win_b, Instant::now()));

        // Ending composing releases the physical UIA pause immediately even during settle.
        sources.suppress_uia_edit(win_a, Some(Instant::now() + COMPOSING_UIA_SETTLE));
        assert!(!gate.is_paused_for(win_a, Instant::now()));

        // Switching foreground clears an active composing pause on the previous window.
        sources.suppress_uia_edit(win_a, None);
        assert!(gate.is_paused_for(win_a, Instant::now()));
        sources.observe_foreground(win_b, None, Instant::now());
        assert!(!gate.is_paused_for(win_a, Instant::now()));
    }

    #[test]
    fn fallback_selection_shows_read_only_selection_survives_polls_and_yields_to_uia_or_clear() {
        let now = Instant::now();
        let sources = RimeContextSources::default();
        let bridge = TestBridge::default();
        let mut draft = PipeDraft::default();
        let target = InputFocus {
            window: (77, 88),
            hwnd: None,
            control: None,
        };
        let dingtalk = || {
            Some(InspectedWindow {
                app: "dingtalk.exe".into(),
                title: "钉钉".into(),
                anchor: None,
            })
        };
        let anchor = AnchorRect {
            left: 320,
            top: 240,
            right: 520,
            bottom: 268,
        };

        // 1. Zero-UIA app (DingTalk): fallback selection triggers ReadOnlySelection at the selection rect.
        draft.set_fallback_selection(target, &sources, now, "你好钉钉".into(), anchor);
        draft.poll_translation(target, &sources, now, Some(&bridge), dingtalk);
        let payloads = bridge.payloads.lock().unwrap().clone();
        let anchors = bridge.anchors.lock().unwrap().clone();
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0].kind, TranslateScopeKind::ReadOnlySelection);
        assert_eq!(payloads[0].text, "你好钉钉");
        assert_eq!(payloads[0].full_text, None);
        assert_eq!(anchors[0], Some(anchor));

        // 2. Subsequent poll ticks keep the fallback selection alive without re-emitting or clearing.
        let clears_before = bridge.clears.load(Ordering::Relaxed);
        draft.poll_translation(
            target,
            &sources,
            now + Duration::from_millis(100),
            Some(&bridge),
            dingtalk,
        );
        assert_eq!(bridge.payloads.lock().unwrap().len(), 1);
        assert_eq!(bridge.clears.load(Ordering::Relaxed), clears_before);

        // 3. Clearing fallback (e.g. single click in host) immediately clears the ReadOnlySelection HUD.
        draft.clear_fallback_selection(Some(&bridge));
        assert!(draft.fallback_selection.is_none());
        assert_eq!(bridge.clears.load(Ordering::Relaxed), clears_before + 1);

        // 4. Native UIA selection supersedes any active fallback selection.
        let t2 = now + Duration::from_millis(200);
        draft.set_fallback_selection(target, &sources, t2, "回退选区".into(), anchor);
        draft.poll_translation(target, &sources, t2, Some(&bridge), dingtalk);
        let mut ctx = ContextSnapshot::restricted(target.window.0, target.window.1, Access::Normal);
        ctx.process_name = "chrome.exe".into();
        let t3 = t2 + Duration::from_millis(50);
        sources.publish_uia_scope(
            &ctx,
            None,
            Some(9),
            Some(FocusTextScope {
                editable: false,
                selection: Some("UIA选区".into()),
                current_line: None,
                multiline: false,
                anchor: Some([10, 20, 110, 40]),
            }),
            t3,
        );
        draft.poll_translation(target, &sources, t3, Some(&bridge), || {
            Some(InspectedWindow {
                app: "chrome.exe".into(),
                title: "Docs".into(),
                anchor: None,
            })
        });
        assert!(draft.fallback_selection.is_none());
        let last_payload = bridge.payloads.lock().unwrap().last().cloned().unwrap();
        let last_anchor = bridge.anchors.lock().unwrap().last().copied().unwrap();
        assert_eq!(last_payload.text, "UIA选区");
        assert_eq!(
            last_anchor,
            Some(AnchorRect {
                left: 10,
                top: 20,
                right: 110,
                bottom: 40,
            })
        );

        // 5. Privacy denial or switching windows clears fallback selection and hides the HUD.
        let t4 = t3 + Duration::from_millis(600);
        draft.set_fallback_selection(target, &sources, t4, "另一段文本".into(), anchor);
        draft.poll_translation(target, &sources, t4, Some(&bridge), dingtalk);
        let clears_before = bridge.clears.load(Ordering::Relaxed);
        let other = InputFocus {
            window: (99, 100),
            hwnd: None,
            control: None,
        };
        draft.poll_translation(other, &sources, t4 + Duration::from_millis(50), Some(&bridge), || {
            Some(InspectedWindow {
                app: "notepad.exe".into(),
                title: "Notes".into(),
                anchor: None,
            })
        });
        assert!(draft.fallback_selection.is_none());
        assert!(bridge.clears.load(Ordering::Relaxed) > clears_before);
    }
}
