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
            COLORREF, ERROR_SUCCESS, GetLastError, GlobalFree, HANDLE, HGLOBAL, HINSTANCE, HWND,
            LPARAM, LRESULT, POINT, RECT, SetLastError, WPARAM,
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
const MIN_CARD_WIDTH: i32 = 220;
const MAX_CARD_WIDTH: i32 = 460;
const MIN_CARD_HEIGHT: i32 = 34;
const MAX_CARD_HEIGHT: i32 = 120;
const PAD_X: i32 = 8;
const PAD_Y: i32 = 6;
const STATUS_W: i32 = 10;
const STATUS_GAP: i32 = 6;
const BODY_TOOLBAR_GAP: i32 = 6;
const ICON_SIZE: i32 = 22;
const ICON_GAP: i32 = 3;
const TOOL_COUNT: i32 = 4;
const SCROLLBAR_W: i32 = 6;
const BODY_FLAGS: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_WORDBREAK.0 | DT_EDITCONTROL.0);
const CLASS: PCWSTR = w!("TyperiaryTranslateBar");
const TOOLTIP_CLASS: PCWSTR = w!("TyperiaryTranslateTooltip");
// winuser.h defines this message; windows-rs exports it under UI::Controls.
const WM_MOUSELEAVE: u32 = 0x02a3;
const TICK: u32 = 33;
const TOOLTIP_DELAY: Duration = Duration::from_millis(250);
const WEASEL_HOLD: Duration = Duration::from_millis(1200);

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusKind {
    Loading,
    Streaming,
    Ready,
    Sending,
    Failed,
}

#[derive(Clone, PartialEq, Eq)]
struct View {
    generation: u64,
    session: u64,
    target: FocusTarget,
    status_kind: StatusKind,
    status_label: String,
    direction: String,
    body: String,
    failed: bool,
    mode: TranslateEnterMode,
    send_enabled: bool,
    pinned_position: Option<(i32, i32)>,
    temporary_position: Option<(i32, i32)>,
}

impl View {
    fn display_text(&self) -> (&str, bool) {
        if self.status_kind == StatusKind::Sending {
            (&self.status_label, false)
        } else if !self.body.is_empty() {
            (&self.body, false)
        } else {
            ("翻译中…", true)
        }
    }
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
        Some(View::from_draft(draft, &config, state.temporary_position))
    }
}

impl View {
    fn from_draft(
        draft: &Draft,
        config: &GuiConfig,
        temporary_position: Option<(i32, i32)>,
    ) -> Self {
        let (_, direction) = resolve_target_language(&draft.original, draft.settings.language);
        let mode = config.translate.enter_mode;
        let (mut status_kind, mut status_label, mut body) = match &draft.status {
            Translation::Debouncing => (StatusKind::Loading, "翻译中…", ""),
            Translation::Translating(text) if text.is_empty() => {
                (StatusKind::Loading, "翻译中…", "")
            }
            Translation::Translating(text) => (StatusKind::Streaming, "实时翻译…", text.as_str()),
            Translation::Ready(text) => (StatusKind::Ready, "实时翻译", text.as_str()),
            Translation::Failed(error) => (StatusKind::Failed, "翻译失败", error.as_str()),
        };
        if let Some(error) = &draft.send_error {
            (status_kind, status_label, body) = (StatusKind::Failed, error, error);
        } else if draft.sending.is_some() || draft.pending_auto_send.is_some() {
            status_kind = StatusKind::Sending;
            status_label = if draft.sending == Some(SendKind::Original) {
                "正在发送原文…"
            } else {
                "正在发送译文…"
            };
        }
        Self {
            session: draft.session,
            pinned_position: config.translate.pinned_position,
            temporary_position,
            generation: draft.generation,
            target: draft.target,
            status_kind,
            status_label: status_label.to_owned(),
            direction: direction.to_owned(),
            body: body.to_owned(),
            failed: status_kind == StatusKind::Failed,
            mode,
            send_enabled: draft.sending.is_none()
                && (mode == TranslateEnterMode::Translation
                    || matches!(draft.status, Translation::Ready(_))),
        }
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
    metrics: CardMetrics,
    work: RECT,
    scroll_y: i32,
    wheel_accum: i32,
    scroll_drag: Option<ScrollDrag>,
    hovered: Option<HoverTarget>,
    hover_since: Option<Instant>,
    weasel_memory: Option<WeaselMemory>,
    weasel_hwnd: Option<HWND>,
    view: Option<View>,
    rect: Option<RECT>,
    dpi: u32,
    pressed: Option<(u64, Button, TranslateEnterMode)>,
}

struct Hud {
    shared: Arc<Shared>,
    panel: RefCell<Panel>,
    tooltip: std::cell::Cell<HWND>,
    tip: RefCell<Option<Tip>>,
}

fn hud_loop(shared: Arc<Shared>, ready: SyncSender<Result<usize>>) {
    let _ = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let hud = Hud::new(shared);
    let run = || -> Result<()> {
        let instance = HINSTANCE(unsafe { GetModuleHandleW(PCWSTR::null())? }.0);
        let bar_class = WindowClass::register(instance, CLASS, Some(window_proc))?;
        let tip_class = WindowClass::register(instance, TOOLTIP_CLASS, Some(tooltip_proc))?;
        let window = bar_class.create(&hud, WINDOW_EX_STYLE(0))?;
        let tooltip = tip_class.create(&hud, WS_EX_TRANSPARENT)?;
        hud.tooltip.set(tooltip.0);
        ensure!(
            unsafe { SetTimer(Some(window.0), 1, TICK, None) } != 0,
            "无法启动翻译条定时器"
        );
        if ready.send(Ok(window.0.0 as usize)).is_ok() {
            let mut message = MSG::default();
            unsafe {
                while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
        Ok(())
    };
    if let Err(error) = run() {
        let _ = ready.send(Err(error));
    }
}

// Drop windows before their classes, including on partial initialization.
struct WindowClass {
    name: PCWSTR,
    instance: HINSTANCE,
}

impl WindowClass {
    fn register(instance: HINSTANCE, name: PCWSTR, proc: WNDPROC) -> Result<Self> {
        let class = WNDCLASSW {
            lpfnWndProc: proc,
            hInstance: instance,
            lpszClassName: name,
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
            ..Default::default()
        };
        if unsafe { RegisterClassW(&class) } == 0 {
            return Err(windows::core::Error::from_win32()).context("无法注册翻译条窗口类");
        }
        Ok(Self { name, instance })
    }

    fn create(&self, hud: &Hud, extra: WINDOW_EX_STYLE) -> Result<OwnedWindow> {
        unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | extra,
                self.name,
                w!("实时翻译"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(self.instance),
                Some((hud as *const Hud).cast()),
            )
        }
        .map(OwnedWindow)
        .context("无法创建实时翻译窗口")
    }
}

impl Drop for WindowClass {
    fn drop(&mut self) {
        let _ = unsafe { UnregisterClassW(self.name, Some(self.instance)) };
    }
}

struct OwnedWindow(HWND);

impl Drop for OwnedWindow {
    fn drop(&mut self) {
        if unsafe { IsWindow(Some(self.0)) }.as_bool() {
            let _ = unsafe { DestroyWindow(self.0) };
        }
    }
}

unsafe fn window_hud(window: HWND, msg: u32, lp: LPARAM) -> *const Hud {
    if msg == WM_NCCREATE {
        let create = unsafe { &*(lp.0 as *const CREATESTRUCTW) };
        unsafe { SetWindowLongPtrW(window, GWLP_USERDATA, create.lpCreateParams as isize) };
    }
    unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) as *const Hud }
}

