use std::{
    cell::RefCell,
    mem::size_of,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use windows::{
    Win32::{
        Foundation::{
            ERROR_SUCCESS, GetLastError, GlobalFree, HANDLE, HGLOBAL, HINSTANCE, HWND, LPARAM,
            LRESULT, POINT, RECT, SetLastError, WPARAM,
        },
        Graphics::Gdi::*,
        System::{DataExchange::*, LibraryLoader::GetModuleHandleW, Memory::*, Ole::*},
        UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::{BOOL, PCWSTR, w},
};

use crate::{
    config::{GuiConfig, TranslateEnterMode, TranslateTarget},
    rime::{RecentRimeDeduper, RimeContext, effective_char, next_session_id},
    rime_pipe::{
        AnchorRect, Apartment, ForegroundInspector, RimeContextSources, RimeTranslateBridge,
        WindowKey, foreground_window, gui_thread_info,
    },
    store::NewCommit,
    translate::{
        StreamControl, StreamError, StreamResult, TranslationCache, provider_tag,
        resolve_target_language, translate_with_agent, translation_agent, warmup_translation_model,
    },
    unix_time_ms,
};

type ModeChange = Arc<dyn Fn(TranslateEnterMode) + Send + Sync>;
type PinChange = Arc<dyn Fn(Option<(i32, i32)>) + Send + Sync>;
const CARD_WIDTH: i32 = 340;
const INSET: i32 = 10;
const BODY_TOP: i32 = 33;
const BODY_BOTTOM: i32 = 35;
const BODY_FLAGS: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_WORDBREAK.0 | DT_EDITCONTROL.0);
const CLASS: PCWSTR = w!("TyperiaryTranslateBar");
const TICK: u32 = 50;

pub struct TranslateCoordinator {
    shared: Arc<Shared>,
    window: usize,
    hud: Option<JoinHandle<()>>,
    workers: Vec<JoinHandle<()>>,
}

struct Shared {
    config: Arc<Mutex<GuiConfig>>,
    commit_tx: Sender<NewCommit>,
    deduper: Arc<Mutex<RecentRimeDeduper>>,
    sources: RimeContextSources,
    state: Mutex<State>,
    wake: Condvar,
    actions: Sender<Action>,
    stopped: AtomicBool,
    injecting: AtomicBool,
    reset_composer: AtomicBool,
}

#[derive(Default)]
struct State {
    generation: u64,
    draft: Option<Draft>,
    temporary_position: Option<(i32, i32)>,
    active_request: Option<Arc<DraftRequest>>,
}

type DraftResult = std::result::Result<StreamResult, StreamError>;

struct DraftRequest {
    agent: ureq::Agent,
    finished: Sender<DraftResult>,
}

impl DraftRequest {
    fn new(config: &GuiConfig) -> (Arc<Self>, Receiver<DraftResult>) {
        let (finished, receive) = mpsc::channel();
        (
            Arc::new(Self {
                agent: translation_agent(config),
                finished,
            }),
            receive,
        )
    }
}

#[derive(Clone)]
struct Draft {
    generation: u64,
    session: u64,
    target: FocusTarget,
    context: RimeContext,
    original: String,
    settings: Settings,
    edited_at: Instant,
    status: Translation,
    pending_auto_send: Option<u64>,
    sending: Option<SendKind>,
    send_error: Option<String>,
    closed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Settings {
    language: TranslateTarget,
    provider: u64,
    debounce_ms: u64,
}

impl Settings {
    fn read(config: &GuiConfig) -> Self {
        Self {
            language: config.translate.target,
            provider: provider_tag(config),
            debounce_ms: config.translate.debounce_ms,
        }
    }
}

#[derive(Clone)]
enum Translation {
    Debouncing,
    Translating(String),
    Ready(String),
    Failed(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SendKind {
    Original,
    Translation,
    Automatic,
}

enum Action {
    Send(u64, SendKind),
    ModeChanged(TranslateEnterMode),
    PinChanged(Option<(i32, i32)>),
    Stop,
}

impl TranslateCoordinator {
    pub fn new(
        config: Arc<Mutex<GuiConfig>>,
        commit_tx: Sender<NewCommit>,
        deduper: Arc<Mutex<RecentRimeDeduper>>,
        sources: RimeContextSources,
        on_enter_mode_change: Option<ModeChange>,
        on_pin_change: Option<PinChange>,
    ) -> Result<Self> {
        let (actions, receive) = mpsc::channel();
        let shared = Arc::new(Shared {
            config,
            commit_tx,
            deduper,
            sources,
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
            actions,
            stopped: AtomicBool::new(false),
            injecting: AtomicBool::new(false),
            reset_composer: AtomicBool::new(false),
        });
        let mut coordinator = Self {
            shared,
            window: 0,
            hud: None,
            workers: Vec::new(),
        };
        let (ready, started) = mpsc::sync_channel(1);
        let shared = coordinator.shared.clone();
        coordinator.hud = Some(
            thread::Builder::new()
                .name("RIME translation bar".into())
                .spawn(move || hud_loop(shared, ready))?,
        );
        coordinator.window = started.recv().context("translation bar thread stopped")??;
        let shared = coordinator.shared.clone();
        let window = coordinator.window;
        coordinator.workers.push(
            thread::Builder::new()
                .name("RIME translation requests".into())
                .spawn(move || translation_loop(&shared))?,
        );
        let shared = coordinator.shared.clone();
        coordinator.workers.push(
            thread::Builder::new()
                .name("RIME translation actions".into())
                .spawn(move || {
                    action_loop(
                        &shared,
                        window,
                        receive,
                        on_enter_mode_change,
                        on_pin_change,
                    )
                })?,
        );
        let config = coordinator.shared.config.lock().unwrap();
        if config.translate.enabled {
            let warmup_config = config.clone();
            let _ = thread::Builder::new()
                .name("Translation warmup".into())
                .spawn(move || warmup_translation_model(&warmup_config));
        }
        drop(config);
        Ok(coordinator)
    }
}

impl Drop for TranslateCoordinator {
    fn drop(&mut self) {
        {
            let mut state = self.shared.state.lock().unwrap();
            self.shared.stopped.store(true, Ordering::Release);
            state.clear_draft();
            self.shared.wake.notify_all();
        }
        let _ = self.shared.actions.send(Action::Stop);
        // Keep the clipboard owner alive through any in-flight restoration.
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        if self.window != 0 {
            let _ =
                unsafe { PostMessageW(Some(hwnd(self.window)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        if let Some(thread) = self.hud.take() {
            let _ = thread.join();
        }
    }
}

impl State {
    fn cancel_request(&mut self) {
        if let Some(request) = self.active_request.take() {
            // A pending Winsock read may outlive shutdown. Release the coordinator
            // first so a socket error cannot race ahead of the cancellation.
            let _ = request.finished.send(Err(StreamError::Cancelled));
            request.agent.clone().shutdown();
        }
    }

    fn clear_draft(&mut self) {
        self.cancel_request();
        self.draft = None;
        self.temporary_position = None;
    }

    fn set_draft(
        &mut self,
        target: FocusTarget,
        context: RimeContext,
        original: &str,
        config: &GuiConfig,
    ) {
        self.cancel_request();
        self.generation += 1;
        let (session, closed) = match &self.draft {
            Some(previous)
                if previous.target.same_focus(target) && previous.context.same_scope(&context) =>
            {
                (previous.session, previous.closed)
            }
            _ => {
                self.temporary_position = None;
                (self.generation, false)
            }
        };
        self.draft = Some(Draft {
            session,
            generation: self.generation,
            target,
            context,
            original: original.to_owned(),
            settings: Settings::read(config),
            edited_at: Instant::now(),
            status: Translation::Debouncing,
            pending_auto_send: None,
            sending: None,
            send_error: None,
            closed,
        });
    }

    fn refresh(&mut self, config: &GuiConfig) {
        let Some(draft) = &mut self.draft else { return };
        if !config.translate.enabled {
            self.clear_draft();
            return;
        }
        if config.translate.pinned_position.is_some() {
            self.temporary_position = None;
        }
        // Once input has started, let the same generation finish its clipboard transaction.
        if draft.sending.is_some() {
            return;
        }
        let settings = Settings::read(config);
        let changed = (settings.language, settings.provider)
            != (draft.settings.language, draft.settings.provider);
        if changed {
            self.generation += 1;
            draft.generation = self.generation;
            draft.status = Translation::Debouncing;
            draft.pending_auto_send = None;
            draft.send_error = None;
        }
        draft.settings = settings;
        if config.translate.enter_mode != TranslateEnterMode::Translation {
            draft.pending_auto_send = None;
        }
        if changed {
            self.cancel_request();
        }
    }
}

impl Shared {
    fn clear(&self) {
        self.state.lock().unwrap().clear_draft();
        self.wake.notify_one();
    }

    fn queue_send(&self, draft: &mut Draft, kind: SendKind) {
        if draft.sending.is_some() {
            return;
        }
        if self
            .actions
            .send(Action::Send(draft.generation, kind))
            .is_ok()
        {
            draft.sending = Some(kind);
        }
        draft.pending_auto_send = None;
        draft.send_error = None;
    }

    fn alternate(&self, generation: u64, shown_mode: TranslateEnterMode) {
        let config = self.config.lock().unwrap();
        if config.translate.enter_mode != shown_mode {
            return;
        }
        let mut state = self.state.lock().unwrap();
        state.refresh(&config);
        let Some(draft) = state
            .draft
            .as_mut()
            .filter(|d| d.generation == generation && !d.closed)
        else {
            return;
        };
        match config.translate.enter_mode {
            TranslateEnterMode::Translation => self.queue_send(draft, SendKind::Original),
            TranslateEnterMode::Original if matches!(draft.status, Translation::Ready(_)) => {
                self.queue_send(draft, SendKind::Translation);
            }
            TranslateEnterMode::Original => {}
        }
    }

    fn toggle_mode(&self, generation: u64) {
        let mut config = self.config.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        state.refresh(&config);
        let Some(draft) = state
            .draft
            .as_mut()
            .filter(|d| d.generation == generation && !d.closed && d.sending.is_none())
        else {
            return;
        };
        config.translate.enter_mode = match config.translate.enter_mode {
            TranslateEnterMode::Original => TranslateEnterMode::Translation,
            TranslateEnterMode::Translation => TranslateEnterMode::Original,
        };
        draft.pending_auto_send = None;
        let _ = self
            .actions
            .send(Action::ModeChanged(config.translate.enter_mode));
    }

    fn toggle_pin(&self, generation: u64, position: (i32, i32)) {
        let mut config = self.config.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        if state
            .draft
            .as_ref()
            .is_some_and(|d| d.generation == generation && !d.closed)
        {
            state.temporary_position = None;
            let position = config
                .translate
                .pinned_position
                .is_none()
                .then_some(position);
            config.translate.pinned_position = position;
            let _ = self.actions.send(Action::PinChanged(position));
        }
    }

    fn finish_drag(&self, drag: Drag, position: (i32, i32)) {
        let mut config = self.config.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        if !state
            .draft
            .as_ref()
            .is_some_and(|d| d.session == drag.session && !d.closed && d.target.has_focus())
            || config.translate.pinned_position != drag.pinned_position
        {
            return;
        }
        if drag.pinned_position.is_some() {
            config.translate.pinned_position = Some(position);
            let _ = self.actions.send(Action::PinChanged(Some(position)));
        } else {
            state.temporary_position = Some(position);
        }
    }

    fn dismiss(&self, generation: u64) {
        let mut state = self.state.lock().unwrap();
        if let Some(draft) = state.draft.as_mut().filter(|d| d.generation == generation) {
            draft.closed = true;
            draft.pending_auto_send = None;
            if matches!(draft.status, Translation::Translating(_)) {
                draft.status = Translation::Debouncing;
            }
            state.temporary_position = None;
            state.cancel_request();
        }
    }
}

impl RimeTranslateBridge for TranslateCoordinator {
    fn is_injecting(&self) -> bool {
        self.shared.injecting.load(Ordering::Acquire)
    }

    fn take_draft_reset(&self) -> bool {
        self.shared.reset_composer.swap(false, Ordering::AcqRel)
    }

    fn on_clear(&self) {
        self.shared.clear();
    }

    fn on_draft_changed(
        &self,
        window: WindowKey,
        context: &RimeContext,
        draft: &str,
        anchor: Option<AnchorRect>,
    ) {
        let config = self.shared.config.lock().unwrap();
        let mut state = self.shared.state.lock().unwrap();
        if config.translate.enabled && draft.chars().any(effective_char) {
            state.set_draft(
                FocusTarget::capture(window, anchor),
                context.clone(),
                draft,
                &config,
            );
        } else {
            state.clear_draft();
        }
        self.shared.wake.notify_one();
    }

    fn should_intercept_enter(&self, window: WindowKey, draft: &str) -> bool {
        let config = self.shared.config.lock().unwrap();
        config.translate.enabled
            && config.translate.enter_mode == TranslateEnterMode::Translation
            && draft.chars().any(effective_char)
            && foreground_window() == window
    }

    fn request_send_translation(
        &self,
        window: WindowKey,
        context: RimeContext,
        original: String,
        anchor: Option<AnchorRect>,
    ) {
        let config = self.shared.config.lock().unwrap();
        let mut state = self.shared.state.lock().unwrap();
        if !config.translate.enabled
            || config.translate.enter_mode != TranslateEnterMode::Translation
        {
            return;
        }
        state.refresh(&config);
        if !state.draft.as_ref().is_some_and(|draft| {
            draft.target.window == window
                && draft.context.same_scope(&context)
                && draft.original == original
        }) {
            state.set_draft(
                FocusTarget::capture(window, anchor),
                context,
                &original,
                &config,
            );
        }
        let draft = state.draft.as_mut().unwrap();
        if draft.sending.is_some() || !draft.target.has_focus() {
            return;
        }
        draft.closed = false;
        draft.send_error = None;
        if matches!(draft.status, Translation::Ready(_)) {
            self.shared.queue_send(draft, SendKind::Automatic);
        } else {
            if matches!(draft.status, Translation::Failed(_)) {
                draft.edited_at = Instant::now();
                draft.status = Translation::Debouncing;
            }
            draft.pending_auto_send = Some(draft.generation);
            self.shared.wake.notify_one();
        }
    }
}

fn translation_loop(shared: &Arc<Shared>) {
    let mut cache = TranslationCache::default();
    loop {
        let config = shared.config.lock().unwrap();
        let mut state = shared.state.lock().unwrap();
        if shared.stopped.load(Ordering::Acquire) {
            return;
        }
        state.refresh(&config);
        let work = state
            .draft
            .as_mut()
            .filter(|draft| !draft.closed && matches!(draft.status, Translation::Debouncing));
        let Some(draft) = work else {
            drop(config);
            drop(shared.wake.wait(state).unwrap());
            continue;
        };
        let due = draft.edited_at + Duration::from_millis(draft.settings.debounce_ms);
        let wait = due.saturating_duration_since(Instant::now());
        if !wait.is_zero() {
            drop(config);
            drop(shared.wake.wait_timeout(state, wait).unwrap());
            continue;
        }
        if !draft.target.has_focus() {
            state.clear_draft();
            shared.reset_composer.store(true, Ordering::Release);
            continue;
        }
        draft.status = Translation::Translating(String::new());
        let generation = draft.generation;
        let original = draft.original.clone();
        let Settings {
            language, provider, ..
        } = draft.settings;
        let cached = cache.get(language, provider, &original).map(str::to_owned);
        let result = if let Some(translated) = cached {
            drop(state);
            drop(config);
            Ok(translated)
        } else {
            let request_config = config.clone();
            let (request, receive) = DraftRequest::new(&request_config);
            state.active_request = Some(Arc::clone(&request));
            drop(state);
            drop(config);
            let worker_shared = Arc::downgrade(shared);
            let source = original.clone();
            let worker = thread::Builder::new()
                .name("RIME translation stream".into())
                .spawn(move || {
                    let result =
                        translate_with_agent(&request.agent, &request_config, &source, |partial| {
                            let Some(shared) = worker_shared.upgrade() else {
                                return StreamControl::Cancel;
                            };
                            shared.show_partial(generation, &request, partial)
                        });
                    let _ = request.finished.send(result);
                });
            let result = match worker {
                Ok(_) => receive.recv().unwrap_or(Err(StreamError::Cancelled)),
                Err(error) => Err(StreamError::Failed(error.into())),
            };
            if shared.state.lock().unwrap().active_request.take().is_none() {
                continue;
            }
            match result {
                Ok(res) => {
                    cache.insert(language, provider, original, res.translated.clone());
                    Ok(res.translated)
                }
                Err(StreamError::Cancelled) => continue,
                Err(StreamError::Failed(error)) => Err(error),
            }
        };

        let config = shared.config.lock().unwrap();
        let mut state = shared.state.lock().unwrap();
        state.refresh(&config);
        let Some(draft) = state.draft.as_mut().filter(|d| {
            d.generation == generation
                && !d.closed
                && matches!(d.status, Translation::Translating(_))
        }) else {
            continue;
        };
        if shared.stopped.load(Ordering::Acquire) {
            return;
        }
        if !draft.target.has_focus() {
            state.clear_draft();
            shared.reset_composer.store(true, Ordering::Release);
            continue;
        }
        match result {
            Ok(translated) => {
                draft.status = Translation::Ready(translated);
                if draft.pending_auto_send == Some(generation)
                    && config.translate.enter_mode == TranslateEnterMode::Translation
                {
                    shared.queue_send(draft, SendKind::Automatic);
                }
            }
            Err(error) => {
                draft.pending_auto_send = None;
                draft.status = Translation::Failed(error.to_string());
            }
        }
    }
}

fn action_loop(
    shared: &Shared,
    owner: usize,
    actions: Receiver<Action>,
    notify: Option<ModeChange>,
    on_pin_change: Option<PinChange>,
) {
    let apartment = Apartment::enter().ok();
    let inspector = apartment
        .as_ref()
        .and_then(|_| ForegroundInspector::new().ok());
    while let Ok(action) = actions.recv() {
        match action {
            Action::ModeChanged(mode) => {
                if let Some(notify) = &notify {
                    notify(mode);
                }
            }
            Action::PinChanged(position) => {
                if let Some(notify) = &on_pin_change {
                    notify(position);
                }
            }
            Action::Send(generation, kind) if !shared.stopped.load(Ordering::Acquire) => {
                send_draft(shared, hwnd(owner), generation, kind, inspector.as_ref());
            }
            Action::Send(..) => {}
            Action::Stop => return,
        }
    }
}

fn send_draft(
    shared: &Shared,
    owner: HWND,
    generation: u64,
    kind: SendKind,
    inspector: Option<&ForegroundInspector>,
) {
    let config = shared.config.lock().unwrap();
    let mut state = shared.state.lock().unwrap();
    let Some(draft) = state
        .draft
        .as_mut()
        .filter(|d| d.generation == generation && d.sending == Some(kind))
    else {
        return;
    };
    let mode = config.translate.enter_mode;
    if !config.translate.enabled
        || draft.settings != Settings::read(&config)
        || (kind == SendKind::Translation) != (mode == TranslateEnterMode::Original)
        || !draft.target.has_focus()
    {
        draft.sending = None;
        shared.wake.notify_one();
        return;
    }
    if kind != SendKind::Original && !matches!(draft.status, Translation::Ready(_)) {
        draft.sending = None;
        return;
    }
    let draft = draft.clone();
    let translated = match (&draft.status, kind) {
        (Translation::Ready(text), SendKind::Translation | SendKind::Automatic) => {
            Some(text.as_str())
        }
        _ => None,
    };
    shared.injecting.store(true, Ordering::Release);
    drop(state);
    drop(config);

    let now = Instant::now();
    {
        let mut deduper = shared.deduper.lock().unwrap();
        deduper.record(&draft.context.app, &draft.original, now);
        if let Some(translated) = translated {
            deduper.record_clear(&draft.context.app, now);
            deduper.record(&draft.context.app, translated, now);
        }
    }
    let still_current = || {
        let config = shared.config.lock().unwrap();
        let state = shared.state.lock().unwrap();
        ensure!(
            !shared.stopped.load(Ordering::Acquire)
                && config.translate.enabled
                && config.translate.enter_mode == mode
                && state
                    .draft
                    .as_ref()
                    .is_some_and(|d| d.generation == generation)
                && draft.target.has_focus()
                && shared
                    .sources
                    .peer_name(draft.target.window, Instant::now())
                    .is_none_or(|peer| draft.context.peer_name.as_deref() == Some(peer.as_str())),
            "输入焦点已改变"
        );
        Ok(())
    };
    let mut pasted = false;
    let result = (|| {
        still_current()?;
        wait_for_keys()?;
        ensure!(
            inspector
                .and_then(|check| check.inspect(draft.target.window).ok().flatten())
                .is_some(),
            "无法确认当前输入框可发送"
        );
        if let Some(text) = translated {
            paste_and_enter(owner, text, &still_current, &mut pasted)
        } else {
            still_current()?;
            keystroke(VK_RETURN, false)
        }
    })();

    let mut state = shared.state.lock().unwrap();
    if result.is_ok() {
        let context = draft.context;
        let text = translated.map_or(draft.original.clone(), |text| {
            format!("{}\n[译文] {text}", draft.original)
        });
        let _ = shared.commit_tx.send(NewCommit {
            timestamp_ms: unix_time_ms(),
            app: context.app,
            window_title: context.window_title,
            peer_name: context.peer_name,
            session_id: next_session_id(),
            origin: "RimeIme".into(),
            reason: "EnterCommit".into(),
            text,
        });
    }
    if result.is_ok() || pasted {
        if state
            .draft
            .as_ref()
            .is_some_and(|d| d.generation == generation)
        {
            state.clear_draft();
        }
        shared.reset_composer.store(true, Ordering::Release);
    } else if let Err(error) = result
        && let Some(draft) = state.draft.as_mut().filter(|d| d.generation == generation)
    {
        draft.sending = None;
        draft.send_error = Some(error.to_string());
    }
    drop(state);
    shared.wake.notify_one();
    thread::sleep(Duration::from_millis(120));
    shared.injecting.store(false, Ordering::Release);
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FocusTarget {
    window: WindowKey,
    control: usize,
    anchor: Option<AnchorRect>,
}

impl FocusTarget {
    fn capture(window: WindowKey, anchor: Option<AnchorRect>) -> Self {
        let control = gui_thread_info(window).map_or(0, |info| info.hwndFocus.0 as usize);
        Self {
            window,
            control,
            anchor,
        }
    }

    fn same_focus(self, other: Self) -> bool {
        self.window == other.window && self.control == other.control
    }

    fn has_focus(self) -> bool {
        foreground_window() == self.window
            && (self.control == 0 || Self::capture(self.window, None).control == self.control)
    }
}

fn hwnd(raw: usize) -> HWND {
    HWND(raw as _)
}

fn wait_for_keys() -> Result<()> {
    let deadline = Instant::now() + Duration::from_millis(250);
    // Wait for the physical Enter used to trigger automatic sending as well.
    while [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN, VK_RETURN]
        .into_iter()
        .any(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0)
    {
        ensure!(Instant::now() < deadline, "请松开修饰键或回车后重试");
        thread::sleep(Duration::from_millis(8));
    }
    Ok(())
}

fn keystroke(key: VIRTUAL_KEY, ctrl: bool) -> Result<()> {
    fn input(key: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: key,
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        }
    }

    let batch = [
        input(VK_CONTROL, KEYBD_EVENT_FLAGS(0)),
        input(key, KEYBD_EVENT_FLAGS(0)),
        input(key, KEYEVENTF_KEYUP),
        input(VK_CONTROL, KEYEVENTF_KEYUP),
    ];
    let events = if ctrl { &batch[..] } else { &batch[1..3] };
    let sent = unsafe { SendInput(events, size_of::<INPUT>() as i32) } as usize;
    if sent != events.len() {
        // Release any key down delivered before a partial failure.
        if sent > 0 {
            let releases = if ctrl { &batch[2..] } else { &batch[2..3] };
            unsafe { SendInput(releases, size_of::<INPUT>() as i32) };
        }
        bail!("无法向当前输入框发送按键");
    }
    Ok(())
}

fn paste_and_enter(
    owner: HWND,
    text: &str,
    check_focus: &impl Fn() -> Result<()>,
    pasted: &mut bool,
) -> Result<()> {
    let mut clipboard = ClipboardSwap::new(owner);
    let result = (|| {
        clipboard.stage(text)?;
        check_focus()?;
        keystroke(VK_A, true)?;
        thread::sleep(Duration::from_millis(35));
        check_focus()?;
        ensure!(clipboard.owns(), "剪贴板已被其他应用更新");
        *pasted = true;
        keystroke(VK_V, true)?;
        thread::sleep(Duration::from_millis(90));
        check_focus()?;
        ensure!(clipboard.owns(), "剪贴板已被其他应用更新");
        keystroke(VK_RETURN, false)?;
        thread::sleep(Duration::from_millis(60));
        Ok(())
    })();
    // Once Enter was delivered the commit is valid even if a format needed a restore retry.
    if clipboard.restore().is_err() {
        eprintln!("RIME translation could not fully restore the clipboard");
    }
    result
}

struct ClipboardSwap {
    owner: HWND,
    saved: Vec<ClipboardData>,
    staged: bool,
    restore_started: bool,
}

impl ClipboardSwap {
    fn new(owner: HWND) -> Self {
        Self {
            owner,
            saved: Vec::new(),
            staged: false,
            restore_started: false,
        }
    }

    fn owns(&self) -> bool {
        self.staged && unsafe { GetClipboardOwner() }.ok() == Some(self.owner)
    }

    fn stage(&mut self, text: &str) -> Result<()> {
        let mut replacement = ClipboardData::unicode(text)?;
        let _open = OpenClipboardGuard::open(self.owner, Duration::from_millis(100))?;
        let mut format = 0;
        loop {
            unsafe { SetLastError(ERROR_SUCCESS) };
            format = unsafe { EnumClipboardFormats(format) };
            if format == 0 {
                ensure!(
                    unsafe { GetLastError() } == ERROR_SUCCESS,
                    "无法读取剪贴板格式"
                );
                break;
            }
            self.saved.push(ClipboardData::copy(format)?);
        }
        // Snapshot and replacement use the same clipboard lock.
        unsafe { EmptyClipboard() }.context("无法准备剪贴板")?;
        self.staged = true;
        replacement.transfer().context("无法写入剪贴板")
    }

    fn restore(&mut self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(1);
        while self.owns() {
            if self.restore_once().is_ok() {
                return Ok(());
            }
            ensure!(Instant::now() < deadline, "无法还原剪贴板");
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    fn restore_once(&mut self) -> Result<()> {
        let _open = OpenClipboardGuard::open(self.owner, Duration::from_millis(100))?;
        if !self.owns() {
            return Ok(());
        }
        if !self.restore_started {
            unsafe { EmptyClipboard()? };
            self.restore_started = true;
        }
        // Retry failed transfers without discarding formats already restored.
        let mut failed = false;
        self.saved.retain_mut(|item| {
            let keep = item.transfer().is_err();
            failed |= keep;
            keep
        });
        ensure!(!failed, "无法写回剪贴板格式");
        self.staged = false;
        Ok(())
    }
}

struct OpenClipboardGuard;

impl OpenClipboardGuard {
    fn open(owner: HWND, timeout: Duration) -> Result<Self> {
        let deadline = Instant::now() + timeout;
        loop {
            if unsafe { OpenClipboard(Some(owner)) }.is_ok() {
                return Ok(Self);
            }
            ensure!(Instant::now() < deadline, "剪贴板正忙，请重试");
            thread::sleep(Duration::from_millis(8));
        }
    }
}

impl Drop for OpenClipboardGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

#[derive(Clone, Copy)]
enum ClipboardHandle {
    Global,
    Gdi,
    EnhancedMetafile,
}

struct ClipboardData {
    format: u32,
    handle: HANDLE,
    kind: ClipboardHandle,
}

impl ClipboardData {
    fn copy(format: u32) -> Result<Self> {
        let id = u16::try_from(format)?;
        let unsupported = || anyhow!("剪贴板含有无法安全还原的格式");
        let (kind, duplicate_as) = match CLIPBOARD_FORMAT(id) {
            CF_BITMAP | CF_DSPBITMAP => (ClipboardHandle::Gdi, CF_BITMAP),
            CF_PALETTE => (ClipboardHandle::Gdi, CF_PALETTE),
            CF_ENHMETAFILE | CF_DSPENHMETAFILE => {
                (ClipboardHandle::EnhancedMetafile, CF_ENHMETAFILE)
            }
            CF_OWNERDISPLAY | CF_METAFILEPICT | CF_DSPMETAFILEPICT => return Err(unsupported()),
            _ if (CF_PRIVATEFIRST.0..=CF_GDIOBJLAST.0).contains(&id) => return Err(unsupported()),
            other => (ClipboardHandle::Global, other),
        };
        if id >= 0xc000 {
            let mut name = [0u16; 256];
            let len = unsafe { GetClipboardFormatNameW(format, &mut name) } as usize;
            let name = String::from_utf16_lossy(&name[..len]);
            // Provider-owned OLE formats may contain opaque references instead of replayable bytes.
            if name.is_empty()
                || ["DataObject", "Ole Private Data"]
                    .iter()
                    .any(|key| name.eq_ignore_ascii_case(key))
            {
                return Err(unsupported());
            }
        }
        let original = unsafe { GetClipboardData(format) }.context("无法快照剪贴板内容")?;
        if matches!(kind, ClipboardHandle::Global)
            && unsafe { GlobalSize(HGLOBAL(original.0)) } == 0
        {
            return Err(unsupported());
        }
        let handle = unsafe { OleDuplicateData(original, duplicate_as, GMEM_MOVEABLE) };
        if handle.is_invalid() || handle == original {
            return Err(unsupported());
        }
        Ok(Self {
            format,
            handle,
            kind,
        })
    }

    fn unicode(text: &str) -> Result<Self> {
        ensure!(!text.contains('\0'), "译文含有无效字符");
        let text: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, text.len() * size_of::<u16>()) }?;
        let data = Self {
            format: u32::from(CF_UNICODETEXT.0),
            handle: HANDLE(memory.0),
            kind: ClipboardHandle::Global,
        };
        let dest = unsafe { GlobalLock(memory) }.cast::<u16>();
        ensure!(!dest.is_null(), "无法分配剪贴板文本");
        unsafe { std::ptr::copy_nonoverlapping(text.as_ptr(), dest, text.len()) };
        let _ = unsafe { GlobalUnlock(memory) };
        Ok(data)
    }

    fn transfer(&mut self) -> Result<()> {
        unsafe { SetClipboardData(self.format, Some(self.handle))? };
        self.handle = HANDLE::default();
        Ok(())
    }
}

impl Drop for ClipboardData {
    fn drop(&mut self) {
        if self.handle.is_invalid() {
            return;
        }
        unsafe {
            match self.kind {
                ClipboardHandle::Global => {
                    let _ = GlobalFree(Some(HGLOBAL(self.handle.0)));
                }
                ClipboardHandle::Gdi => {
                    let _ = DeleteObject(HGDIOBJ(self.handle.0));
                }
                ClipboardHandle::EnhancedMetafile => {
                    let _ = DeleteEnhMetaFile(Some(HENHMETAFILE(self.handle.0)));
                }
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct View {
    generation: u64,
    session: u64,
    target: FocusTarget,
    title: String,
    body: String,
    failed: bool,
    mode: TranslateEnterMode,
    send_enabled: bool,
    pinned_position: Option<(i32, i32)>,
    temporary_position: Option<(i32, i32)>,
}

impl Shared {
    fn show_partial(
        &self,
        generation: u64,
        request: &Arc<DraftRequest>,
        partial: &str,
    ) -> StreamControl {
        let mut state = self.state.lock().unwrap();
        if self.stopped.load(Ordering::Acquire)
            || !state
                .active_request
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, request))
        {
            return StreamControl::Cancel;
        }
        let Some(draft) = state
            .draft
            .as_mut()
            .filter(|d| d.generation == generation && !d.closed)
        else {
            return StreamControl::Cancel;
        };
        if !draft.target.has_focus() {
            state.clear_draft();
            self.reset_composer.store(true, Ordering::Release);
            return StreamControl::Cancel;
        }
        draft.status = Translation::Translating(partial.to_owned());
        StreamControl::Continue
    }

    fn view(&self) -> Option<View> {
        let config = self.config.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        state.refresh(&config);
        let draft = state.draft.as_ref()?;
        if !draft.target.has_focus() {
            state.clear_draft();
            self.reset_composer.store(true, Ordering::Release);
            self.wake.notify_one();
            return None;
        }
        if draft.closed || self.stopped.load(Ordering::Acquire) {
            return None;
        }
        if matches!(draft.status, Translation::Debouncing) {
            self.wake.notify_one();
        }
        let (_, direction) = resolve_target_language(&draft.original, draft.settings.language);
        let mode = config.translate.enter_mode;
        let (title, body) = match &draft.status {
            Translation::Debouncing => ("翻译中…", ""),
            Translation::Translating(text) if text.is_empty() => ("翻译中…", ""),
            Translation::Translating(text) => ("实时翻译…", text.as_str()),
            Translation::Ready(text) => ("实时翻译", text.as_str()),
            Translation::Failed(error) => ("翻译失败", error.as_str()),
        };
        let title = if let Some(error) = &draft.send_error {
            error
        } else if draft.sending == Some(SendKind::Original) {
            "正在发送原文…"
        } else if draft.sending.is_some() || draft.pending_auto_send.is_some() {
            "正在发送译文…"
        } else {
            title
        };
        Some(View {
            session: draft.session,
            pinned_position: config.translate.pinned_position,
            temporary_position: state.temporary_position,
            generation: draft.generation,
            target: draft.target,
            title: format!("{title} · {direction}"),
            body: body.chars().take(4096).collect(),
            failed: draft.send_error.is_some() || matches!(draft.status, Translation::Failed(_)),
            mode,
            send_enabled: draft.sending.is_none()
                && (mode == TranslateEnterMode::Translation
                    || matches!(draft.status, Translation::Ready(_))),
        })
    }
}

#[derive(Clone, Copy)]
struct Drag {
    session: u64,
    pinned_position: Option<(i32, i32)>,
    cursor: POINT,
    origin: RECT,
}

#[derive(Default)]
struct Panel {
    drag: Option<Drag>,
    measured_height: i32,
    view: Option<View>,
    rect: Option<RECT>,
    dpi: u32,
    pressed: Option<(u64, Button, TranslateEnterMode)>,
}

struct Hud {
    shared: Arc<Shared>,
    panel: RefCell<Panel>,
}

fn hud_loop(shared: Arc<Shared>, ready: SyncSender<Result<usize>>) {
    let _ = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let hud = Hud {
        shared,
        panel: RefCell::new(Panel::default()),
    };
    let owner = create_window(&hud);
    let Ok((window, instance)) = owner else {
        let _ = ready.send(owner.map(|_| 0));
        return;
    };
    if ready.send(Ok(window.0 as usize)).is_ok() {
        let mut message = MSG::default();
        unsafe {
            while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
    unsafe {
        if IsWindow(Some(window)).as_bool() {
            let _ = DestroyWindow(window);
        }
        let _ = UnregisterClassW(CLASS, Some(instance));
    }
}

fn create_window(hud: &Hud) -> Result<(HWND, HINSTANCE)> {
    unsafe {
        let instance = HINSTANCE(GetModuleHandleW(PCWSTR::null())?.0);
        ensure!(
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: CLASS,
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                ..Default::default()
            }) != 0,
            "无法注册实时翻译窗口"
        );
        let window = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            CLASS,
            w!("实时翻译"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(instance),
            Some((hud as *const Hud).cast()),
        );
        let result = window.and_then(|window| {
            if SetTimer(Some(window), 1, TICK, None) == 0 {
                let _ = DestroyWindow(window);
                Err(windows::core::Error::from_win32())
            } else {
                Ok((window, instance))
            }
        });
        if result.is_err() {
            let _ = UnregisterClassW(CLASS, Some(instance));
        }
        result.context("无法创建实时翻译窗口")
    }
}

unsafe extern "system" fn window_proc(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let create = unsafe { &*(lp.0 as *const CREATESTRUCTW) };
        unsafe { SetWindowLongPtrW(window, GWLP_USERDATA, create.lpCreateParams as isize) };
    }
    let hud = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) as *const Hud };
    let Some(hud) = (unsafe { hud.as_ref() }) else {
        return unsafe { DefWindowProcW(window, msg, wp, lp) };
    };
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => LRESULT(HTCLIENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_TIMER => {
            hud.update(window);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = unsafe { BeginPaint(window, &mut ps) };
            hud.panel.borrow().paint(dc);
            let _ = unsafe { EndPaint(window, &ps) };
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let point = message_point(lp);
            let mut panel = hud.panel.borrow_mut();
            panel.pressed = panel.press_at(point);
            if panel.button_at(point).is_none()
                && let (Some(view), Some(origin)) = (&panel.view, panel.rect)
            {
                let mut cursor = point;
                if unsafe { ClientToScreen(window, &mut cursor) }.as_bool() {
                    panel.drag = Some(Drag {
                        session: view.session,
                        pinned_position: view.pinned_position,
                        cursor,
                        origin,
                    });
                }
            }
            let capture = panel.drag.is_some() || panel.pressed.is_some();
            drop(panel);
            if capture {
                unsafe { SetCapture(window) };
            }
            let _ = unsafe { InvalidateRect(Some(window), None, false) };
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            hud.drag_to(window, message_point(lp));
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            hud.end_drag();
            hud.panel.borrow_mut().pressed = None;
            let _ = unsafe { InvalidateRect(Some(window), None, false) };
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            hud.drag_to(window, message_point(lp));
            hud.end_drag();
            let mut panel = hud.panel.borrow_mut();
            let pressed = panel.pressed.take();
            let current = panel.press_at(message_point(lp));
            let position = panel.rect.map(|r| (r.left, r.top));
            drop(panel);
            if unsafe { GetCapture() } == window {
                let _ = unsafe { ReleaseCapture() };
            }
            if let Some((generation, button, mode)) =
                pressed.filter(|pressed| Some(*pressed) == current)
            {
                match button {
                    Button::Mode => hud.shared.toggle_mode(generation),
                    Button::Pin => {
                        if let Some(position) = position {
                            hud.shared.toggle_pin(generation, position);
                        }
                    }
                    Button::Close => hud.shared.dismiss(generation),
                    Button::Send => hud.shared.alternate(generation, mode),
                }
            }
            hud.update(window);
            let _ = unsafe { InvalidateRect(Some(window), None, false) };
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = unsafe { DestroyWindow(window) };
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = unsafe { KillTimer(Some(window), 1) };
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, msg, wp, lp) },
    }
}

fn message_point(lp: LPARAM) -> POINT {
    POINT {
        x: i32::from(lp.0 as i16),
        y: i32::from((lp.0 >> 16) as i16),
    }
}

impl Hud {
    fn drag_to(&self, window: HWND, mut cursor: POINT) {
        let Some(drag) = self.panel.borrow().drag else {
            return;
        };
        if !unsafe { ClientToScreen(window, &mut cursor) }.as_bool() {
            return;
        }
        let monitor = unsafe { MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST) };
        let Some(work) = work_area(monitor) else {
            return;
        };
        let origin = drag.origin;
        let moved = clamp_position(
            (
                origin.left + (cursor.x - drag.cursor.x),
                origin.top + (cursor.y - drag.cursor.y),
            ),
            (origin.right - origin.left, origin.bottom - origin.top),
            work,
        );
        if self.panel.borrow().rect == Some(moved) {
            return;
        }
        if unsafe {
            SetWindowPos(
                window,
                Some(HWND_TOPMOST),
                moved.left,
                moved.top,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOOWNERZORDER,
            )
        }
        .is_ok()
        {
            self.panel.borrow_mut().rect = Some(moved);
        }
    }

    fn end_drag(&self) {
        let mut panel = self.panel.borrow_mut();
        if let (Some(drag), Some(rect)) = (panel.drag.take(), panel.rect)
            && (rect.left, rect.top) != (drag.origin.left, drag.origin.top)
        {
            self.shared.finish_drag(drag, (rect.left, rect.top));
        }
    }

    fn update(&self, window: HWND) {
        let view = self.shared.view();
        let mut panel = self.panel.borrow_mut();
        if let Some(drag) = panel.drag
            && !view.as_ref().is_some_and(|v| {
                v.session == drag.session && v.pinned_position == drag.pinned_position
            })
        {
            panel.drag = None;
            drop(panel);
            if unsafe { GetCapture() } == window {
                let _ = unsafe { ReleaseCapture() };
            }
            panel = self.panel.borrow_mut();
        }
        let placement = if panel.drag.is_some() {
            panel.measured_height = 0;
            panel.rect.map(|r| (r, panel.dpi))
        } else {
            view.as_ref()
                .and_then(|view| place_window(window, view, &mut panel))
        };
        let Some((rect, dpi)) = placement else {
            let was_visible = panel.rect.take().is_some();
            panel.view = None;
            panel.pressed = None;
            drop(panel);
            if was_visible {
                if unsafe { GetCapture() } == window {
                    let _ = unsafe { ReleaseCapture() };
                }
                let _ = unsafe { ShowWindow(window, SW_HIDE) };
            }
            return;
        };
        let move_window = panel.rect != Some(rect);
        let show = panel.rect.is_none();
        let repaint = panel.view != view || move_window || panel.dpi != dpi;
        panel.rect = Some(rect);
        panel.view = view;
        panel.dpi = dpi;
        drop(panel);
        unsafe {
            if move_window {
                let _ = SetWindowPos(
                    window,
                    Some(HWND_TOPMOST),
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
            }
            if show {
                let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
            }
            if repaint {
                let _ = InvalidateRect(Some(window), None, false);
            }
        }
    }
}

fn work_area(monitor: HMONITOR) -> Option<RECT> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .as_bool()
        .then_some(info.rcWork)
}

fn clamp_position((x, y): (i32, i32), (width, height): (i32, i32), work: RECT) -> RECT {
    let width = width.min(work.right - work.left);
    let height = height.min(work.bottom - work.top);
    let x = x.clamp(work.left, work.right - width);
    let y = y.clamp(work.top, work.bottom - height);
    rect(x, y, x + width, y + height)
}

fn default_placement(
    target: RECT,
    anchor: Option<RECT>,
    caret: Option<RECT>,
    work: RECT,
    size: (i32, i32),
    gap: i32,
    bottom_inset: i32,
) -> RECT {
    let (width, height) = size;
    let position = if let Some(input) = anchor.or(caret) {
        let above = input.top.saturating_sub(height).saturating_sub(gap);
        (
            input.left,
            if above >= work.top {
                above
            } else {
                input.bottom.saturating_add(gap)
            },
        )
    } else {
        (
            target.left + (target.right - target.left - width) / 2,
            target.bottom - height - bottom_inset,
        )
    };
    clamp_position(position, size, work)
}

fn overlap_area(a: RECT, b: RECT) -> i64 {
    let width = i64::from(a.right.min(b.right)) - i64::from(a.left.max(b.left));
    let height = i64::from(a.bottom.min(b.bottom)) - i64::from(a.top.max(b.top));
    width.max(0) * height.max(0)
}

fn avoid_rect(bar: RECT, obstacle: RECT, work: RECT, gap: i32) -> RECT {
    let size = (bar.right - bar.left, bar.bottom - bar.top);
    let bar = clamp_position((bar.left, bar.top), size, work);
    if overlap_area(bar, obstacle) == 0 {
        return bar;
    }
    let choices = [
        (
            bar.left,
            obstacle.top.saturating_sub(size.1).saturating_sub(gap),
        ),
        (bar.left, obstacle.bottom.saturating_add(gap)),
        (
            obstacle.left.saturating_sub(size.0).saturating_sub(gap),
            bar.top,
        ),
        (obstacle.right.saturating_add(gap), bar.top),
    ];
    let mut best = bar;
    for position in choices {
        let candidate = clamp_position(position, size, work);
        if (candidate.left, candidate.top) == position {
            return candidate;
        }
        if overlap_area(candidate, obstacle) < overlap_area(best, obstacle) {
            best = candidate;
        }
    }
    best
}

fn weasel_candidate_rect() -> Option<RECT> {
    unsafe extern "system" fn visit(window: HWND, param: LPARAM) -> BOOL {
        let mut name = [0; 32];
        let mut bounds = RECT::default();
        unsafe {
            if !IsWindowVisible(window).as_bool() {
                return BOOL(1);
            }
            let length = GetClassNameW(window, &mut name);
            if &name[..length as usize] == w!("Weasel").as_wide()
                && GetWindowRect(window, &mut bounds).is_ok()
                && bounds.right - bounds.left >= 20
                && bounds.bottom - bounds.top >= 16
            {
                *(param.0 as *mut Option<RECT>) = Some(bounds);
                return BOOL(0);
            }
        }
        BOOL(1)
    }
    let mut found = None;
    let _ = unsafe { EnumWindows(Some(visit), LPARAM((&raw mut found) as isize)) };
    found
}

fn place_window(bar: HWND, view: &View, panel: &mut Panel) -> Option<(RECT, u32)> {
    let window = hwnd(view.target.window.0 as usize);
    let mut target = RECT::default();
    unsafe { GetWindowRect(window, &mut target) }.ok()?;
    let fixed = view.pinned_position.or(view.temporary_position);
    let anchor = view
        .target
        .anchor
        .map(RECT::from)
        .filter(|r| overlap_area(*r, target) > 0);
    let caret = if fixed.is_none() && anchor.is_none() {
        gui_thread_info(view.target.window).and_then(|info| caret_rect(info, target, window))
    } else {
        None
    };
    let point = fixed.or_else(|| anchor.or(caret).map(|r| (r.left, r.top)));
    let monitor = unsafe {
        match point {
            Some((x, y)) => MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST),
            None => MonitorFromRect(&target, MONITOR_DEFAULTTONEAREST),
        }
    };
    let work = work_area(monitor)?;
    let (mut dpi, mut dpi_y) = (96, 96);
    unsafe {
        if MonitorFromWindow(bar, MONITOR_DEFAULTTONEAREST) == monitor {
            dpi = GetDpiForWindow(bar).max(96);
        } else {
            let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
        }
    }
    let width = scaled(CARD_WIDTH, dpi).min(work.right - work.left);
    if panel.measured_height == 0
        || panel.dpi != dpi
        || panel.rect.is_none_or(|r| r.right - r.left != width)
        || panel.view.as_ref().is_none_or(|old| old.body != view.body)
    {
        let dc = unsafe { GetDC(Some(bar)) };
        if dc.is_invalid() {
            return None;
        }
        panel.measured_height = card_height(dc, &view.body, width, dpi);
        unsafe { ReleaseDC(Some(bar), dc) };
    }
    let size = (width, panel.measured_height.min(work.bottom - work.top));
    let gap = scaled(8, dpi);
    let bounds = if let Some(position) = fixed {
        clamp_position(position, size, work)
    } else {
        let bar = default_placement(target, anchor, caret, work, size, gap, scaled(110, dpi));
        weasel_candidate_rect().map_or(bar, |obstacle| avoid_rect(bar, obstacle, work, gap))
    };
    Some((bounds, dpi))
}

fn caret_rect(info: GUITHREADINFO, bounds: RECT, window: HWND) -> Option<RECT> {
    let caret = info.hwndCaret;
    if caret.is_invalid()
        || unsafe { GetAncestor(caret, GA_ROOT) } != window
        || info.rcCaret.bottom <= info.rcCaret.top
    {
        return None;
    }
    let mut start = POINT {
        x: info.rcCaret.left,
        y: info.rcCaret.top,
    };
    let mut end = POINT {
        x: info.rcCaret.right,
        y: info.rcCaret.bottom,
    };
    unsafe {
        let prior = SetThreadDpiAwarenessContext(GetWindowDpiAwarenessContext(caret));
        if prior.0.is_null() {
            return None;
        }
        let mapped = ClientToScreen(caret, &mut start).as_bool()
            && ClientToScreen(caret, &mut end).as_bool();
        SetThreadDpiAwarenessContext(prior);
        if !mapped
            || !LogicalToPhysicalPointForPerMonitorDPI(Some(caret), &mut start).as_bool()
            || !LogicalToPhysicalPointForPerMonitorDPI(Some(caret), &mut end).as_bool()
            || !PtInRect(&bounds, start).as_bool()
            || !PtInRect(
                &bounds,
                POINT {
                    x: end.x.max(start.x),
                    y: end.y - 1,
                },
            )
            .as_bool()
        {
            return None;
        }
    }
    Some(rect(start.x, start.y, end.x, end.y))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Button {
    Mode,
    Pin,
    Close,
    Send,
}

struct Layout {
    bounds: RECT,
    title: RECT,
    mode: RECT,
    pin: RECT,
    close: RECT,
    body: RECT,
    hint: RECT,
    send: RECT,
}

fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

fn scaled(value: i32, dpi: u32) -> i32 {
    (value * dpi as i32 + 48) / 96
}

impl Panel {
    fn press_at(&self, point: POINT) -> Option<(u64, Button, TranslateEnterMode)> {
        let view = self.view.as_ref()?;
        let button = self.button_at(point)?;
        (button != Button::Send || view.send_enabled).then_some((
            view.generation,
            button,
            view.mode,
        ))
    }

    fn layout(&self) -> Option<Layout> {
        let bounds = self.rect?;
        let width = bounds.right - bounds.left;
        let height = bounds.bottom - bounds.top;
        let px = |x| scaled(x, self.dpi);
        let inset = px(INSET);
        let right = width - inset;
        let close = rect(right - px(24), px(3), right, px(29));
        let pin = rect(
            close.left - px(56),
            close.top,
            close.left - px(4),
            close.bottom,
        );
        let mode = rect(pin.left - px(78), close.top, pin.left - px(4), close.bottom);
        let send = rect(right - px(80), height - px(31), right, height - px(3));
        Some(Layout {
            bounds: rect(0, 0, width, height),
            title: rect(inset, close.top, mode.left - px(4), close.bottom),
            mode,
            pin,
            close,
            body: rect(inset, px(BODY_TOP), right, height - px(BODY_BOTTOM)),
            hint: rect(inset, send.top, send.left - px(8), send.bottom),
            send,
        })
    }

    fn button_at(&self, point: POINT) -> Option<Button> {
        self.view.as_ref()?;
        let layout = self.layout()?;
        [
            (layout.mode, Button::Mode),
            (layout.pin, Button::Pin),
            (layout.close, Button::Close),
            (layout.send, Button::Send),
        ]
        .into_iter()
        .find(|(area, _)| unsafe { PtInRect(area, point) }.as_bool())
        .map(|(_, button)| button)
    }

    fn paint(&self, dc: HDC) {
        let (Some(view), Some(layout)) = (&self.view, self.layout()) else {
            return;
        };
        let text = rgb(241, 238, 233);
        let muted = rgb(182, 177, 171);
        let accent = rgb(239, 179, 138);
        fill(dc, layout.bounds, rgb(27, 28, 31), false);
        fill(dc, layout.bounds, rgb(71, 69, 68), true);
        unsafe { SetBkMode(dc, TRANSPARENT) };
        let original_mode = view.mode == TranslateEnterMode::Original;
        let (mode, shortcut, send) = if original_mode {
            ("回车: 原文", "Enter 发送原文", "发送译文")
        } else {
            ("回车: 译文", "Enter 发送译文", "发送原文")
        };
        let single = DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS;
        let small = Font::select(dc, scaled(12, self.dpi));
        draw(
            dc,
            &view.title,
            layout.title,
            if view.failed { accent } else { text },
            single,
        );
        draw(dc, shortcut, layout.hint, muted, single);

        for (button, area, label, foreground, background) in [
            (Button::Mode, layout.mode, mode, text, Some(rgb(55, 53, 52))),
            (
                Button::Pin,
                layout.pin,
                if view.pinned_position.is_some() {
                    "已钉住"
                } else {
                    "钉住"
                },
                if view.pinned_position.is_some() {
                    accent
                } else {
                    text
                },
                Some(rgb(55, 53, 52)),
            ),
            (Button::Close, layout.close, "×", muted, None),
            (
                Button::Send,
                layout.send,
                send,
                if view.send_enabled {
                    rgb(35, 20, 8)
                } else {
                    muted
                },
                Some(if view.send_enabled {
                    accent
                } else {
                    rgb(55, 53, 52)
                }),
            ),
        ] {
            if self.pressed == Some((view.generation, button, view.mode)) {
                fill(dc, area, rgb(172, 131, 107), false);
            } else if let Some(background) = background {
                fill(dc, area, background, false);
            }
            draw(dc, label, area, foreground, single | DT_CENTER);
        }
        drop(small);

        let _body = Font::select(dc, scaled(14, self.dpi));
        let flags = BODY_FLAGS;
        let display = fit_body(dc, &view.body, layout.body, flags);
        draw(
            dc,
            &display,
            layout.body,
            if view.failed { accent } else { text },
            flags,
        );
    }
}

struct Font {
    dc: HDC,
    previous: HGDIOBJ,
    font: HFONT,
}

impl Font {
    fn select(dc: HDC, height: i32) -> Self {
        unsafe {
            let font = CreateFontW(
                -height,
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                DEFAULT_PITCH.0.into(),
                w!("Microsoft YaHei UI"),
            );
            let previous = SelectObject(dc, HGDIOBJ(font.0));
            Self { dc, previous, font }
        }
    }
}

impl Drop for Font {
    fn drop(&mut self) {
        unsafe {
            if !self.previous.is_invalid() {
                SelectObject(self.dc, self.previous);
            }
            let _ = DeleteObject(HGDIOBJ(self.font.0));
        }
    }
}

fn rgb(r: u32, g: u32, b: u32) -> windows::Win32::Foundation::COLORREF {
    windows::Win32::Foundation::COLORREF(r | (g << 8) | (b << 16))
}

fn fill(dc: HDC, rect: RECT, color: windows::Win32::Foundation::COLORREF, frame: bool) {
    unsafe {
        let brush = CreateSolidBrush(color);
        if frame {
            FrameRect(dc, &rect, brush);
        } else {
            FillRect(dc, &rect, brush);
        }
        let _ = DeleteObject(HGDIOBJ(brush.0));
    }
}

fn draw(
    dc: HDC,
    text: &str,
    mut area: RECT,
    color: windows::Win32::Foundation::COLORREF,
    flags: DRAW_TEXT_FORMAT,
) {
    let mut wide: Vec<_> = text.encode_utf16().collect();
    if wide.is_empty() {
        return;
    }
    unsafe {
        SetTextColor(dc, color);
        DrawTextW(dc, &mut wide, &mut area, flags | DT_NOPREFIX);
    }
}

fn card_height(dc: HDC, text: &str, width: i32, dpi: u32) -> i32 {
    let _font = Font::select(dc, scaled(14, dpi));
    let mut metrics = TEXTMETRICW::default();
    let _ = unsafe { GetTextMetricsW(dc, &mut metrics) };
    let mut area = rect(0, 0, (width - 2 * scaled(INSET, dpi)).max(1), 0);
    let mut wide: Vec<_> = text.encode_utf16().collect();
    let height = if wide.is_empty() {
        metrics.tmHeight
    } else {
        unsafe {
            DrawTextW(
                dc,
                &mut wide,
                &mut area,
                BODY_FLAGS | DT_CALCRECT | DT_NOPREFIX,
            )
        }
    };
    let chrome = scaled(BODY_TOP, dpi) + scaled(BODY_BOTTOM, dpi);
    (chrome + height.min(metrics.tmHeight * 3)).clamp(scaled(86, dpi), scaled(132, dpi))
}

fn fit_body(dc: HDC, text: &str, area: RECT, flags: DRAW_TEXT_FORMAT) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut metrics = TEXTMETRICW::default();
    let _ = unsafe { GetTextMetricsW(dc, &mut metrics) };
    let max_height = (metrics.tmHeight * 3).min(area.bottom - area.top);
    let fits = |candidate: &str| {
        let mut rect = area;
        let mut wide: Vec<_> = candidate.encode_utf16().collect();
        if wide.is_empty() {
            return true;
        }
        let height =
            unsafe { DrawTextW(dc, &mut wide, &mut rect, flags | DT_CALCRECT | DT_NOPREFIX) };
        height <= max_height && rect.right <= area.right
    };
    if fits(text) {
        return text.to_owned();
    }
    let ends: Vec<_> = text.char_indices().map(|(offset, _)| offset).collect();
    let cutoff = ends.partition_point(|end| fits(&format!("{}…", text[..*end].trim_end())));
    format!("{}…", text[..ends[cutoff.saturating_sub(1)]].trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TranslateProviderMode;

    #[derive(Default)]
    struct MemoryDc {
        dc: HDC,
        bitmap: HBITMAP,
        previous: HGDIOBJ,
    }

    impl MemoryDc {
        fn new(width: i32, height: i32) -> Self {
            let mut surface = Self {
                dc: unsafe { CreateCompatibleDC(None) },
                ..Self::default()
            };
            assert!(!surface.dc.is_invalid(), "CreateCompatibleDC failed");
            surface.bitmap = unsafe { CreateCompatibleBitmap(surface.dc, width, height) };
            assert!(
                !surface.bitmap.is_invalid(),
                "CreateCompatibleBitmap failed"
            );
            surface.previous = unsafe { SelectObject(surface.dc, surface.bitmap.into()) };
            assert!(!surface.previous.is_invalid(), "SelectObject failed");
            surface
        }
    }

    impl Drop for MemoryDc {
        fn drop(&mut self) {
            unsafe {
                if !self.previous.is_invalid() {
                    SelectObject(self.dc, self.previous);
                }
                if !self.bitmap.is_invalid() {
                    let _ = DeleteObject(self.bitmap.into());
                }
                if !self.dc.is_invalid() {
                    let _ = DeleteDC(self.dc);
                }
            }
        }
    }

    #[test]
    fn placement_prefers_anchor_then_caret_then_target_input_area() {
        let work = rect(0, 20, 1000, 820);
        let target = rect(100, 60, 900, 700);
        let anchor = rect(190, 200, 710, 235);
        let caret = rect(450, 380, 451, 397);
        let top = rect(970, 65, 985, 85);
        let place = |a, c| default_placement(target, a, c, work, (340, 90), 8, 110);
        assert_eq!(place(Some(anchor), Some(caret)), rect(190, 102, 530, 192));
        assert_eq!(place(Some(top), Some(caret)), rect(660, 93, 1000, 183));
        assert_eq!(place(None, Some(caret)), rect(450, 282, 790, 372));
        assert_eq!(place(None, Some(top)), rect(660, 93, 1000, 183));
        assert_eq!(place(None, None), rect(330, 500, 670, 590));
    }

    #[test]
    fn candidate_avoidance_tries_above_below_and_both_sides() {
        let work = rect(0, 0, 800, 400);
        let bar = rect(300, 100, 500, 180);
        let avoid = |obstacle| avoid_rect(bar, obstacle, work, 8);
        assert_eq!(avoid(rect(500, 100, 600, 180)), bar);
        assert_eq!(avoid(rect(380, 160, 470, 200)), rect(300, 72, 500, 152));
        assert_eq!(avoid(rect(380, 40, 470, 140)), rect(300, 148, 500, 228));
        assert_eq!(avoid(rect(380, 0, 470, 390)), rect(172, 100, 372, 180));
        assert_eq!(avoid(rect(0, 0, 470, 390)), rect(478, 100, 678, 180));
        assert_eq!(
            avoid_rect(rect(-10, -10, 190, 70), work, work, 8),
            rect(0, 0, 200, 80)
        );
    }

    #[test]
    fn pinned_position_clamps_on_negative_coordinates_and_after_monitor_removal() {
        let secondary = rect(-1920, -300, 0, 740);
        let size = (340, 92);
        assert_eq!(
            clamp_position((-1800, -200), size, secondary),
            rect(-1800, -200, -1460, -108)
        );
        assert_eq!(
            clamp_position((i32::MAX, i32::MIN), size, secondary),
            rect(-340, -300, 0, -208)
        );
        let remaining = rect(0, 0, 1920, 1040);
        assert_eq!(
            clamp_position((-1800, -200), size, remaining),
            rect(0, 0, 340, 92)
        );
        let tiny = rect(10, 20, 170, 70);
        assert_eq!(clamp_position((400, 500), size, tiny), tiny);
    }

    #[test]
    fn temporary_position_belongs_to_the_input_session() {
        let config = GuiConfig::default();
        let mut target = FocusTarget {
            window: (1, 2),
            control: 3,
            anchor: None,
        };
        let mut context = RimeContext {
            window_id: 1,
            process_id: 2,
            app: "editor.exe".into(),
            window_title: "Editor".into(),
            peer_name: None,
        };
        let mut state = State::default();
        state.set_draft(target, context.clone(), "你", &config);
        let first = state.generation;
        let position = Some((-100, 50));
        state.temporary_position = position;
        target.anchor = Some(AnchorRect {
            left: 100,
            top: 200,
            right: 101,
            bottom: 220,
        });
        state.set_draft(target, context.clone(), "你好", &config);
        assert_ne!(state.generation, first);
        assert_eq!(state.draft.as_ref().unwrap().session, first);
        assert_eq!(state.temporary_position, position);

        target.control += 1;
        state.set_draft(target, context.clone(), "新输入框", &config);
        assert_eq!(state.temporary_position, None);
        state.temporary_position = position;
        context.peer_name = Some("新会话".into());
        state.set_draft(target, context.clone(), "新会话", &config);
        assert_eq!(state.temporary_position, None);
        state.temporary_position = position;
        state.clear_draft();
        state.set_draft(target, context, "重新输入", &config);
        assert_eq!(state.temporary_position, None);
    }

    #[test]
    fn gdi_measures_up_to_three_lines_at_the_monitor_dpi() {
        let surface = MemoryDc::new(680, 264);
        for dpi in [96, 144, 192] {
            let width = scaled(CARD_WIDTH, dpi);
            let measure = |text: &str| card_height(surface.dc, text, width, dpi);
            let empty = measure("");
            let short = measure("你好");
            let three = measure("第一行\n第二行\n第三行");
            let long = measure(&"这是一段会换行的长译文。".repeat(200));
            assert!((scaled(86, dpi)..=scaled(92, dpi)).contains(&empty));
            assert_eq!(short, empty);
            assert!(short < three && three <= scaled(132, dpi));
            assert_eq!(long, three);
        }
    }

    #[test]
    fn panel_paints_empty_short_and_overflowing_bodies() {
        let surface = MemoryDc::new(CARD_WIDTH, 132);
        let dc = surface.dc;
        let mut panel = Panel {
            rect: Some(rect(0, 0, CARD_WIDTH, 132)),
            dpi: 96,
            view: Some(View {
                generation: 1,
                session: 1,
                pinned_position: None,
                temporary_position: None,
                target: FocusTarget {
                    window: (0, 0),
                    control: 0,
                    anchor: None,
                },
                title: "翻译中…".into(),
                body: String::new(),
                failed: false,
                mode: TranslateEnterMode::Original,
                send_enabled: false,
            }),
            ..Panel::default()
        };
        let area = panel.layout().unwrap().body;
        let flags = BODY_FLAGS;

        panel.paint(dc);
        assert!(fit_body(dc, "", area, flags).is_empty());

        panel.view.as_mut().unwrap().pinned_position = Some((0, 0));
        let pin = panel.layout().unwrap().pin;
        let pressed = panel.press_at(POINT {
            x: pin.left + 1,
            y: pin.top + 1,
        });
        assert!(matches!(pressed, Some((1, Button::Pin, _))));
        panel.pressed = pressed;
        let short = "你好！";
        panel.view.as_mut().unwrap().body = short.into();
        panel.paint(dc);
        assert_eq!(fit_body(dc, short, area, flags), short);

        panel.view.as_mut().unwrap().body = "这是多行译文中的一行。\n".repeat(100);
        panel.paint(dc);
        let long = &panel.view.as_ref().unwrap().body;
        let fitted = fit_body(dc, long, area, flags);
        let prefix = fitted.strip_suffix('…').expect("expected an ellipsis");
        assert!(!prefix.is_empty() && long.starts_with(prefix));
        assert!(fitted.len() < long.len());
    }

    #[test]
    fn hud_uses_nonactivating_styles_and_shuts_down() -> Result<()> {
        let config = Arc::new(Mutex::new(GuiConfig::default()));
        let (commit, receive) = mpsc::channel();
        let bar = TranslateCoordinator::new(
            config,
            commit,
            Arc::default(),
            RimeContextSources::default(),
            None,
            None,
        )?;
        let window = hwnd(bar.window);
        let styles = WINDOW_EX_STYLE(unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) } as u32);
        assert!(styles.contains(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST));
        assert_eq!(
            unsafe { SendMessageW(window, WM_MOUSEACTIVATE, Some(WPARAM(0)), Some(LPARAM(0))) }.0,
            MA_NOACTIVATE as isize,
        );
        assert_eq!(
            unsafe { SendMessageW(window, WM_NCHITTEST, Some(WPARAM(0)), Some(LPARAM(0))) }.0,
            HTCLIENT as isize,
        );
        drop(bar);
        assert!(!unsafe { IsWindow(Some(window)) }.as_bool());
        assert!(matches!(
            receive.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        Ok(())
    }

    #[test]
    fn editing_and_switching_providers_invalidate_pending_sends() -> Result<()> {
        use std::io::Read;
        let backend = std::net::TcpListener::bind("127.0.0.1:0")?;
        let mut config = GuiConfig::default();
        config.mode = crate::config::BackendMode::CustomApi;
        config.api_endpoint = format!("http://{}", backend.local_addr()?);
        config.api_model = "test".into();
        config.translate.enabled = true;
        config.translate.enter_mode = TranslateEnterMode::Translation;
        let target = FocusTarget {
            window: (1, 2),
            control: 3,
            anchor: None,
        };
        let context = RimeContext {
            window_id: 1,
            process_id: 2,
            app: "editor.exe".to_owned(),
            window_title: "Editor".to_owned(),
            peer_name: None,
        };
        let mut state = State::default();
        state.set_draft(target, context.clone(), "你好", &config);
        let first = state.generation;
        let draft = state.draft.as_mut().unwrap();
        draft.pending_auto_send = Some(first);
        draft.closed = true;
        draft.status = Translation::Translating(String::new());
        let (request, receive) = DraftRequest::new(&config);
        state.active_request = Some(Arc::clone(&request));
        thread::scope(|scope| -> Result<()> {
            let request_config = &config;
            scope.spawn(move || {
                let result = translate_with_agent(&request.agent, request_config, "你好", |_| {
                    panic!("server has not sent any translation")
                });
                let _ = request.finished.send(result);
            });
            let (mut waiting, _) = backend.accept()?;
            waiting.set_read_timeout(Some(Duration::from_secs(2)))?;
            assert_eq!(waiting.peek(&mut [0])?, 1);
            state.set_draft(target, context, "你好！", &config);
            // Both the coordinator and the peer see cancellation before any response headers.
            assert!(matches!(
                receive.recv_timeout(Duration::from_secs(2))?,
                Err(StreamError::Cancelled)
            ));
            waiting.read_to_end(&mut Vec::new())?;
            drop(waiting);
            Ok(())
        })?;
        let draft = state.draft.as_mut().unwrap();
        assert_ne!(draft.generation, first);
        assert!(draft.closed);
        assert!(draft.pending_auto_send.is_none());
        draft.pending_auto_send = Some(draft.generation);
        draft.status = Translation::Ready("Hello!".to_owned());
        let edited = draft.generation;
        config.translate.provider_mode = TranslateProviderMode::LocalOllama;
        state.refresh(&config);
        let draft = state.draft.unwrap();
        assert_ne!(draft.generation, edited);
        assert!(draft.pending_auto_send.is_none());
        assert!(matches!(draft.status, Translation::Debouncing));
        Ok(())
    }
}