unsafe extern "system" fn window_proc(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let hud = unsafe { window_hud(window, msg, lp) };
    let Some(hud) = (unsafe { hud.as_ref() }) else {
        return unsafe { DefWindowProcW(window, msg, wp, lp) };
    };
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => LRESULT(HTCLIENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_SHOWWINDOW if wp.0 == 0 => {
            hud.reset_panel(window);
            unsafe { DefWindowProcW(window, msg, wp, lp) }
        }
        WM_TIMER => {
            hud.update(window);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = unsafe { BeginPaint(window, &mut ps) };
            hud.panel.borrow().paint_buffered(dc);
            let _ = unsafe { EndPaint(window, &ps) };
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            hud.clear_hover(window);
            let point = message_point(lp);
            let mut panel = hud.panel.borrow_mut();
            panel.pressed = panel.press_at(point);
            if !panel.start_scroll_drag(point)
                && panel
                    .hover_at(point)
                    .is_none_or(|t| t == HoverTarget::Status)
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
            let capture = panel.interacting();
            drop(panel);
            if capture {
                unsafe { SetCapture(window) };
            }
            let _ = unsafe { InvalidateRect(Some(window), None, false) };
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let point = message_point(lp);
            let _ = unsafe {
                TrackMouseEvent(&mut TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: window,
                    ..Default::default()
                })
            };
            hud.drag_to(window, point);
            if hud.panel.borrow_mut().drag_scroll_to(point.y) {
                let _ = unsafe { InvalidateRect(Some(window), None, false) };
            }
            if wp.0 & 1 == 0 && !hud.panel.borrow().interacting() {
                hud.hover_at(window, point);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            hud.clear_hover(window);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            hud.clear_hover(window);
            if hud.panel.borrow_mut().wheel(((wp.0 >> 16) as i16) as i32) {
                let _ = unsafe { InvalidateRect(Some(window), None, false) };
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            hud.end_drag();
            let mut panel = hud.panel.borrow_mut();
            panel.pressed = None;
            panel.scroll_drag = None;
            let _ = unsafe { InvalidateRect(Some(window), None, false) };
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            hud.drag_to(window, message_point(lp));
            hud.end_drag();
            let mut panel = hud.panel.borrow_mut();
            panel.drag_scroll_to(message_point(lp).y);
            panel.scroll_drag = None;
            let pressed = panel.pressed.take();
            let current = panel.press_at(message_point(lp));
            let position = panel.rect.map(|r| (r.left, r.top));
            drop(panel);
            release_capture(window);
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
    fn new(shared: Arc<Shared>) -> Self {
        Self {
            shared,
            panel: Default::default(),
            tooltip: Default::default(),
            tip: Default::default(),
        }
    }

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
        let panel = self.panel.borrow();
        let Some(current) = panel.rect else {
            return;
        };
        let weasel = panel.weasel_hwnd;
        drop(panel);
        let origin = drag.origin;
        let moved = clamp_position(
            (
                origin.left + (cursor.x - drag.cursor.x),
                origin.top + (cursor.y - drag.cursor.y),
            ),
            (current.right - current.left, current.bottom - current.top),
            work,
        );
        if current != moved && position_bar(window, moved, weasel, false).is_ok() {
            self.panel.borrow_mut().rect = Some(moved);
        }
    }

    fn end_drag(&self) {
        let mut panel = self.panel.borrow_mut();
        if let Some(drag) = panel.drag.take() {
            panel.weasel_memory = None;
            if let Some(rect) = panel.rect
                && (rect.left, rect.top) != (drag.origin.left, drag.origin.top)
            {
                self.shared.finish_drag(drag, (rect.left, rect.top));
            }
        }
    }

    fn update(&self, window: HWND) {
        self.update_view(window, self.shared.view());
    }

    fn update_view(&self, window: HWND, view: Option<View>) {
        let Some(view) = view else {
            self.hide(window);
            return;
        };
        let mut panel = self.panel.borrow_mut();
        if let Some(drag) = panel.drag
            && (view.session != drag.session || view.pinned_position != drag.pinned_position)
        {
            panel.drag = None;
            panel.weasel_memory = None;
        }
        let Some((bounds, dpi, weasel)) = place_window(window, &view, &mut panel) else {
            drop(panel);
            self.hide(window);
            return;
        };
        let moved = panel.rect != Some(bounds);
        let show = panel.rect.is_none();
        let reorder = weasel.is_some() && panel.weasel_hwnd != weasel;
        let repaint = panel.view.as_ref() != Some(&view) || moved || panel.dpi != dpi;
        panel.sync_scroll(view.generation);
        panel.view = Some(view);
        panel.rect = Some(bounds);
        panel.weasel_hwnd = weasel;
        panel.dpi = dpi;
        let capture = panel.interacting();
        drop(panel);
        if !capture {
            release_capture(window);
        }
        if (moved || reorder) && position_bar(window, bounds, weasel, show).is_err() {
            self.hide(window);
            return;
        }
        if repaint {
            let _ = unsafe { InvalidateRect(Some(window), None, false) };
        }
        if moved && self.panel.borrow().hovered.is_some() {
            let mut cursor = POINT::default();
            if unsafe { GetCursorPos(&mut cursor) }.is_ok()
                && unsafe { ScreenToClient(window, &mut cursor) }.as_bool()
            {
                self.hover_at(window, cursor);
            }
        }
        self.update_tooltip();
    }

    fn hide(&self, window: HWND) {
        if self.reset_panel(window) {
            let _ = unsafe { ShowWindow(window, SW_HIDE) };
        }
    }

    fn reset_panel(&self, window: HWND) -> bool {
        let visible = self.panel.take().rect.is_some();
        self.hide_tooltip();
        if visible {
            release_capture(window);
        }
        visible
    }

    fn hover_at(&self, window: HWND, point: POINT) {
        let mut panel = self.panel.borrow_mut();
        let target = panel.hover_at(point);
        if panel.hovered != target {
            panel.hovered = target;
            panel.hover_since = target.map(|_| Instant::now());
            drop(panel);
            let _ = unsafe { InvalidateRect(Some(window), None, false) };
            self.update_tooltip();
        }
    }

    fn clear_hover(&self, window: HWND) {
        let mut panel = self.panel.borrow_mut();
        panel.hover_since = None;
        if panel.hovered.take().is_some() {
            let _ = unsafe { InvalidateRect(Some(window), None, false) };
        }
        drop(panel);
        self.hide_tooltip();
    }

    fn hide_tooltip(&self) {
        if self.tip.borrow_mut().take().is_some() {
            let _ = unsafe { ShowWindow(self.tooltip.get(), SW_HIDE) };
        }
    }

    fn update_tooltip(&self) {
        let panel = self.panel.borrow();
        let (Some(target), Some(since), Some(view), Some(bar), Some(layout)) = (
            panel.hovered,
            panel.hover_since,
            &panel.view,
            panel.rect,
            panel.layout(),
        ) else {
            self.hide_tooltip();
            return;
        };
        if panel.interacting() {
            self.hide_tooltip();
            return;
        }
        let previous = self.tip.borrow();
        if previous.is_none() && since.elapsed() < TOOLTIP_DELAY {
            return;
        }
        let text = tooltip_for(view, target);
        let area = layout.target_rect(target);
        let dpi = panel.dpi;
        let work = panel.work;
        let weasel = panel.weasel_hwnd;
        let window = self.tooltip.get();
        let padding = scaled(6, dpi);
        let size = if let Some(tip) = previous
            .as_ref()
            .filter(|tip| tip.text == text && tip.dpi == dpi && tip.work == work)
        {
            (
                tip.bounds.right - tip.bounds.left,
                tip.bounds.bottom - tip.bounds.top,
            )
        } else {
            let dc = unsafe { GetDC(Some(window)) };
            if dc.is_invalid() {
                return;
            }
            let font = Font::select(dc, scaled(12, dpi));
            let mut extent = rect(0, 0, (work.right - work.left - 2 * padding).max(1), 0);
            draw_text(dc, &text, &mut extent, DT_WORDBREAK | DT_CALCRECT);
            drop(font);
            unsafe { ReleaseDC(Some(window), dc) };
            (extent.right + 2 * padding, extent.bottom + 2 * padding)
        };
        let gap = scaled(4, dpi);
        let above = bar.top + area.top - gap - size.1;
        let bounds = clamp_position(
            (
                bar.left + (area.left + area.right - size.0) / 2,
                if above >= work.top {
                    above
                } else {
                    bar.bottom + gap
                },
            ),
            size,
            work,
        );
        let tip = Tip {
            text,
            bounds,
            dpi,
            work,
            weasel,
        };
        if previous.as_ref() == Some(&tip) {
            return;
        }
        drop(previous);
        drop(panel);
        *self.tip.borrow_mut() = Some(tip);
        let flags = SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW;
        if unsafe {
            SetWindowPos(
                window,
                weasel.or(Some(HWND_TOPMOST)),
                bounds.left,
                bounds.top,
                bounds.right - bounds.left,
                bounds.bottom - bounds.top,
                flags,
            )
        }
        .is_err()
        {
            self.hide_tooltip();
        } else {
            let _ = unsafe { InvalidateRect(Some(window), None, false) };
        }
    }
}

fn position_bar(
    window: HWND,
    bounds: RECT,
    weasel: Option<HWND>,
    show: bool,
) -> windows::core::Result<()> {
    let position = |after: Option<HWND>| {
        let mut flags = SWP_NOACTIVATE | SWP_NOOWNERZORDER;
        if after.is_none() {
            flags |= SWP_NOZORDER;
        }
        if show {
            flags |= SWP_SHOWWINDOW;
        }
        unsafe {
            SetWindowPos(
                window,
                after,
                bounds.left,
                bounds.top,
                bounds.right - bounds.left,
                bounds.bottom - bounds.top,
                flags,
            )
        }
    };
    if let Some(candidate) = weasel
        && position(Some(candidate)).is_ok()
    {
        return Ok(());
    }
    position(show.then_some(HWND_TOPMOST))
}

fn release_capture(window: HWND) {
    if unsafe { GetCapture() } == window {
        let _ = unsafe { ReleaseCapture() };
    }
}

#[derive(PartialEq)]
struct Tip {
    text: String,
    bounds: RECT,
    dpi: u32,
    work: RECT,
    weasel: Option<HWND>,
}

unsafe extern "system" fn tooltip_proc(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let hud = unsafe { window_hud(window, msg, lp) };
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = unsafe { BeginPaint(window, &mut ps) };
            if let Some(hud) = unsafe { hud.as_ref() }
                && let Some(tip) = hud.tip.borrow().as_ref()
            {
                let mut area = RECT::default();
                let _ = unsafe { GetClientRect(window, &mut area) };
                fill(dc, area, rgb(38, 40, 46), false);
                fill(dc, area, rgb(92, 90, 88), true);
                let pad = scaled(6, tip.dpi);
                let _font = Font::select(dc, scaled(12, tip.dpi));
                unsafe {
                    SetBkMode(dc, TRANSPARENT);
                    SetTextColor(dc, rgb(241, 238, 233));
                }
                let mut body = rect(pad, pad, area.right - pad, area.bottom - pad);
                draw_text(dc, &tip.text, &mut body, DT_WORDBREAK);
            }
            let _ = unsafe { EndPaint(window, &ps) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, msg, wp, lp) },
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

fn union_rect(a: RECT, b: RECT) -> RECT {
    rect(
        a.left.min(b.left),
        a.top.min(b.top),
        a.right.max(b.right),
        a.bottom.max(b.bottom),
    )
}

fn avoid_obstacles(
    bar: RECT,
    obstacles: &[RECT],
    input: Option<RECT>,
    work: RECT,
    gap: i32,
) -> RECT {
    let size = (bar.right - bar.left, bar.bottom - bar.top);
    let bar = clamp_position((bar.left, bar.top), size, work);
    let Some(blocked) = obstacles
        .iter()
        .copied()
        .filter(|r| overlap_area(bar, *r) > 0)
        .reduce(union_rect)
    else {
        return bar;
    };
    let score = |r: RECT| {
        let dx = i64::from(r.left) - i64::from(bar.left);
        let dy = i64::from(r.top) - i64::from(bar.top);
        (
            obstacles.iter().map(|o| overlap_area(r, *o)).sum::<i64>(),
            input.map_or(0, |i| overlap_area(r, i)),
            dx * dx + dy * dy,
        )
    };
    let mut best = bar;
    let mut best_score = score(bar);
    let mut consider = |x, y| {
        let candidate = clamp_position((x, y), size, work);
        let rank = score(candidate);
        if rank < best_score {
            best = candidate;
            best_score = rank;
        }
    };
    for r in std::iter::once(&blocked).chain(obstacles) {
        for x in [bar.left, r.left, r.right - size.0] {
            consider(x, r.top - gap - size.1);
            consider(x, r.bottom + gap);
            if let Some(input) = input {
                consider(x, input.top - gap - size.1);
                consider(x, input.bottom + gap);
            }
        }
        for y in [bar.top, r.top, r.bottom - size.1] {
            consider(r.left - gap - size.0, y);
            consider(r.right + gap, y);
        }
    }
    best
}

struct WeaselWindow {
    hwnd: HWND,
    rect: RECT,
}

fn weasel_candidate_windows(work: RECT) -> Vec<WeaselWindow> {
    struct Search {
        work: RECT,
        windows: Vec<WeaselWindow>,
    }
    unsafe extern "system" fn visit(window: HWND, param: LPARAM) -> BOOL {
        let search = unsafe { &mut *(param.0 as *mut Search) };
        let mut name = [0; 32];
        let mut bounds = RECT::default();
        unsafe {
            if IsWindowVisible(window).as_bool() {
                let length = GetClassNameW(window, &mut name);
                if &name[..length as usize] == w!("Weasel").as_wide()
                    && GetWindowRect(window, &mut bounds).is_ok()
                    && bounds.right - bounds.left >= 20
                    && bounds.bottom - bounds.top >= 16
                    && overlap_area(bounds, search.work) > 0
                {
                    search.windows.push(WeaselWindow {
                        hwnd: window,
                        rect: bounds,
                    });
                }
            }
        }
        BOOL(1)
    }
    let mut search = Search {
        work,
        windows: Vec::new(),
    };
    let _ = unsafe { EnumWindows(Some(visit), LPARAM((&raw mut search) as isize)) };
    search.windows
}

struct WeaselMemory {
    session: u64,
    rect: RECT,
    seen_at: Instant,
}

fn weasel_obstacles(
    windows: &[WeaselWindow],
    memory: &mut Option<WeaselMemory>,
    session: u64,
    now: Instant,
) -> (Vec<RECT>, Option<HWND>) {
    let primary = windows
        .iter()
        .max_by_key(|w| overlap_area(w.rect, w.rect))
        .map(|w| w.hwnd);
    let mut obstacles: Vec<_> = windows.iter().map(|w| w.rect).collect();
    if let Some(rect) = obstacles.iter().copied().reduce(union_rect) {
        *memory = Some(WeaselMemory {
            session,
            rect,
            seen_at: now,
        });
    } else if let Some(last) = memory
        .as_ref()
        .filter(|m| m.session == session && now.duration_since(m.seen_at) <= WEASEL_HOLD)
    {
        obstacles.push(last.rect);
    } else {
        *memory = None;
    }
    (obstacles, primary)
}

fn place_window(bar: HWND, view: &View, panel: &mut Panel) -> Option<(RECT, u32, Option<HWND>)> {
    let window = hwnd(view.target.window.0 as usize);
    let mut target = RECT::default();
    unsafe { GetWindowRect(window, &mut target) }.ok()?;
    let fixed = panel
        .drag
        .and(panel.rect)
        .map(|r| (r.left, r.top))
        .or(view.pinned_position)
        .or(view.temporary_position);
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
    let text = view.display_text().0;
    if panel.work != work
        || panel.dpi != dpi
        || panel
            .view
            .as_ref()
            .is_none_or(|old| old.display_text().0 != text)
    {
        let dc = unsafe { GetDC(Some(bar)) };
        if dc.is_invalid() {
            return None;
        }
        panel.metrics = measure_card(
            dc,
            text,
            work.right - work.left,
            work.bottom - work.top,
            dpi,
        );
        unsafe { ReleaseDC(Some(bar), dc) };
    }
    panel.work = work;
    let size = (panel.metrics.width, panel.metrics.height);
    let windows = weasel_candidate_windows(work);
    let (obstacles, primary) = weasel_obstacles(
        &windows,
        &mut panel.weasel_memory,
        view.session,
        Instant::now(),
    );
    let bounds = if let Some(position) = fixed {
        clamp_position(position, size, work)
    } else {
        let bar = default_placement(
            target,
            anchor,
            caret,
            work,
            size,
            scaled(8, dpi),
            scaled(110, dpi),
        );
        avoid_obstacles(bar, &obstacles, anchor.or(caret), work, scaled(10, dpi))
    };
    Some((bounds, dpi, primary))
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Button {
    Mode,
    Pin,
    Close,
    Send,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoverTarget {
    Status,
    Button(Button),
}

fn tooltip_for(view: &View, target: HoverTarget) -> String {
    let original = view.mode == TranslateEnterMode::Original;
    match target {
        HoverTarget::Status => {
            return format!(
                "{} · {}（按住空白处拖动位置）",
                view.status_label, view.direction
            );
        }
        HoverTarget::Button(Button::Send) if !original => "发送原文（当前回车发送译文）",
        HoverTarget::Button(Button::Send) if view.send_enabled => "发送译文（当前回车发送原文）",
        HoverTarget::Button(Button::Send) => "发送译文（等待译文就绪）",
        HoverTarget::Button(Button::Mode) if original => "回车默认：发送原文（点击切换为发送译文）",
        HoverTarget::Button(Button::Mode) => "回车默认：发送译文（点击切换为发送原文）",
        HoverTarget::Button(Button::Pin) if view.pinned_position.is_some() => {
            "已钉住位置（点击恢复自动跟随输入框）"
        }
        HoverTarget::Button(Button::Pin) => "钉住当前位置（拖动空白处可临时移动）",
        HoverTarget::Button(Button::Close) => "隐藏本次翻译条",
    }
    .to_owned()
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct CardMetrics {
    width: i32,
    height: i32,
    content_height: i32,
    visible_body_height: i32,
    line_height: i32,
    scrollable: bool,
}

struct Layout {
    bounds: RECT,
    status: RECT,
    body: RECT,
    scrollbar: Option<RECT>,
    scrollbar_thumb: Option<RECT>,
    send: RECT,
    mode: RECT,
    pin: RECT,
    close: RECT,
}

const BUTTONS: [Button; TOOL_COUNT as usize] =
    [Button::Send, Button::Mode, Button::Pin, Button::Close];

impl Layout {
    fn target_rect(&self, target: HoverTarget) -> RECT {
        match target {
            HoverTarget::Status => self.status,
            HoverTarget::Button(Button::Send) => self.send,
            HoverTarget::Button(Button::Mode) => self.mode,
            HoverTarget::Button(Button::Pin) => self.pin,
            HoverTarget::Button(Button::Close) => self.close,
        }
    }
}

#[derive(Clone, Copy)]
struct ScrollDrag {
    offset: i32,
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
        let HoverTarget::Button(button) = self.hover_at(point)? else {
            return None;
        };
        (button != Button::Send || view.send_enabled).then_some((
            view.generation,
            button,
            view.mode,
        ))
    }

    fn interacting(&self) -> bool {
        self.drag.is_some() || self.pressed.is_some() || self.scroll_drag.is_some()
    }

    fn sync_scroll(&mut self, generation: u64) {
        if self
            .view
            .as_ref()
            .is_none_or(|v| v.generation != generation)
        {
            self.scroll_y = 0;
            self.wheel_accum = 0;
            self.scroll_drag = None;
            self.pressed = None;
        } else {
            self.scroll_y = self.scroll_y.clamp(0, self.max_scroll());
            if !self.metrics.scrollable {
                self.scroll_drag = None;
            }
        }
    }

    fn max_scroll(&self) -> i32 {
        (self.metrics.content_height - self.metrics.visible_body_height).max(0)
    }

    fn scroll_by(&mut self, dy: i32) -> bool {
        let next = self.scroll_y.saturating_add(dy).clamp(0, self.max_scroll());
        let changed = next != self.scroll_y;
        self.scroll_y = next;
        changed
    }

    fn wheel(&mut self, delta: i32) -> bool {
        if self.max_scroll() == 0 || self.scroll_drag.is_some() {
            return false;
        }
        self.wheel_accum += delta;
        let steps = self.wheel_accum / WHEEL_DELTA as i32;
        self.wheel_accum %= WHEEL_DELTA as i32;
        let step = (2 * self.metrics.line_height).max(scaled(28, self.dpi));
        self.scroll_by(-steps * step)
    }

    fn start_scroll_drag(&mut self, point: POINT) -> bool {
        let Some(layout) = self.layout() else {
            return false;
        };
        let (Some(track), Some(thumb)) = (layout.scrollbar, layout.scrollbar_thumb) else {
            return false;
        };
        if point.x < track.left - scaled(3, self.dpi)
            || point.x > track.right + scaled(2, self.dpi)
            || point.y < track.top
            || point.y >= track.bottom
        {
            return false;
        }
        let on_thumb = (thumb.top..thumb.bottom).contains(&point.y);
        let offset = if on_thumb {
            point.y - thumb.top
        } else {
            (thumb.bottom - thumb.top) / 2
        };
        self.scroll_drag = Some(ScrollDrag { offset });
        if !on_thumb {
            self.drag_scroll_to(point.y);
        }
        true
    }

    fn drag_scroll_to(&mut self, y: i32) -> bool {
        let Some(drag) = self.scroll_drag else {
            return false;
        };
        let Some(layout) = self.layout() else {
            return false;
        };
        let (Some(track), Some(thumb)) = (layout.scrollbar, layout.scrollbar_thumb) else {
            return false;
        };
        let travel = (track.bottom - track.top) - (thumb.bottom - thumb.top);
        if travel <= 0 || y == thumb.top + drag.offset {
            return false;
        }
        let top = (y - drag.offset - track.top).clamp(0, travel);
        let next = mul_div(top, self.max_scroll(), travel);
        self.scroll_by(next - self.scroll_y)
    }

    fn layout(&self) -> Option<Layout> {
        let bounds = self.rect?;
        let width = bounds.right - bounds.left;
        let height = bounds.bottom - bounds.top;
        let px = |x| scaled(x, self.dpi);
        let icon = px(ICON_SIZE);
        let y = if self.metrics.content_height <= self.metrics.line_height {
            (height - icon) / 2
        } else {
            px(PAD_Y)
        };
        let button = |index| {
            let right = width - px(PAD_X) - index * (icon + px(ICON_GAP));
            rect(right - icon, y, right, y + icon)
        };
        let send = button(3);
        let status = rect(px(PAD_X), y, px(PAD_X) + px(STATUS_W), y + icon);
        let mut body = rect(
            status.right + px(STATUS_GAP),
            px(PAD_Y),
            send.left - px(BODY_TOOLBAR_GAP),
            height - px(PAD_Y),
        );
        let (scrollbar, scrollbar_thumb) = if self.metrics.scrollable && self.max_scroll() > 0 {
            let right = body.right;
            body.right -= px(SCROLLBAR_W);
            let track = rect(body.right + px(2), body.top, right, body.bottom);
            let h = (track.bottom - track.top).max(0);
            let thumb_h = mul_div(
                h,
                self.metrics.visible_body_height,
                self.metrics.content_height,
            )
            .max(px(16))
            .min(h);
            let top = track.top + mul_div(h - thumb_h, self.scroll_y, self.max_scroll());
            (
                Some(track),
                Some(rect(track.left, top, right, top + thumb_h)),
            )
        } else {
            (None, None)
        };
        Some(Layout {
            bounds: rect(0, 0, width, height),
            status,
            body,
            scrollbar,
            scrollbar_thumb,
            send,
            mode: button(2),
            pin: button(1),
            close: button(0),
        })
    }

    fn hover_at(&self, point: POINT) -> Option<HoverTarget> {
        let layout = self.layout()?;
        std::iter::once(HoverTarget::Status)
            .chain(BUTTONS.map(HoverTarget::Button))
            .find(|target| unsafe { PtInRect(&layout.target_rect(*target), point) }.as_bool())
    }

    fn paint_buffered(&self, dc: HDC) {
        let Some(bounds) = self.rect else {
            return;
        };
        let (width, height) = (bounds.right - bounds.left, bounds.bottom - bounds.top);
        if let Some(buffer) = MemoryDc::compatible(dc, width, height) {
            self.paint(buffer.dc);
            if unsafe { BitBlt(dc, 0, 0, width, height, Some(buffer.dc), 0, 0, SRCCOPY) }.is_ok() {
                return;
            }
        }
        self.paint(dc);
    }

    fn paint(&self, dc: HDC) {
        let (Some(view), Some(layout)) = (&self.view, self.layout()) else {
            return;
        };
        fill(dc, layout.bounds, rgb(27, 28, 31), false);
        fill(dc, layout.bounds, rgb(71, 69, 68), true);
        let dot = match view.status_kind {
            StatusKind::Ready => rgb(109, 204, 151),
            StatusKind::Failed => rgb(248, 131, 119),
            _ => rgb(245, 186, 100),
        };
        let diameter = scaled(7, self.dpi);
        let left = (layout.status.left + layout.status.right - diameter) / 2;
        let top = (layout.status.top + layout.status.bottom - diameter) / 2;
        {
            let _pen = Pen::select(dc, 1, dot);
            let _brush = Brush::select(dc, dot);
            let _ = unsafe { Ellipse(dc, left, top, left + diameter, top + diameter) };
        }
        for button in BUTTONS {
            let target = HoverTarget::Button(button);
            let pressed = self.pressed == Some((view.generation, button, view.mode));
            paint_button(
                dc,
                layout.target_rect(target),
                self.dpi,
                button,
                view,
                self.hovered == Some(target),
                pressed,
            );
        }
        if let (Some(track), Some(thumb)) = (layout.scrollbar, layout.scrollbar_thumb) {
            fill(dc, track, rgb(52, 52, 57), false);
            fill(dc, thumb, rgb(147, 139, 132), false);
        }
        let body = layout.body;
        if body.right <= body.left || body.bottom <= body.top || unsafe { SaveDC(dc) } == 0 {
            return;
        }
        unsafe {
            IntersectClipRect(dc, body.left, body.top, body.right, body.bottom);
            SetBkMode(dc, TRANSPARENT);
        }
        let (text, muted) = view.display_text();
        let color = if muted {
            rgb(182, 177, 171)
        } else if view.failed {
            rgb(248, 155, 140)
        } else {
            rgb(241, 238, 233)
        };
        unsafe {
            SetTextColor(dc, color);
        }
        let _font = Font::select(dc, scaled(14, self.dpi));
        let h = self.metrics.content_height;
        let offset = if self.metrics.scrollable {
            -self.scroll_y
        } else {
            ((body.bottom - body.top - h) / 2).max(0)
        };
        let mut area = rect(
            body.left,
            body.top + offset,
            body.right,
            body.top + offset + h,
        );
        draw_text(dc, text, &mut area, BODY_FLAGS);
        drop(_font);
        let _ = unsafe { RestoreDC(dc, -1) };
    }
}

fn mul_div(a: i32, b: i32, divisor: i32) -> i32 {
    ((i64::from(a) * i64::from(b) + i64::from(divisor / 2)) / i64::from(divisor)) as i32
}

// Keep the original selection alive until the owned GDI object is deselected.
struct SelectedObject<T: Copy + Into<HGDIOBJ>> {
    dc: HDC,
    previous: HGDIOBJ,
    handle: T,
}

impl<T: Copy + Into<HGDIOBJ>> SelectedObject<T> {
    fn new(dc: HDC, handle: T) -> Self {
        let previous = unsafe { SelectObject(dc, handle.into()) };
        Self {
            dc,
            previous,
            handle,
        }
    }
}

impl<T: Copy + Into<HGDIOBJ>> Drop for SelectedObject<T> {
    fn drop(&mut self) {
        unsafe {
            if !self.previous.is_invalid() {
                SelectObject(self.dc, self.previous);
            }
            let _ = DeleteObject(self.handle.into());
        }
    }
}

type Font = SelectedObject<HFONT>;
type Pen = SelectedObject<HPEN>;
type Brush = SelectedObject<HBRUSH>;

impl Font {
    fn select(dc: HDC, height: i32) -> Self {
        let font = unsafe {
            CreateFontW(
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
            )
        };
        Self::new(dc, font)
    }
}

impl Pen {
    fn select(dc: HDC, width: i32, color: COLORREF) -> Self {
        Self::new(dc, unsafe { CreatePen(PS_SOLID, width, color) })
    }
}

impl Brush {
    fn select(dc: HDC, color: COLORREF) -> Self {
        Self::new(dc, unsafe { CreateSolidBrush(color) })
    }
}

#[derive(Default)]
struct MemoryDc {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
}

impl MemoryDc {
    fn compatible(reference: HDC, width: i32, height: i32) -> Option<Self> {
        let mut surface = Self {
            dc: unsafe { CreateCompatibleDC(Some(reference)) },
            ..Self::default()
        };
        if surface.dc.is_invalid() {
            return None;
        }
        surface.bitmap = unsafe { CreateCompatibleBitmap(reference, width, height) };
        if surface.bitmap.is_invalid() {
            return None;
        }
        surface.previous = unsafe { SelectObject(surface.dc, surface.bitmap.into()) };
        (!surface.previous.is_invalid()).then_some(surface)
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

fn rgb(r: u32, g: u32, b: u32) -> COLORREF {
    COLORREF(r | (g << 8) | (b << 16))
}

fn fill(dc: HDC, rect: RECT, color: COLORREF, frame: bool) {
    let brush = Brush::select(dc, color);
    unsafe {
        if frame {
            FrameRect(dc, &rect, brush.handle);
        } else {
            FillRect(dc, &rect, brush.handle);
        }
    }
}

fn paint_button(
    dc: HDC,
    area: RECT,
    dpi: u32,
    button: Button,
    view: &View,
    hovered: bool,
    pressed: bool,
) {
    let active = match button {
        Button::Send => view.send_enabled,
        Button::Mode => view.mode == TranslateEnterMode::Translation,
        Button::Pin => view.pinned_position.is_some(),
        Button::Close => false,
    };
    let bright = active && button == Button::Send;
    let (mut background, foreground) = if bright {
        (rgb(239, 170, 113), rgb(48, 30, 21))
    } else if active {
        (rgb(98, 61, 41), rgb(255, 199, 148))
    } else if button == Button::Send {
        (rgb(45, 46, 50), rgb(150, 151, 155))
    } else {
        (rgb(52, 53, 58), rgb(212, 212, 215))
    };
    if pressed {
        background = if bright {
            rgb(211, 142, 93)
        } else {
            rgb(108, 78, 61)
        };
    } else if hovered {
        background = if bright {
            rgb(255, 193, 142)
        } else if active {
            rgb(125, 77, 49)
        } else {
            rgb(74, 75, 82)
        };
    }
    fill(dc, area, background, false);
    if active && button != Button::Send {
        fill(dc, area, rgb(204, 141, 94), true);
    }
    let pt = |x, y| POINT {
        x: area.left + scaled(x, dpi),
        y: area.top + scaled(y, dpi),
    };
    let _pen = Pen::select(dc, scaled(1, dpi).max(1), foreground);
    let stroke = |points: &[POINT]| {
        let _ = unsafe { Polyline(dc, points) };
    };
    match button {
        Button::Send => {
            let _brush = Brush::select(dc, foreground);
            let _ = unsafe { Polygon(dc, &[pt(5, 5), pt(17, 11), pt(5, 17), pt(8, 11)]) };
        }
        Button::Mode => {
            stroke(&[pt(16, 6), pt(16, 12), pt(6, 12)]);
            stroke(&[pt(10, 8), pt(6, 12), pt(10, 16)]);
        }
        Button::Pin => {
            let _brush = Brush::select(dc, if active { foreground } else { background });
            let _ = unsafe {
                Polygon(
                    dc,
                    &[
                        pt(8, 5),
                        pt(14, 5),
                        pt(13, 9),
                        pt(16, 13),
                        pt(6, 13),
                        pt(9, 9),
                    ],
                )
            };
            stroke(&[pt(11, 13), pt(11, 18)]);
        }
        Button::Close => {
            stroke(&[pt(6, 6), pt(16, 16)]);
            stroke(&[pt(15, 6), pt(5, 16)]);
        }
    }
}

// DrawTextW may dereference the slice pointer even for zero characters.
fn draw_text(dc: HDC, text: &str, area: &mut RECT, flags: DRAW_TEXT_FORMAT) -> i32 {
    let mut wide: Vec<_> = text.encode_utf16().collect();
    if wide.is_empty() {
        return 0;
    }
    unsafe { DrawTextW(dc, &mut wide, area, flags | DT_NOPREFIX) }
}

fn measure_card(dc: HDC, text: &str, max_work_w: i32, max_work_h: i32, dpi: u32) -> CardMetrics {
    let px = |x| scaled(x, dpi);
    let _font = Font::select(dc, px(14));
    let mut metrics = TEXTMETRICW::default();
    let _ = unsafe { GetTextMetricsW(dc, &mut metrics) };
    let line_height = metrics.tmHeight.max(1);
    let max_w = px(MAX_CARD_WIDTH).min(max_work_w).max(1);
    let max_h = px(MAX_CARD_HEIGHT).min(max_work_h).max(1);
    let toolbar_w = TOOL_COUNT * px(ICON_SIZE) + (TOOL_COUNT - 1) * px(ICON_GAP);
    let chrome_w = 2 * px(PAD_X) + px(STATUS_W) + px(STATUS_GAP) + px(BODY_TOOLBAR_GAP) + toolbar_w;
    let widest_line = text
        .split('\n')
        .filter(|s| !s.is_empty())
        .map(|line| {
            let mut area = RECT::default();
            draw_text(dc, line, &mut area, DT_SINGLELINE | DT_CALCRECT);
            area.right
        })
        .max()
        .unwrap_or(0);
    let mut width = (widest_line + chrome_w + px(4)).clamp(px(MIN_CARD_WIDTH).min(max_w), max_w);
    let measure = |body_w: i32| {
        let mut area = rect(0, 0, body_w.max(1), 0);
        draw_text(dc, text, &mut area, BODY_FLAGS | DT_CALCRECT).max(line_height)
    };
    let max_body_h = (max_h - 2 * px(PAD_Y)).max(line_height);
    let mut content_height = measure(width - chrome_w);
    let scrollable = content_height > max_body_h;
    if scrollable {
        width = (width + px(SCROLLBAR_W)).min(max_w);
        content_height = measure(width - chrome_w - px(SCROLLBAR_W));
    }
    let visible_body_height = content_height.min(max_body_h).max(line_height);
    let height = (visible_body_height + 2 * px(PAD_Y)).clamp(px(MIN_CARD_HEIGHT).min(max_h), max_h);
    CardMetrics {
        width,
        height,
        content_height,
        visible_body_height,
        line_height,
        scrollable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TranslateProviderMode;

    impl MemoryDc {
        fn new(width: i32, height: i32) -> Self {
            let screen = unsafe { GetDC(None) };
            let buffer = Self::compatible(screen, width, height);
            unsafe { ReleaseDC(None, screen) };
            buffer.expect("create color memory DC")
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
        let avoid = |obstacle| avoid_obstacles(bar, &[obstacle], None, work, 8);
        assert_eq!(avoid(rect(500, 100, 600, 180)), bar);
        assert_eq!(avoid(rect(380, 160, 470, 200)), rect(300, 72, 500, 152));
        assert_eq!(avoid(rect(380, 40, 470, 140)), rect(300, 148, 500, 228));
        assert_eq!(avoid(rect(380, 0, 470, 390)), rect(172, 100, 372, 180));
        assert_eq!(avoid(rect(0, 0, 470, 390)), rect(478, 100, 678, 180));
        assert_eq!(
            avoid_obstacles(rect(-10, -10, 190, 70), &[work], None, work, 8),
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

    fn view_with_body(text: &str) -> View {
        View {
            generation: 1,
            session: 1,
            target: FocusTarget {
                window: (0, 0),
                control: 0,
                anchor: None,
            },
            pinned_position: None,
            temporary_position: None,
            status_kind: StatusKind::Ready,
            status_label: "实时翻译".into(),
            direction: "中→英".into(),
            body: text.into(),
            failed: false,
            mode: TranslateEnterMode::Original,
            send_enabled: true,
        }
    }

    fn measured_panel(dc: HDC, text: &str, dpi: u32) -> Panel {
        let view = view_with_body(text);
        let metrics = measure_card(dc, view.display_text().0, 1600, 1200, dpi);
        Panel {
            metrics,
            dpi,
            rect: Some(rect(0, 0, metrics.width, metrics.height)),
            view: Some(view),
            ..Default::default()
        }
    }

    #[test]
    fn card_fits_text_dpi_scrollbar_and_work_area() {
        let dc = MemoryDc::new(1000, 300);
        for dpi in [96, 120, 144, 192] {
            let px = |v| scaled(v, dpi);
            let measure = |s| measure_card(dc.dc, s, 1600, 1200, dpi);
            let empty = measure("");
            let short = measure("Hi");
            assert!(measure_card(dc.dc, &"W".repeat(1200), 1600, 1200, dpi).scrollable);
            assert_eq!(short, empty);
            assert_eq!(short.width, px(MIN_CARD_WIDTH));
            assert_eq!(short.visible_body_height, short.line_height);
            assert!(short.height >= px(MIN_CARD_HEIGHT));
            let medium = measure("这是一条长度适中的译文");
            assert!(short.width < medium.width && medium.width < px(MAX_CARD_WIDTH));
            assert_eq!(medium.height, short.height);
            let three = measure("第一行\n第二行\n第三行");
            assert_eq!(three.content_height, 3 * three.line_height);
            assert!(three.height > short.height && !three.scrollable);
            let tall = measured_panel(dc.dc, &"第一行\n".repeat(20), dpi);
            assert_eq!(tall.metrics.width, three.width + px(SCROLLBAR_W));
            let long = measured_panel(dc.dc, &"这是一段会换行的长译文。".repeat(180), dpi);
            assert!(long.metrics.scrollable);
            assert_eq!(long.metrics.width, px(MAX_CARD_WIDTH));
            assert_eq!(long.metrics.height, px(MAX_CARD_HEIGHT));
            let layout = long.layout().unwrap();
            assert_eq!(layout.send.top, px(PAD_Y));
            assert_eq!(
                layout.close.right - layout.send.left,
                4 * px(ICON_SIZE) + 3 * px(ICON_GAP)
            );
            let track = layout.scrollbar.unwrap();
            assert_eq!(track.right - layout.body.right, px(SCROLLBAR_W));
            let font = Font::select(dc.dc, px(14));
            let mut area = layout.body;
            assert_eq!(
                draw_text(
                    dc.dc,
                    &long.view.as_ref().unwrap().body,
                    &mut area,
                    BODY_FLAGS | DT_CALCRECT
                ),
                long.metrics.content_height
            );
            drop(font);
            let small = measure_card(dc.dc, "缩小工作区", 165, 30, dpi);
            assert_eq!(small.width, 165);
            assert_eq!(small.height, 30);
        }
    }

    #[test]
    fn wheel_accumulates_and_stream_updates_preserve_scroll_until_generation_changes() {
        let dc = MemoryDc::new(460, 120);
        let mut panel = measured_panel(dc.dc, &"多行文本\n".repeat(40), 96);
        let step = (panel.metrics.line_height * 2).max(28);
        assert!(!panel.wheel(-30));
        assert!(!panel.wheel(-60));
        assert!(panel.wheel(-30));
        assert_eq!(panel.scroll_y, step);
        assert!(panel.wheel(-240));
        assert_eq!(panel.scroll_y, 3 * step);
        assert!(panel.wheel(120));
        assert_eq!(panel.scroll_y, 2 * step);
        assert!(panel.scroll_by(i32::MAX));
        assert_eq!(panel.scroll_y, panel.max_scroll());
        panel.metrics = measure_card(dc.dc, &"短一些\n".repeat(12), 1600, 1200, 96);
        panel.sync_scroll(1);
        assert_eq!(panel.scroll_y, panel.max_scroll());
        panel.metrics = measure_card(dc.dc, &"继续追加\n".repeat(100), 1600, 1200, 96);
        let offset = panel.scroll_y;
        panel.sync_scroll(1);
        assert_eq!(panel.scroll_y, offset);
        panel.wheel(-35);
        panel.scroll_drag = Some(ScrollDrag { offset: 2 });
        panel.sync_scroll(2);
        assert_eq!((panel.scroll_y, panel.wheel_accum), (0, 0));
        assert!(panel.scroll_drag.is_none());
    }

    #[test]
    fn scrollbar_click_and_drag_reach_both_ends_without_moving_bar() {
        let dc = MemoryDc::new(460, 120);
        let mut panel = measured_panel(dc.dc, &"翻译行\n".repeat(100), 96);
        let layout = panel.layout().unwrap();
        let track = layout.scrollbar.unwrap();
        let thumb = layout.scrollbar_thumb.unwrap();
        assert_eq!(thumb.bottom - thumb.top, 16);
        assert!(!panel.start_scroll_drag(POINT {
            x: track.left - 4,
            y: thumb.top
        }));
        assert!(panel.start_scroll_drag(POINT {
            x: track.left - 3,
            y: thumb.top + 2
        }));
        assert!(!panel.drag_scroll_to(thumb.top + 2));
        assert!(panel.drag_scroll_to(track.bottom + 20));
        assert_eq!(panel.scroll_y, panel.max_scroll());
        assert_eq!(
            panel.layout().unwrap().scrollbar_thumb.unwrap().bottom,
            track.bottom
        );
        assert!(panel.drag_scroll_to(track.top - 20));
        assert_eq!(panel.scroll_y, 0);
        panel.scroll_drag = None;
        let mid = (track.top + track.bottom) / 2;
        assert!(panel.start_scroll_drag(POINT {
            x: track.right + 2,
            y: mid
        }));
        let thumb = panel.layout().unwrap().scrollbar_thumb.unwrap();
        assert!(((thumb.top + thumb.bottom) / 2 - mid).abs() <= 1);
        assert!(panel.scroll_drag.is_some() && panel.drag.is_none() && panel.pressed.is_none());
    }

    #[test]
    fn memory_dc_renders_vector_icons_and_clips_scrolled_text() {
        let dc = MemoryDc::new(460, 120);
        let pixel = |x, y| unsafe { GetPixel(dc.dc, x, y) };
        let pixels = |r: RECT| {
            (r.top..r.bottom)
                .flat_map(|y| (r.left..r.right).map(move |x| pixel(x, y)))
                .collect::<Vec<_>>()
        };
        for text in [
            "",
            "短译文",
            &format!("开头\n{}结尾", "流式追加的一行\n".repeat(20)),
        ] {
            let mut panel = measured_panel(dc.dc, text, 96);
            let layout = panel.layout().unwrap();
            panel.paint(dc.dc);
            let status_color = |r: RECT| pixel((r.left + r.right) / 2, (r.top + r.bottom) / 2);
            assert_eq!(status_color(layout.status), rgb(109, 204, 151));
            for button in BUTTONS {
                let target = HoverTarget::Button(button);
                let area = layout.target_rect(target);
                assert!(
                    pixels(area)
                        .iter()
                        .any(|p| *p != pixel(area.left, area.top)),
                    "{button:?}"
                );
                assert_eq!(
                    panel.hover_at(POINT {
                        x: area.left,
                        y: area.top
                    }),
                    Some(target)
                );
                let normal = pixel(area.left + 1, area.top + 1);
                panel.hovered = Some(target);
                panel.paint_buffered(dc.dc);
                assert_ne!(pixel(area.left + 1, area.top + 1), normal);
                panel.hovered = None;
            }
            if panel.metrics.scrollable {
                panel.paint(dc.dc);
                let body = pixels(layout.body);
                let toolbar = pixels(rect(
                    layout.send.left,
                    0,
                    layout.bounds.right,
                    layout.bounds.bottom,
                ));
                panel.scroll_by(i32::MAX);
                panel.paint(dc.dc);
                assert_ne!(body, pixels(layout.body));
                assert_eq!(
                    toolbar,
                    pixels(rect(
                        layout.send.left,
                        0,
                        layout.bounds.right,
                        layout.bounds.bottom
                    ))
                );
            }
            for (kind, color) in [
                (StatusKind::Failed, rgb(248, 131, 119)),
                (StatusKind::Streaming, rgb(245, 186, 100)),
            ] {
                let view = panel.view.as_mut().unwrap();
                view.status_kind = kind;
                view.mode = TranslateEnterMode::Translation;
                view.pinned_position = Some((2, 3));
                view.send_enabled = false;
                panel.paint(dc.dc);
                assert_eq!(status_color(layout.status), color);
            }
        }
    }

    #[test]
    fn painting_restores_gdi_selections_and_releases_the_back_buffer() {
        let surface = MemoryDc::new(460, 120);
        let dc = surface.dc;
        let originals = || {
            [OBJ_PEN, OBJ_BRUSH, OBJ_FONT, OBJ_BITMAP]
                .map(|kind| unsafe { GetCurrentObject(dc, kind) })
        };
        let before = originals();
        let panel = measured_panel(dc, &"测试\n".repeat(40), 96);
        for _ in 0..4 {
            panel.paint(dc);
            panel.paint_buffered(dc);
            assert_eq!(originals(), before);
        }
        let bitmap = surface.bitmap;
        drop(surface);
        let _ = unsafe { GdiFlush() };
        let mut info = BITMAP::default();
        assert_eq!(
            unsafe {
                GetObjectW(
                    bitmap.into(),
                    size_of::<BITMAP>() as i32,
                    Some((&raw mut info).cast()),
                )
            },
            0
        );
        assert!(unsafe { GetCurrentObject(dc, OBJ_BITMAP) }.is_invalid());
    }

    #[test]
    fn tooltips_describe_every_status_and_action() {
        let mut view = view_with_body("");
        assert_eq!(view.display_text(), ("翻译中…", true));
        let tip = |v: &View, button| tooltip_for(v, HoverTarget::Button(button));
        assert_eq!(
            tooltip_for(&view, HoverTarget::Status),
            "实时翻译 · 中→英（按住空白处拖动位置）"
        );
        assert_eq!(tip(&view, Button::Send), "发送译文（当前回车发送原文）");
        view.send_enabled = false;
        assert_eq!(tip(&view, Button::Send), "发送译文（等待译文就绪）");
        assert_eq!(
            tip(&view, Button::Mode),
            "回车默认：发送原文（点击切换为发送译文）"
        );
        assert_eq!(
            tip(&view, Button::Pin),
            "钉住当前位置（拖动空白处可临时移动）"
        );
        view.pinned_position = Some((0, 0));
        view.mode = TranslateEnterMode::Translation;
        assert_eq!(tip(&view, Button::Send), "发送原文（当前回车发送译文）");
        assert_eq!(
            tip(&view, Button::Mode),
            "回车默认：发送译文（点击切换为发送原文）"
        );
        assert_eq!(
            tip(&view, Button::Pin),
            "已钉住位置（点击恢复自动跟随输入框）"
        );
        assert_eq!(tip(&view, Button::Close), "隐藏本次翻译条");
    }

    #[test]
    fn avoidance_scores_all_windows_then_input_before_travel() {
        let work = rect(0, 0, 800, 400);
        let bar = rect(300, 150, 500, 210);
        let obstacles = [rect(280, 170, 510, 230), rect(300, 95, 500, 150)];
        let input = rect(260, 235, 550, 310);
        let moved = avoid_obstacles(bar, &obstacles, Some(input), work, 10);
        for r in obstacles {
            assert_eq!(overlap_area(moved, r), 0);
        }
        assert_eq!(overlap_area(moved, input), 0);
        assert_eq!(moved, rect(300, 25, 500, 85));
        let blocked = [work, rect(0, 0, 600, 400)];
        assert_eq!(
            avoid_obstacles(bar, &blocked, None, work, 10),
            rect(600, 150, 800, 210)
        );
    }

    #[test]
    fn candidate_memory_holds_union_for_this_session_without_a_stale_hwnd() {
        let now = Instant::now();
        let status = WeaselWindow {
            hwnd: hwnd(1),
            rect: rect(25, 25, 60, 50),
        };
        let candidate = WeaselWindow {
            hwnd: hwnd(2),
            rect: rect(55, 60, 300, 125),
        };
        let union = union_rect(status.rect, candidate.rect);
        let windows = [status, candidate];
        let mut memory = None;
        let (obstacles, primary) = weasel_obstacles(&windows, &mut memory, 1, now);
        assert_eq!(obstacles, vec![windows[0].rect, windows[1].rect]);
        assert_eq!(primary, Some(hwnd(2)));
        assert_eq!(
            weasel_obstacles(&[], &mut memory, 1, now + WEASEL_HOLD),
            (vec![union], None)
        );
        assert_eq!(
            weasel_obstacles(
                &[],
                &mut memory,
                1,
                now + WEASEL_HOLD + Duration::from_millis(1)
            ),
            (vec![], None)
        );
        weasel_obstacles(&windows, &mut memory, 1, now);
        assert_eq!(weasel_obstacles(&[], &mut memory, 2, now), (vec![], None));
        assert!(memory.is_none());
    }

    #[test]
    fn native_candidate_windows_are_filtered_and_stream_resize_preserves_z_order() -> Result<()> {
        let instance = HINSTANCE(unsafe { GetModuleHandleW(PCWSTR::null())? }.0);
        unsafe extern "system" fn candidate_proc(
            window: HWND,
            msg: u32,
            wp: WPARAM,
            lp: LPARAM,
        ) -> LRESULT {
            unsafe { DefWindowProcW(window, msg, wp, lp) }
        }
        let _class = WindowClass::register(instance, w!("Weasel"), Some(candidate_proc))?;
        let monitor = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTONEAREST) };
        let work = work_area(monitor).unwrap();
        let (x, y) = (work.left + 10, work.top + 10);
        let popup = |class: PCWSTR, w, h, visible| -> Result<OwnedWindow> {
            let style = if visible {
                WS_POPUP | WS_VISIBLE
            } else {
                WS_POPUP
            };
            Ok(OwnedWindow(unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                    class,
                    PCWSTR::null(),
                    style,
                    x,
                    y,
                    w,
                    h,
                    None,
                    None,
                    Some(instance),
                    None,
                )?
            }))
        };
        let main = popup(w!("Weasel"), 174, 55, true)?;
        let status = popup(w!("Weasel"), 29, 20, true)?;
        let hidden = popup(w!("Weasel"), 180, 80, false)?;
        let tiny = popup(w!("Weasel"), 19, 15, true)?;
        let bar = popup(w!("STATIC"), 20, 20, false)?;
        let ours = |w: &WeaselWindow| [main.0, status.0, hidden.0, tiny.0].contains(&w.hwnd);
        let windows: Vec<_> = weasel_candidate_windows(work)
            .into_iter()
            .filter(ours)
            .collect();
        assert_eq!(windows.len(), 2);
        assert!(windows.iter().any(|w| w.hwnd == status.0));
        let (_, primary) = weasel_obstacles(&windows, &mut None, 1, Instant::now());
        assert_eq!(primary, Some(main.0));
        let outside = rect(x + 260, y + 200, x + 500, y + 400);
        assert!(weasel_candidate_windows(outside).iter().all(|w| !ours(w)));

        // Ignore unrelated desktop windows; compare only the relative Z-order of this pair.
        let is_above = |a, b| {
            let mut next = unsafe { GetWindow(b, GW_HWNDPREV) };
            while let Ok(window) = next {
                if window == a {
                    return true;
                }
                next = unsafe { GetWindow(window, GW_HWNDPREV) };
            }
            false
        };
        position_bar(bar.0, outside, primary, true)?;
        assert!(unsafe { IsWindowVisible(bar.0) }.as_bool());
        assert!(is_above(main.0, bar.0));
        position_bar(bar.0, outside, Some(status.0), false)?;
        assert!(is_above(status.0, bar.0));
        let resized = rect(
            outside.left,
            outside.top,
            outside.right + 20,
            outside.bottom - 40,
        );
        position_bar(bar.0, resized, None, false)?;
        assert!(is_above(status.0, bar.0));
        Ok(())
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
        let thread = unsafe { GetWindowThreadProcessId(window, None) };
        let mut tip = HWND::default();
        unsafe extern "system" fn find_tip(window: HWND, param: LPARAM) -> BOOL {
            let mut name = [0; 64];
            let len = unsafe { GetClassNameW(window, &mut name) };
            if &name[..len as usize] == unsafe { TOOLTIP_CLASS.as_wide() } {
                unsafe { *(param.0 as *mut HWND) = window };
                return BOOL(0);
            }
            BOOL(1)
        }
        let _ =
            unsafe { EnumThreadWindows(thread, Some(find_tip), LPARAM((&raw mut tip) as isize)) };
        assert!(!tip.is_invalid());
        let tip_style = WINDOW_EX_STYLE(unsafe { GetWindowLongPtrW(tip, GWL_EXSTYLE) } as u32);
        assert!(
            tip_style
                .contains(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_TRANSPARENT)
        );
        assert_eq!(
            unsafe { SendMessageW(tip, WM_MOUSEACTIVATE, None, None) }.0,
            MA_NOACTIVATE as isize
        );
        assert_eq!(
            unsafe { SendMessageW(tip, WM_NCHITTEST, None, None) }.0,
            HTTRANSPARENT as isize
        );
        check_tooltip_interaction(bar.shared.clone())?;
        drop(bar);
        assert!(!unsafe { IsWindow(Some(window)) }.as_bool());
        assert!(!unsafe { IsWindow(Some(tip)) }.as_bool());
        let instance = HINSTANCE(unsafe { GetModuleHandleW(PCWSTR::null())? }.0);
        for class in [CLASS, TOOLTIP_CLASS] {
            assert!(
                unsafe { GetClassInfoW(Some(instance), class, &mut WNDCLASSW::default()) }.is_err()
            );
        }
        assert!(matches!(
            receive.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        Ok(())
    }

    fn check_tooltip_interaction(shared: Arc<Shared>) -> Result<()> {
        // Exercise mouse messages on this test thread without moving the desktop cursor.
        let hud = Hud::new(shared);
        let instance = HINSTANCE(unsafe { GetModuleHandleW(PCWSTR::null())? }.0);
        let bar_class =
            WindowClass::register(instance, w!("TranslateHudMouseTest"), Some(window_proc))?;
        let tip_class = WindowClass::register(
            instance,
            w!("TranslateTooltipMouseTest"),
            Some(tooltip_proc),
        )?;
        let bar = bar_class.create(&hud, WINDOW_EX_STYLE(0))?;
        let tip = tip_class.create(&hud, WS_EX_TRANSPARENT)?;
        hud.tooltip.set(tip.0);
        let mut view = view_with_body(&"测试正文\n".repeat(12));
        let work =
            work_area(unsafe { MonitorFromWindow(bar.0, MONITOR_DEFAULTTONEAREST) }).unwrap();
        view.target.window.0 = bar.0.0 as u64;
        view.pinned_position = Some((work.left, work.top));
        hud.update_view(bar.0, Some(view.clone()));
        let layout = hud.panel.borrow().layout().unwrap();
        let mouse = |msg, r: RECT| {
            let lp = LPARAM((((r.top + 1) << 16) | (r.left + 1)) as isize);
            unsafe { SendMessageW(bar.0, msg, None, Some(lp)) };
        };
        mouse(WM_MOUSEMOVE, layout.mode);
        assert_eq!(
            hud.panel.borrow().hovered,
            Some(HoverTarget::Button(Button::Mode))
        );
        assert!(!unsafe { IsWindowVisible(tip.0) }.as_bool());
        hud.panel.borrow_mut().hover_since = Some(Instant::now() - TOOLTIP_DELAY);
        hud.update_tooltip();
        assert!(unsafe { IsWindowVisible(tip.0) }.as_bool());
        assert!(
            hud.tip.borrow().as_ref().unwrap().bounds.top
                >= hud.panel.borrow().rect.unwrap().bottom
        );
        mouse(WM_MOUSEMOVE, layout.close);
        assert_eq!(hud.tip.borrow().as_ref().unwrap().text, "隐藏本次翻译条");
        mouse(WM_MOUSEMOVE, layout.body);
        assert!(!unsafe { IsWindowVisible(tip.0) }.as_bool());

        mouse(WM_MOUSEMOVE, layout.pin);
        hud.panel.borrow_mut().hover_since = Some(Instant::now() - TOOLTIP_DELAY);
        hud.update_tooltip();
        unsafe { SendMessageW(bar.0, WM_MOUSELEAVE, None, None) };
        assert!(!unsafe { IsWindowVisible(tip.0) }.as_bool());
        mouse(WM_MOUSEMOVE, layout.pin);
        hud.panel.borrow_mut().hover_since = Some(Instant::now() - TOOLTIP_DELAY);
        hud.update_tooltip();
        mouse(WM_LBUTTONDOWN, layout.scrollbar_thumb.unwrap());
        assert!(!unsafe { IsWindowVisible(tip.0) }.as_bool());
        assert!(hud.panel.borrow().scroll_drag.is_some());
        assert_eq!(unsafe { GetCapture() }, bar.0);
        hud.update_view(bar.0, None);
        assert!(hud.panel.borrow().scroll_drag.is_none());
        assert_ne!(unsafe { GetCapture() }, bar.0);

        view.pinned_position = Some((work.left, work.top + 120));
        hud.update_view(bar.0, Some(view));
        unsafe {
            SendMessageW(
                bar.0,
                WM_MOUSEWHEEL,
                Some(WPARAM(((-120i16 as u16 as usize) << 16) | 1)),
                None,
            )
        };
        assert!(hud.panel.borrow().scroll_y > 0);
        mouse(WM_MOUSEMOVE, layout.send);
        hud.panel.borrow_mut().hover_since = Some(Instant::now() - TOOLTIP_DELAY);
        hud.update_tooltip();
        assert!(
            hud.tip.borrow().as_ref().unwrap().bounds.bottom
                <= hud.panel.borrow().rect.unwrap().top + layout.send.top
        );
        let _ = unsafe { ShowWindow(bar.0, SW_HIDE) };
        assert!(!unsafe { IsWindowVisible(tip.0) }.as_bool());
        let panel = hud.panel.borrow();
        assert_eq!((panel.scroll_y, panel.wheel_accum), (0, 0));
        assert!(panel.weasel_memory.is_none());
        Ok(())
    }

    #[test]
    fn sending_and_errors_replace_the_full_display_text() {
        let config = GuiConfig::default();
        let target = view_with_body("").target;
        let context = RimeContext {
            window_id: 1,
            process_id: 2,
            app: "test".into(),
            window_title: String::new(),
            peer_name: None,
        };
        let mut state = State::default();
        state.set_draft(target, context, "你好", &config);
        let mut draft = state.draft.unwrap();
        let view = |d: &Draft| View::from_draft(d, &config, None);
        assert_eq!(view(&draft).display_text(), ("翻译中…", true));
        let full = "长译文".repeat(2500);
        draft.status = Translation::Translating(full.clone());
        assert_eq!(view(&draft).display_text(), (full.as_str(), false));
        assert_eq!(view(&draft).status_kind, StatusKind::Streaming);
        draft.pending_auto_send = Some(draft.generation);
        assert_eq!(view(&draft).display_text(), ("正在发送译文…", false));
        draft.sending = Some(SendKind::Original);
        assert_eq!(view(&draft).display_text(), ("正在发送原文…", false));
        draft.send_error = Some("目标输入框已改变".into());
        let failed = view(&draft);
        assert!(failed.failed);
        assert_eq!(failed.status_kind, StatusKind::Failed);
        assert_eq!(failed.display_text(), ("目标输入框已改变", false));
        assert_eq!(failed.status_label, failed.body);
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
