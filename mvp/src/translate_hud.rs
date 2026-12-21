use std::{
    cell::RefCell,
    mem::size_of,
    path::PathBuf,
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
            LPARAM, LRESULT, POINT, RECT, SIZE, SetLastError, WPARAM,
        },
        Graphics::Gdi::*,
        System::{DataExchange::*, LibraryLoader::GetModuleHandleW, Memory::*, Ole::*},
        UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::{BOOL, PCWSTR, w},
};

use crate::{
    config::{GuiConfig, TranslateEnterMode, TranslateTarget},
    rime::{RecentRimeDeduper, RimeContext, next_session_id},
    rime_pipe::{
        AnchorRect, Apartment, ForegroundInspector, RimeContextSources, RimeTranslateBridge,
        TranslatePayload, TranslateScopeKind, WindowKey, foreground_window, gui_thread_info,
        is_translatable_uia_buffer,
    },
    store::NewCommit,
    translate::{
        StreamControl, StreamError, StreamResult, TranslationCache, TranslationEvent,
        is_pure_digits, local_translation_model, provider_tag, resolve_cached_full_translation,
        resolve_target_language, should_translate_for_target, translate_with_agent_draft,
        translation_agent, warmup_translation_model,
    },
    unix_time_ms,
};

pub use crate::daemon::TranslatePauseSnapshot;

pub struct TranslatePauseScope {
    pub window_id: u64,
    pub process_id: u32,
    pub control_id: usize,
    pub peer_name: Option<String>,
    pub app: String,
}

impl TranslatePauseScope {
    fn same_dialog(&self, window: WindowKey, control: usize, peer: Option<&str>) -> bool {
        window == (self.window_id, self.process_id)
            && peer == self.peer_name.as_deref()
            && (peer.is_some()
                || self.control_id == 0
                || control == 0
                || self.control_id == control)
    }

    pub fn matches(&self, window: WindowKey, control: usize, context: &RimeContext) -> bool {
        self.same_dialog(window, control, context.peer_name.as_deref())
    }
}

#[derive(Default)]
pub struct TranslatePauseState {
    pub session_paused: bool,
    pub muted_scopes: Vec<TranslatePauseScope>,
}

impl TranslatePauseState {
    pub fn mute_scope(&mut self, scope: TranslatePauseScope) {
        let window = (scope.window_id, scope.process_id);
        // A window-wide mute subsumes its individual anonymous controls.
        if scope.peer_name.is_none() && scope.control_id == 0 {
            self.muted_scopes.retain(|existing| {
                existing.control_id == 0 || !existing.same_dialog(window, 0, None)
            });
        }
        if self.muted_scopes.iter().any(|existing| {
            existing.same_dialog(window, scope.control_id, scope.peer_name.as_deref())
        }) {
            return;
        }
        if self.muted_scopes.len() == 64 {
            self.muted_scopes.remove(0);
        }
        self.muted_scopes.push(scope);
    }

    pub fn pause_session(&mut self) {
        self.session_paused = true;
    }

    pub fn resume_all(&mut self) {
        self.session_paused = false;
        self.muted_scopes.clear();
    }

    pub fn is_paused_for(&self, window: WindowKey, control: usize, context: &RimeContext) -> bool {
        self.session_paused
            || self
                .muted_scopes
                .iter()
                .any(|s| s.matches(window, control, context))
    }

    pub fn snapshot(&self) -> TranslatePauseSnapshot {
        TranslatePauseSnapshot {
            session_paused: self.session_paused,
            muted_dialog_count: self.muted_scopes.len(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PauseOption {
    ThisDialog,
    UntilRestart,
    Permanent,
}

type EnabledChange = Arc<dyn Fn(bool) + Send + Sync>;
type ModeChange = Arc<dyn Fn(TranslateEnterMode) + Send + Sync>;
type ThinkChange = Arc<dyn Fn(bool) + Send + Sync>;
type PinChange = Arc<dyn Fn(Option<(i32, i32)>) + Send + Sync>;
const MIN_CARD_WIDTH: i32 = 280;
const MAX_CARD_WIDTH: i32 = 520;
const MIN_CARD_HEIGHT: i32 = 38;
const MAX_CARD_HEIGHT: i32 = 148;
const PAD_X: i32 = 12;
const PAD_Y: i32 = 9;
const STATUS_DOT: i32 = 7;
const STATUS_W: i32 = 12;
const STATUS_GAP: i32 = 8;
const DIVIDER_GAP: i32 = 10;
const ICON_SIZE: i32 = 24;
const ICON_GAP: i32 = 4;
const PRIMARY_GAP: i32 = 6;
const TOOL_COUNT: usize = 6;
const POD_MARGIN: i32 = 4;
const POD_PAD: i32 = 3;
const ACTION_ROW_HEIGHT: i32 = 38;
const SCROLLBAR_W: i32 = 6;
const FADE_H: i32 = 14;
const BODY_FLAGS: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_WORDBREAK.0 | DT_EDITCONTROL.0);
const CLASS: PCWSTR = w!("TyperiaryTranslateBar");
const TOOLTIP_CLASS: PCWSTR = w!("TyperiaryTranslateTooltip");
const MENU_CLASS: PCWSTR = w!("TyperiaryTranslateMenu");
// winuser.h defines this message; windows-rs exports it under UI::Controls.
const WM_MOUSELEAVE: u32 = 0x02a3;
const TICK: u32 = 33;
const WM_DRAFT_CHANGED: u32 = WM_APP + 1;
const WM_THEME_REFRESH: u32 = WM_APP + 2;
const TOOLTIP_DELAY: Duration = Duration::from_millis(250);

pub struct TranslateCoordinator {
    shared: Arc<Shared>,
    window: usize,
    hud: Option<JoinHandle<()>>,
    workers: Vec<JoinHandle<()>>,
}

struct Shared {
    pause: Arc<Mutex<TranslatePauseState>>,
    config: Arc<Mutex<GuiConfig>>,
    commit_tx: Sender<NewCommit>,
    deduper: Arc<Mutex<RecentRimeDeduper>>,
    sources: RimeContextSources,
    blocked_processes: Vec<String>,
    adapters_path: Option<PathBuf>,
    theme_data_dir: Mutex<Option<PathBuf>>,
    privacy_locked: Arc<AtomicBool>,
    state: Mutex<State>,
    wake: Condvar,
    actions: Sender<Action>,
    stopped: AtomicBool,
    injecting: AtomicBool,
    reset_composer: Mutex<Option<(RimeContext, Option<usize>)>>,
}

#[derive(Default)]
struct State {
    generation: u64,
    draft: Option<Draft>,
    temporary_position: Option<(i32, i32)>,
    active_request: Option<Arc<DraftRequest>>,
    cache: TranslationCache,
    was_privacy_locked: bool,
    composing: bool,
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
    uia_control: Option<u64>,
    dialog_title: Option<String>,
    context: RimeContext,
    original: String,
    scope: TranslateScopeKind,
    full_original: Option<String>,
    multiline: bool,
    copied_feedback_until: Option<Instant>,
    settings: Settings,
    created_at: Instant,
    // None requests an immediate translation after a language, model or thinking-mode change.
    edited_at: Option<Instant>,
    status: Translation,
    pending_auto_send: Option<u64>,
    sending: Option<SendKind>,
    send_error: Option<String>,
    closed: bool,
}

impl Draft {
    fn full_original(&self) -> Option<&str> {
        self.full_original
            .as_deref()
            .filter(|text| is_translatable_uia_buffer(text))
    }

    fn can_send_full(&self) -> bool {
        self.scope != TranslateScopeKind::ReadOnlySelection && self.full_original().is_some()
    }

    fn can_intercept_enter(&self) -> bool {
        self.scope == TranslateScopeKind::EditableCurrentLine && self.can_send_full()
    }

    fn main_button(&self) -> Button {
        if !self.can_send_full() {
            Button::Copy
        } else if self.scope == TranslateScopeKind::EditableSelection {
            if self
                .full_original()
                .is_some_and(|full| full.trim() != self.original.trim())
            {
                Button::SendSelection
            } else {
                Button::Send
            }
        } else {
            Button::Send
        }
    }

    fn scope_label(&self) -> &'static str {
        match self.scope {
            TranslateScopeKind::ReadOnlySelection => "划词",
            TranslateScopeKind::EditableSelection => "选区",
            TranslateScopeKind::EditableCurrentLine if self.multiline => "当前行",
            TranslateScopeKind::EditableCurrentLine => "",
        }
    }

    fn cached_full(&self, cache: &TranslationCache, config: &GuiConfig) -> Option<String> {
        let (tags, start) = translation_provider_tags(config);
        let tags = &tags[start..];
        resolve_cached_full_translation(cache, self.settings.language, tags, self.full_original()?)
    }

    fn cached_preview(&self, cache: &TranslationCache, config: &GuiConfig) -> bool {
        let (tags, start) = translation_provider_tags(config);
        let tags = &tags[start..];
        cache.contains(self.settings.language, tags, &self.original)
    }

    fn send_kind(&self, button: Button, mode: TranslateEnterMode) -> Option<SendKind> {
        if self.sending.is_some() {
            return None;
        }
        let ready = self.status.sendable_text().is_some();
        match button {
            Button::Copy if self.main_button() == Button::Copy && ready => Some(SendKind::Copy),
            Button::SendAll if self.main_button() == Button::SendSelection => Some(SendKind::All),
            Button::SendSelection | Button::Send
                if button == self.main_button()
                    && self.scope == TranslateScopeKind::EditableSelection
                    && self.can_send_full()
                    && ready =>
            {
                Some(SendKind::Selection)
            }
            Button::Send if self.can_intercept_enter() && self.multiline && ready => {
                Some(SendKind::All)
            }
            Button::Send if self.can_intercept_enter() && !self.multiline => match mode {
                TranslateEnterMode::Translation => Some(SendKind::Original),
                TranslateEnterMode::Original if ready => Some(SendKind::Translation),
                TranslateEnterMode::Original => None,
            },
            _ => None,
        }
    }
}

fn translation_provider_tags(config: &GuiConfig) -> ([u64; 2], usize) {
    (
        [provider_tag(config, true), provider_tag(config, false)],
        usize::from(!config.translate.think),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Settings {
    language: TranslateTarget,
    base_provider: u64,
    think: bool,
    think_delay_ms: u64,
    debounce_ms: u64,
}

impl Settings {
    fn read(config: &GuiConfig) -> Self {
        Self {
            language: config.translate.target,
            base_provider: provider_tag(config, false),
            think: config.translate.think,
            think_delay_ms: config.translate.think_delay_ms,
            debounce_ms: config.translate.debounce_ms,
        }
    }

    fn same_base(self, other: Self) -> bool {
        self.language == other.language && self.base_provider == other.base_provider
    }
}

#[derive(Clone)]
enum RefinePhase {
    Waiting,
    Thinking,
    Streaming(String),
}

#[derive(Clone)]
enum Translation {
    Debouncing,
    Thinking,
    Translating(String),
    Refining { base: String, phase: RefinePhase },
    Ready(String),
    Failed(String),
}

impl Translation {
    fn sendable_text(&self) -> Option<&str> {
        match self {
            Self::Ready(text) | Self::Refining { base: text, .. } => Some(text),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SendKind {
    Original,
    Translation,
    Automatic,
    Selection,
    All,
    Copy,
}

impl SendKind {
    fn records_commit(self) -> bool {
        !matches!(self, Self::Selection | Self::Copy)
    }

    fn paste_keys(self) -> &'static [(VIRTUAL_KEY, bool, u64)] {
        match self {
            Self::Selection => &[(VK_V, true, 90)],
            Self::All | Self::Automatic | Self::Translation => {
                &[(VK_A, true, 35), (VK_V, true, 90), (VK_RETURN, false, 60)]
            }
            Self::Original | Self::Copy => &[],
        }
    }
}

enum Action {
    Send(u64, SendKind),
    ModeChanged(TranslateEnterMode),
    ThinkChanged(bool),
    EnabledChanged(bool),
    PinChanged(Option<(i32, i32)>),
    Stop,
}

impl TranslateCoordinator {
    pub fn set_theme_data_dir(&self, data_dir: PathBuf) {
        *self.shared.theme_data_dir.lock().unwrap() = Some(data_dir);
        self.refresh_theme();
    }

    pub fn refresh_theme(&self) {
        if self.window != 0 {
            let _ = unsafe {
                PostMessageW(
                    Some(hwnd(self.window)),
                    WM_THEME_REFRESH,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
        }
    }

    fn refresh_hud(&self) {
        if self.window != 0 {
            let _ = unsafe {
                PostMessageW(
                    Some(hwnd(self.window)),
                    WM_DRAFT_CHANGED,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
        }
    }

    pub fn new(
        config: Arc<Mutex<GuiConfig>>,
        pause: Arc<Mutex<TranslatePauseState>>,
        commit_tx: Sender<NewCommit>,
        deduper: Arc<Mutex<RecentRimeDeduper>>,
        sources: RimeContextSources,
        on_enter_mode_change: Option<ModeChange>,
        on_think_change: Option<ThinkChange>,
        on_pin_change: Option<PinChange>,
        on_enabled_change: Option<EnabledChange>,
    ) -> Result<Self> {
        let (blocked_processes, adapters_path) = {
            let cfg = config.lock().unwrap();
            (
                cfg.blocked_processes.clone(),
                cfg.adapters_path.as_ref().map(PathBuf::from),
            )
        };
        Self::start_with_adapters(
            config,
            pause,
            commit_tx,
            deduper,
            sources,
            blocked_processes,
            adapters_path,
            None,
            on_enter_mode_change,
            on_think_change,
            on_pin_change,
            on_enabled_change,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_with_adapters(
        config: Arc<Mutex<GuiConfig>>,
        pause: Arc<Mutex<TranslatePauseState>>,
        commit_tx: Sender<NewCommit>,
        deduper: Arc<Mutex<RecentRimeDeduper>>,
        sources: RimeContextSources,
        blocked_processes: Vec<String>,
        adapters_path: Option<PathBuf>,
        privacy_locked: Option<Arc<AtomicBool>>,
        on_enter_mode_change: Option<ModeChange>,
        on_think_change: Option<ThinkChange>,
        on_pin_change: Option<PinChange>,
        on_enabled_change: Option<EnabledChange>,
    ) -> Result<Self> {
        let privacy_locked = privacy_locked.unwrap_or_else(|| {
            Arc::new(AtomicBool::new(config.lock().unwrap().privacy_lock.enabled))
        });
        let (actions, receive) = mpsc::channel();
        let shared = Arc::new(Shared {
            pause,
            config,
            commit_tx,
            deduper,
            sources,
            blocked_processes,
            adapters_path,
            theme_data_dir: Mutex::new(None),
            privacy_locked,
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
            actions,
            stopped: AtomicBool::new(false),
            injecting: AtomicBool::new(false),
            reset_composer: Mutex::default(),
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
                        on_think_change,
                        on_pin_change,
                        on_enabled_change,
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

    pub fn set_privacy_locked(&self, locked: bool) {
        let prev = self.shared.privacy_locked.swap(locked, Ordering::AcqRel);
        if locked && !prev {
            let mut state = self.shared.state.lock().unwrap();
            state.cache.clear();
            state.was_privacy_locked = true;
            self.shared.wake.notify_one();
        }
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

    #[cfg(test)]
    fn set_draft(
        &mut self,
        target: FocusTarget,
        context: RimeContext,
        payload: &TranslatePayload,
        config: &GuiConfig,
    ) {
        self.set_draft_with_scope(target, None, None, context, payload, config);
    }

    fn set_draft_with_scope(
        &mut self,
        target: FocusTarget,
        uia_control: Option<u64>,
        dialog_title: Option<String>,
        context: RimeContext,
        payload: &TranslatePayload,
        config: &GuiConfig,
    ) {
        self.cancel_request();
        self.generation += 1;
        let mut restore_cached = false;
        let (session, closed) = match &self.draft {
            Some(previous)
                if previous.target.same_focus(target)
                    && previous.context.same_scope(&context)
                    && (previous.uia_control.is_none()
                        || uia_control.is_none()
                        || previous.uia_control == uia_control)
                    && (previous.dialog_title.is_none()
                        || dialog_title.is_none()
                        || previous.dialog_title == dialog_title) =>
            {
                restore_cached = previous.scope == TranslateScopeKind::EditableSelection
                    && payload.kind == TranslateScopeKind::EditableCurrentLine;
                (previous.session, previous.closed)
            }
            _ => {
                self.temporary_position = None;
                (self.generation, false)
            }
        };
        let status = if restore_cached {
            let (tags, start) = translation_provider_tags(config);
            match resolve_cached_full_translation(
                &self.cache,
                config.translate.target,
                &tags[start..],
                &payload.text,
            ) {
                Some(translated) if is_pure_digits(&translated) => {
                    self.clear_draft();
                    return;
                }
                Some(translated) => Translation::Ready(translated),
                None => Translation::Debouncing,
            }
        } else {
            Translation::Debouncing
        };
        let now = Instant::now();
        self.draft = Some(Draft {
            session,
            generation: self.generation,
            target,
            uia_control,
            dialog_title,
            context,
            original: payload.text.clone(),
            scope: payload.kind,
            full_original: payload.full_text.clone(),
            multiline: payload.multiline,
            copied_feedback_until: None,
            settings: Settings::read(config),
            created_at: now,
            edited_at: Some(now),
            status,
            pending_auto_send: None,
            sending: None,
            send_error: None,
            closed,
        });
    }

    fn sync_cache_policy(&mut self, translate_enabled: bool, privacy_locked: bool) {
        if !translate_enabled || (privacy_locked && !self.was_privacy_locked) {
            self.cache.clear();
        }
        self.was_privacy_locked = privacy_locked;
    }

    fn set_composing(&mut self, composing: bool) -> bool {
        if self.composing == composing {
            return false;
        }
        self.composing = composing;
        let Some(draft) = &mut self.draft else {
            return true;
        };
        if composing {
            if draft.pending_auto_send.is_none() && draft.sending.is_none() {
                match &mut draft.status {
                    Translation::Thinking | Translation::Translating(_) => {
                        draft.status = Translation::Debouncing;
                        self.cancel_request();
                    }
                    Translation::Refining {
                        base,
                        phase: RefinePhase::Thinking | RefinePhase::Streaming(_),
                    } => {
                        let base = std::mem::take(base);
                        draft.status = Translation::Refining {
                            base,
                            phase: RefinePhase::Waiting,
                        };
                        self.cancel_request();
                    }
                    _ => {}
                }
            }
        } else if matches!(
            draft.status,
            Translation::Debouncing
                | Translation::Refining {
                    phase: RefinePhase::Waiting,
                    ..
                }
        ) {
            draft.edited_at = Some(Instant::now());
        }
        true
    }

    #[cfg(test)]
    fn refresh(&mut self, config: &GuiConfig) -> bool {
        let was_locked = self.was_privacy_locked;
        self.refresh_with_lock(config, was_locked)
    }

    fn refresh_with_lock(&mut self, config: &GuiConfig, privacy_locked: bool) -> bool {
        self.sync_cache_policy(config.translate.enabled, privacy_locked);
        let Some(draft) = &mut self.draft else {
            return false;
        };
        if !config.translate.enabled
            || !should_translate_for_target(&draft.original, config.translate.target)
            || draft.status.sendable_text().is_some_and(is_pure_digits)
        {
            self.clear_draft();
            return true;
        }
        if config.translate.pinned_position.is_some() {
            self.temporary_position = None;
        }
        // Once input has started, let the same generation finish its clipboard transaction.
        if draft.sending.is_some() {
            return false;
        }
        let settings = Settings::read(config);
        let settings_changed = settings != draft.settings;
        let same_base = settings.same_base(draft.settings);
        let retranslate = !same_base || settings.think != draft.settings.think;
        if retranslate {
            self.generation += 1;
            draft.generation = self.generation;
            draft.edited_at = None;
            draft.status = match (&mut draft.status, same_base, settings.think) {
                (Translation::Ready(base), true, true)
                    if local_translation_model(config).is_some() =>
                {
                    Translation::Refining {
                        base: std::mem::take(base),
                        phase: RefinePhase::Waiting,
                    }
                }
                (Translation::Refining { base, .. }, true, false) => {
                    Translation::Ready(std::mem::take(base))
                }
                _ => Translation::Debouncing,
            };
            draft.pending_auto_send = None;
            draft.send_error = None;
        }
        draft.settings = settings;
        if config.translate.enter_mode != TranslateEnterMode::Translation {
            draft.pending_auto_send = None;
        }
        if retranslate {
            self.cancel_request();
        }
        settings_changed
    }
}

impl Shared {
    fn refresh_settings(&self, state: &mut State, config: &GuiConfig) {
        if state.refresh_with_lock(config, self.privacy_locked.load(Ordering::Acquire)) {
            self.wake.notify_one();
        }
    }

    fn clear(&self) {
        self.state.lock().unwrap().clear_draft();
        self.wake.notify_one();
    }

    fn queue_send(&self, state: &mut State, kind: SendKind) {
        let Some(draft) = state.draft.as_mut() else {
            return;
        };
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
        if draft.sending.is_some() {
            match &mut draft.status {
                Translation::Refining { base, .. } => {
                    draft.status = Translation::Ready(std::mem::take(base))
                }
                Translation::Thinking | Translation::Translating(_) => {
                    draft.status = Translation::Debouncing
                }
                _ => {}
            }
            state.cancel_request();
            self.wake.notify_one();
        }
    }

    #[cfg(test)]
    fn alternate(&self, generation: u64, shown_mode: TranslateEnterMode) {
        self.press_send(generation, Button::Send, shown_mode);
    }

    fn press_send(&self, generation: u64, button: Button, shown_mode: TranslateEnterMode) {
        let config = self.config.lock().unwrap();
        if config.translate.enter_mode != shown_mode {
            return;
        }
        let mut state = self.state.lock().unwrap();
        self.refresh_settings(&mut state, &config);
        let Some(draft) = state
            .draft
            .as_mut()
            .filter(|d| d.generation == generation && !d.closed)
        else {
            return;
        };
        if let Some(kind) = draft.send_kind(button, shown_mode) {
            self.queue_send(&mut state, kind);
        }
    }

    fn toggle_mode(&self, generation: u64) {
        let mut config = self.config.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        self.refresh_settings(&mut state, &config);
        let Some(draft) = state.draft.as_mut().filter(|d| {
            d.generation == generation && !d.closed && d.sending.is_none() && d.can_send_full()
        }) else {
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

    fn toggle_think(&self, generation: u64) {
        let mut config = self.config.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        self.refresh_settings(&mut state, &config);
        if local_translation_model(&config).is_some()
            && state
                .draft
                .as_ref()
                .is_some_and(|draft| draft.generation == generation && !draft.closed)
        {
            let next = !config.translate.think;
            config.translate.think = next;
            self.refresh_settings(&mut state, &config);
            let _ = self.actions.send(Action::ThinkChanged(next));
        }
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
            .is_some_and(|d| {
                d.session == drag.session
                    && !d.closed
                    && self.draft_focus_valid(d, Instant::now())
            })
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

    fn pause_translation(&self, generation: u64, option: PauseOption) {
        let mut config = self.config.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        let Some(draft) = state
            .draft
            .as_ref()
            .filter(|d| d.generation == generation && !d.closed)
        else {
            return;
        };
        match option {
            PauseOption::ThisDialog => {
                self.pause.lock().unwrap().mute_scope(TranslatePauseScope {
                    window_id: draft.target.window.0,
                    process_id: draft.target.window.1,
                    control_id: draft.target.control,
                    peer_name: draft.context.peer_name.clone(),
                    app: draft.context.app.clone(),
                });
            }
            PauseOption::UntilRestart => self.pause.lock().unwrap().pause_session(),
            PauseOption::Permanent => {
                config.translate.enabled = false;
                state.cache.clear();
                let _ = self.actions.send(Action::EnabledChanged(false));
            }
        }
        state.clear_draft();
        self.wake.notify_one();
    }

    fn is_paused(&self, target: FocusTarget, context: &RimeContext) -> bool {
        self.pause
            .lock()
            .unwrap()
            .is_paused_for(target.window, target.control, context)
    }

    fn dismiss(&self, generation: u64) {
        let mut state = self.state.lock().unwrap();
        if let Some(draft) = state.draft.as_mut().filter(|d| d.generation == generation) {
            draft.closed = true;
            draft.pending_auto_send = None;
            if matches!(
                draft.status,
                Translation::Thinking | Translation::Translating(_) | Translation::Refining { .. }
            ) {
                draft.status = Translation::Debouncing;
            }
            state.temporary_position = None;
            state.cancel_request();
            self.wake.notify_one();
        }
    }
}

impl RimeTranslateBridge for TranslateCoordinator {
    fn is_injecting(&self) -> bool {
        self.shared.injecting.load(Ordering::Acquire)
    }

    fn take_draft_reset(&self) -> Option<(RimeContext, Option<usize>)> {
        self.shared.reset_composer.lock().unwrap().take()
    }

    fn set_composing(&self, composing: bool) {
        let mut state = self.shared.state.lock().unwrap();
        if state.set_composing(composing) {
            self.shared.wake.notify_one();
            drop(state);
            self.refresh_hud();
        }
    }

    fn on_clear(&self) {
        self.shared.clear();
        self.refresh_hud();
    }

    fn on_draft_changed(
        &self,
        window: WindowKey,
        context: &RimeContext,
        payload: &TranslatePayload,
        anchor: Option<AnchorRect>,
    ) {
        let config = self.shared.config.lock().unwrap();
        let mut state = self.shared.state.lock().unwrap();
        state.sync_cache_policy(
            config.translate.enabled,
            self.shared.privacy_locked.load(Ordering::Acquire),
        );
        let now = Instant::now();
        let target = FocusTarget::capture(window, anchor);
        let focus = (target.control != 0).then_some(target.control);
        let uia_control = self.shared.sources.focused_control(window, focus, now);
        let dialog_title = if context.peer_name.is_none() {
            self.shared.sources.dialog_title(window, now)
        } else {
            None
        };
        if config.translate.enabled
            && should_translate_for_target(&payload.text, config.translate.target)
            && payload
                .full_text
                .as_deref()
                .is_none_or(|t| t.chars().any(crate::rime::effective_char))
            && !self.shared.is_paused(target, context)
        {
            state.set_draft_with_scope(
                target,
                uia_control,
                dialog_title,
                context.clone(),
                payload,
                &config,
            );
        } else {
            state.clear_draft();
        }
        self.shared.wake.notify_one();
        self.refresh_hud();
    }

    fn update_anchor(&self, window: WindowKey, context: &RimeContext, anchor: Option<AnchorRect>) {
        let target = FocusTarget::capture(window, anchor);
        if let Some(draft) = self
            .shared
            .state
            .lock()
            .unwrap()
            .draft
            .as_mut()
            .filter(|draft| draft.target.same_focus(target) && draft.context.same_scope(context))
        {
            draft.target.anchor = anchor;
        }
    }

    fn should_intercept_enter(
        &self,
        window: WindowKey,
        context: &RimeContext,
        draft: &str,
    ) -> bool {
        let config = self.shared.config.lock().unwrap();
        if self
            .shared
            .is_paused(FocusTarget::capture(window, None), context)
        {
            self.shared.clear();
            self.refresh_hud();
            return false;
        }
        let now = Instant::now();
        let state = self.shared.state.lock().unwrap();
        config.translate.enabled
            && config.translate.enter_mode == TranslateEnterMode::Translation
            && foreground_window() == window
            && state.draft.as_ref().is_some_and(|current| {
                current.can_intercept_enter()
                    && should_translate_for_target(&current.original, config.translate.target)
                    && !current.status.sendable_text().is_some_and(is_pure_digits)
                    && current.full_original().is_some_and(|full| {
                        full == draft.replace("\r\n", "\n").replace('\r', "\n")
                    })
                    && self.shared.draft_focus_valid(current, now)
                    && self
                        .shared
                        .draft_still_nonempty(current, state.composing, now)
                    && current.target.window == window
                    && current.context.same_scope(context)
            })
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
        let now = Instant::now();
        let target = FocusTarget::capture(window, anchor);
        if !is_translatable_uia_buffer(&original)
            || !should_translate_for_target(&original, config.translate.target)
            || self.shared.is_paused(target, &context)
        {
            state.clear_draft();
            self.shared.wake.notify_one();
            self.refresh_hud();
            return;
        }
        if !config.translate.enabled
            || config.translate.enter_mode != TranslateEnterMode::Translation
        {
            return;
        }
        self.shared.refresh_settings(&mut state, &config);
        let Some(draft) = state.draft.as_mut().filter(|draft| {
            draft.can_intercept_enter()
                && draft
                    .full_original()
                    .is_some_and(|full| full == original.replace("\r\n", "\n").replace('\r', "\n"))
                && draft.target.window == window
                && draft.context.same_scope(&context)
                && draft.target.same_focus(target)
                && self.shared.draft_focus_valid(draft, now)
                && draft.sending.is_none()
        }) else {
            return;
        };
        draft.closed = false;
        draft.send_error = None;
        if draft.status.sendable_text().is_some() {
            self.shared.queue_send(&mut state, SendKind::Automatic);
        } else {
            if matches!(draft.status, Translation::Failed(_)) {
                draft.edited_at = Some(Instant::now());
                draft.status = Translation::Debouncing;
            }
            draft.pending_auto_send = Some(draft.generation);
            self.shared.wake.notify_one();
        }
    }
}

fn translation_loop(shared: &Arc<Shared>) {
    loop {
        let mut config = shared.config.lock().unwrap();
        let mut state = shared.state.lock().unwrap();
        if shared.stopped.load(Ordering::Acquire) {
            return;
        }
        state.refresh_with_lock(&config, shared.privacy_locked.load(Ordering::Acquire));
        let composing = state.composing;
        let work = state
            .draft
            .as_ref()
            .filter(|draft| {
                !draft.closed
                    && draft.sending.is_none()
                    && (!composing || draft.pending_auto_send.is_some())
            })
            .and_then(|draft| {
                let delay = match draft.status {
                    Translation::Debouncing => draft.settings.debounce_ms,
                    Translation::Refining {
                        phase: RefinePhase::Waiting,
                        ..
                    } => draft.settings.think_delay_ms,
                    _ => return None,
                };
                Some((draft, delay))
            });
        let Some((draft, delay)) = work else {
            drop(config);
            drop(shared.wake.wait(state).unwrap());
            continue;
        };
        let fast_cached = matches!(draft.status, Translation::Debouncing)
            && draft.edited_at.is_some()
            && draft.cached_preview(&state.cache, &config);
        if let Some(edited_at) = draft.edited_at
            && !fast_cached
            && let wait = Duration::from_millis(delay).saturating_sub(edited_at.elapsed())
            && !wait.is_zero()
        {
            drop(config);
            drop(shared.wake.wait_timeout(state, wait).unwrap());
            continue;
        }
        if draft.pending_auto_send.is_none() && (composing || weasel_candidate_visible()) {
            drop(config);
            drop(
                shared
                    .wake
                    .wait_timeout(state, Duration::from_millis(80))
                    .unwrap(),
            );
            continue;
        }
        let now = Instant::now();
        if !shared.draft_focus_valid(draft, now)
            || !shared.draft_still_nonempty(draft, composing, now)
        {
            state.clear_draft();
            continue;
        }
        let generation = draft.generation;
        let original = draft.original.clone();
        let language = draft.settings.language;
        let refine_draft = match &draft.status {
            Translation::Refining { base, .. } => Some(base.clone()),
            _ => None,
        };
        let refining = refine_draft.is_some();
        let can_refine = draft.settings.think && local_translation_model(&config).is_some();
        let edited = draft.edited_at.is_some();
        let fast_tag = draft.settings.base_provider;
        let refined = if can_refine && (refining || edited) {
            state
                .cache
                .get(language, provider_tag(&config, true), &original)
                .map(str::to_owned)
        } else {
            None
        };
        let refine_after_fast = can_refine && !refining && refined.is_none();
        let cached = refined.or_else(|| {
            if !refining && edited {
                state
                    .cache
                    .get(language, fast_tag, &original)
                    .map(str::to_owned)
            } else {
                None
            }
        });
        let result = if let Some(translated) = cached {
            Ok(translated)
        } else {
            state.draft.as_mut().unwrap().status = if refining {
                state.draft.as_mut().unwrap().status.clone()
            } else {
                Translation::Translating(String::new())
            };
            let tag = if refining {
                provider_tag(&config, true)
            } else {
                fast_tag
            };
            let mut request_config = config.clone();
            request_config.translate.think = refining;
            let (request, receive) = DraftRequest::new(&request_config);
            state.active_request = Some(Arc::clone(&request));
            drop(state);
            drop(config);
            let worker_shared = Arc::downgrade(shared);
            let source = original.clone();
            let worker = thread::Builder::new()
                .name("RIME translation stream".into())
                .spawn(move || {
                    let result = translate_with_agent_draft(
                        &request.agent,
                        &request_config,
                        &source,
                        refine_draft.as_deref(),
                        |partial| {
                            let Some(shared) = worker_shared.upgrade() else {
                                return StreamControl::Cancel;
                            };
                            shared.show_partial(generation, &request, partial)
                        },
                    );
                    let _ = request.finished.send(result);
                });
            let result = match worker {
                Ok(_) => receive.recv().unwrap_or(Err(StreamError::Cancelled)),
                Err(error) => Err(StreamError::Failed(error.into())),
            };
            config = shared.config.lock().unwrap();
            state = shared.state.lock().unwrap();
            state.refresh_with_lock(&config, shared.privacy_locked.load(Ordering::Acquire));
            if state.active_request.take().is_none() {
                continue;
            }
            match result {
                Ok(res) => {
                    if config.translate.enabled {
                        state
                            .cache
                            .insert(language, tag, original, res.translated.clone());
                    }
                    Ok(res.translated)
                }
                Err(StreamError::Cancelled) => continue,
                Err(StreamError::Failed(error)) => Err(error),
            }
        };

        let now = Instant::now();
        let composing = state.composing;
        let Some(draft) = state
            .draft
            .as_ref()
            .filter(|d| d.generation == generation && !d.closed)
        else {
            continue;
        };
        if shared.stopped.load(Ordering::Acquire) {
            return;
        }
        if !shared.draft_focus_valid(draft, now)
            || !shared.draft_still_nonempty(draft, composing, now)
        {
            state.clear_draft();
            continue;
        }
        if let Ok(translated) = &result
            && is_pure_digits(translated)
        {
            state.clear_draft();
            continue;
        }
        let draft = state.draft.as_mut().unwrap();
        draft.status = match result {
            Ok(base)
                if refine_after_fast
                    && draft.pending_auto_send.is_none()
                    && draft.sending.is_none() =>
            {
                Translation::Refining {
                    base,
                    phase: RefinePhase::Waiting,
                }
            }
            Ok(translated) => Translation::Ready(translated),
            Err(error) => {
                if let Translation::Refining { base, .. } = &mut draft.status {
                    Translation::Ready(std::mem::take(base))
                } else {
                    draft.pending_auto_send = None;
                    Translation::Failed(error.to_string())
                }
            }
        };
        if draft.pending_auto_send == Some(generation)
            && config.translate.enter_mode == TranslateEnterMode::Translation
        {
            shared.queue_send(&mut state, SendKind::Automatic);
        }
    }
}

fn action_loop(
    shared: &Shared,
    owner: usize,
    actions: Receiver<Action>,
    notify: Option<ModeChange>,
    on_think_change: Option<ThinkChange>,
    on_pin_change: Option<PinChange>,
    on_enabled_change: Option<EnabledChange>,
) {
    let apartment = Apartment::enter().ok();
    let inspector = apartment.as_ref().and_then(|_| {
        ForegroundInspector::with_adapters(
            shared.adapters_path.as_deref(),
            &shared.blocked_processes,
        )
        .ok()
    });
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
            Action::EnabledChanged(enabled) => {
                if let Some(notify) = &on_enabled_change {
                    notify(enabled);
                }
            }
            Action::ThinkChanged(enabled) => {
                if let Some(notify) = &on_think_change {
                    notify(enabled);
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
    let settings = Settings::read(&config);
    let permitted = match kind {
        SendKind::Copy => draft.main_button() == Button::Copy,
        SendKind::Selection => {
            draft.scope == TranslateScopeKind::EditableSelection && draft.can_send_full()
        }
        SendKind::All => draft.can_send_full(),
        SendKind::Original => {
            draft.can_intercept_enter() && mode == TranslateEnterMode::Translation
        }
        SendKind::Translation => {
            draft.can_intercept_enter() && mode == TranslateEnterMode::Original
        }
        SendKind::Automatic => {
            draft.can_intercept_enter() && mode == TranslateEnterMode::Translation
        }
    };
    if !permitted
        || !config.translate.enabled
        || !draft.settings.same_base(settings)
        || draft.settings.think != settings.think
        || !shared.draft_focus_valid(draft, Instant::now())
    {
        draft.sending = None;
        shared.wake.notify_one();
        return;
    }
    let draft = draft.clone();
    let preview = draft.status.sendable_text();
    let translate_full = kind == SendKind::All
        || matches!(kind, SendKind::Translation | SendKind::Automatic)
            && draft.full_original() != Some(draft.original.as_str());
    let cached = translate_full
        .then(|| draft.cached_full(&state.cache, &config))
        .flatten();
    let config_for_send = config.clone();
    drop(state);
    drop(config);

    let still_current = || {
        let config = shared.config.lock().unwrap();
        let state = shared.state.lock().unwrap();
        ensure!(
            !shared.stopped.load(Ordering::Acquire)
                && config.translate.enabled
                && config.translate.enter_mode == mode
                && Settings::read(&config) == settings
                && state
                    .draft
                    .as_ref()
                    .is_some_and(|d| d.generation == generation && d.sending == Some(kind))
                && shared.draft_focus_valid(&draft, Instant::now())
                && !shared
                    .sources
                    .privacy_denied(draft.target.window, Instant::now())
                && !shared.is_paused(draft.target, &draft.context)
                && shared
                    .sources
                    .peer_name(draft.target.window, Instant::now())
                    .is_none_or(|peer| draft.context.peer_name.as_deref() == Some(peer.as_str())),
            "输入焦点已改变"
        );
        Ok(())
    };
    let mut pasted = false;
    let mut injecting = false;
    let whole_send = kind.records_commit();
    let original = draft.full_original().unwrap_or(&draft.original);
    let mut translated = None;
    let result = (|| {
        still_current()?;
        let inspector = inspector.context("无法确认当前输入焦点")?;
        ensure!(
            inspector
                .inspect(draft.target.window)
                .ok()
                .flatten()
                .is_some(),
            "无法确认当前输入焦点"
        );
        if kind == SendKind::Copy {
            let mut data = ClipboardData::unicode(preview.context("译文尚未就绪")?)?;
            let _open = OpenClipboardGuard::open(owner, Duration::from_millis(100))?;
            still_current()?;
            unsafe { EmptyClipboard()? };
            return data.transfer();
        }

        if translate_full && cached.is_none() {
            inspector.validate_send(draft.target.window, None, Some(original))?;
            still_current()?;
        }
        if kind != SendKind::Original {
            translated = Some(if translate_full {
                resolve_send_translation(cached, &config_for_send, original, |output| {
                    still_current()?;
                    shared.state.lock().unwrap().cache.insert(
                        settings.language,
                        provider_tag(&config_for_send, settings.think),
                        original.to_owned(),
                        output.to_owned(),
                    );
                    Ok(())
                })?
            } else {
                preview.context("译文尚未就绪")?.to_owned()
            });
        }
        wait_for_keys()?;
        still_current()?;
        let validate_input = || {
            inspector.validate_send(
                draft.target.window,
                (kind == SendKind::Selection).then_some(draft.original.as_str()),
                whole_send.then_some(original),
            )?;
            still_current()
        };
        validate_input()?;
        shared.injecting.store(true, Ordering::Release);
        shared.sources.set_injecting(true);
        injecting = true;
        let now = Instant::now();
        if whole_send {
            let mut deduper = shared.deduper.lock().unwrap();
            deduper.record(&draft.context.app, original, now);
            if let Some(translated) = &translated {
                deduper.record_clear(&draft.context.app, now);
                deduper.record(&draft.context.app, translated, now);
            }
        }
        if let Some(text) = &translated {
            paste_translation(
                owner,
                text,
                kind,
                &validate_input,
                &still_current,
                &mut pasted,
            )
        } else {
            keystroke(VK_RETURN, false)
        }
    })();

    let mut state = shared.state.lock().unwrap();
    if whole_send && (result.is_ok() || pasted) {
        *shared.reset_composer.lock().unwrap() = Some((
            draft.context.clone(),
            Some(draft.target.control).filter(|&control| control != 0),
        ));
    }
    if whole_send && result.is_ok() {
        let text = translated.map_or_else(
            || original.to_owned(),
            |text| format!("{original}\n[译文] {text}"),
        );
        let context = draft.context;
        let _ = shared.commit_tx.send(NewCommit {
            timestamp_ms: unix_time_ms(),
            dwell_ms: shared.sources.record_commit_dwell(
                draft.target.window,
                context.peer_name.as_deref(),
                Instant::now(),
            ),
            app: context.app,
            window_title: context.window_title,
            peer_name: context.peer_name,
            session_id: next_session_id(),
            origin: "RimeIme".into(),
            reason: "EnterCommit".into(),
            text,
        });
    }
    if let Some(current) = state.draft.as_mut().filter(|d| d.generation == generation) {
        match result {
            Ok(()) if kind == SendKind::Copy => {
                current.sending = None;
                current.copied_feedback_until = Some(Instant::now() + Duration::from_secs(1));
            }
            Ok(()) => state.clear_draft(),
            Err(_) if pasted => state.clear_draft(),
            Err(error) => {
                current.sending = None;
                current.send_error = Some(error.to_string());
            }
        }
    }
    drop(state);
    shared.wake.notify_one();
    if injecting {
        thread::sleep(Duration::from_millis(120));
        shared.sources.set_injecting(false);
        shared.injecting.store(false, Ordering::Release);
    }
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
            && (self.window.0 == 0 || !unsafe { IsIconic(hwnd(self.window.0 as usize)) }.as_bool())
            && Self::capture(self.window, None).control == self.control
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

fn resolve_send_translation(
    cached: Option<String>,
    config: &GuiConfig,
    original: &str,
    store: impl FnOnce(&str) -> Result<()>,
) -> Result<String> {
    if let Some(cached) = cached {
        return Ok(cached);
    }
    let translated = crate::translate::translate_text(config, original)?;
    store(&translated)?;
    Ok(translated)
}

fn paste_translation(
    owner: HWND,
    text: &str,
    kind: SendKind,
    validate_input: &impl Fn() -> Result<()>,
    check_focus: &impl Fn() -> Result<()>,
    pasted: &mut bool,
) -> Result<()> {
    let mut clipboard = ClipboardSwap::new(owner);
    let result = (|| {
        clipboard.stage(text)?;
        validate_input()?;
        for &(key, ctrl, delay) in kind.paste_keys() {
            check_focus()?;
            ensure!(clipboard.owns(), "剪贴板已被其他应用更新");
            if key == VK_V {
                *pasted = true;
            }
            keystroke(key, ctrl)?;
            thread::sleep(Duration::from_millis(delay));
        }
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
        let mut exclude_monitor =
            ClipboardData::dword(w!("ExcludeClipboardContentFromMonitorProcessing"), 0)?;
        let mut exclude_history = ClipboardData::dword(w!("CanIncludeInClipboardHistory"), 0)?;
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
        replacement.transfer().context("无法写入剪贴板")?;
        exclude_monitor.transfer().context("无法写入剪贴板")?;
        exclude_history.transfer().context("无法写入剪贴板")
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

pub(crate) struct OpenClipboardGuard;

impl OpenClipboardGuard {
    pub(crate) fn open(owner: HWND, timeout: Duration) -> Result<Self> {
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

    fn dword(format_name: PCWSTR, value: u32) -> Result<Self> {
        let format = unsafe { RegisterClipboardFormatW(format_name) };
        ensure!(format != 0, "无法注册剪贴板隐私标记");
        let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, size_of::<u32>()) }?;
        let data = Self {
            format,
            handle: HANDLE(memory.0),
            kind: ClipboardHandle::Global,
        };
        let dest = unsafe { GlobalLock(memory) }.cast::<u32>();
        ensure!(!dest.is_null(), "无法分配剪贴板隐私标记");
        unsafe { *dest = value };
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
    Thinking,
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
    mode: TranslateEnterMode,
    think_supported: bool,
    think_enabled: bool,
    send_enabled: bool,
    main_button: Button,
    full_cached: bool,
    sending: bool,
    scope_label: &'static str,
    selection: bool,
    multiline: bool,
    pinned_position: Option<(i32, i32)>,
    temporary_position: Option<(i32, i32)>,
}

impl View {
    fn display_text(&self) -> &str {
        if self.status_label == "已复制" {
            return &self.status_label;
        }
        self.layout_text()
    }

    fn layout_text(&self) -> &str {
        match self.status_kind {
            StatusKind::Thinking if self.body.is_empty() => "思考中…",
            StatusKind::Loading if self.body.is_empty() => "翻译中…",
            StatusKind::Sending => &self.status_label,
            _ => &self.body,
        }
    }

    fn footer_label(&self) -> String {
        if self.status_kind == StatusKind::Ready && self.status_label == "就绪" {
            if self.scope_label.is_empty() {
                self.direction.clone()
            } else {
                format!("{} · {}", self.scope_label, self.direction)
            }
        } else if self.scope_label.is_empty() {
            self.status_label.clone()
        } else {
            format!("{} · {}", self.scope_label, self.status_label)
        }
    }

    fn split_send(&self) -> bool {
        self.main_button == Button::SendSelection
    }

    fn buttons(&self) -> impl Iterator<Item = Button> {
        BUTTONS
            .into_iter()
            .map(|button| {
                if button == Button::Send {
                    self.main_button
                } else {
                    button
                }
            })
            .chain(self.split_send().then_some(Button::SendAll))
    }

    fn button_enabled(&self, button: Button) -> bool {
        match button {
            Button::Think => self.think_supported,
            Button::Send | Button::SendSelection | Button::Copy => self.send_enabled,
            Button::SendAll => !self.sending,
            Button::Mode => self.main_button != Button::Copy && !self.sending,
            _ => true,
        }
    }
}

impl Shared {
    fn draft_focus_valid(&self, draft: &Draft, now: Instant) -> bool {
        if !draft.target.has_focus() || self.sources.privacy_denied(draft.target.window, now) {
            return false;
        }
        let focus = (draft.target.control != 0).then_some(draft.target.control);
        let fresh_uia = self.sources.has_fresh_uia(draft.target.window, now);
        if let Some(saved_control) = draft.uia_control {
            let live_control = self
                .sources
                .focused_control(draft.target.window, focus, now);
            if live_control.is_some_and(|c| c != saved_control)
                || (fresh_uia && live_control.is_none())
            {
                return false;
            }
        }
        let live_peer = self.sources.peer_name(draft.target.window, now);
        if let Some(saved_peer) = draft.context.peer_name.as_deref() {
            if live_peer.as_deref().is_some_and(|p| p != saved_peer)
                || (fresh_uia && live_peer.is_none())
            {
                return false;
            }
        } else if live_peer.is_some() {
            return false;
        }
        if draft.context.peer_name.is_none() && live_peer.is_none() {
            let live_title = self.sources.dialog_title(draft.target.window, now);
            if let (Some(saved_title), Some(live_title)) =
                (draft.dialog_title.as_deref(), live_title.as_deref())
                && saved_title != live_title
            {
                return false;
            }
        }
        true
    }

    fn draft_still_nonempty(&self, draft: &Draft, composing: bool, now: Instant) -> bool {
        if composing
            || draft.scope == TranslateScopeKind::ReadOnlySelection
            || self.sources.uia_suppressed(draft.target.window, now)
        {
            return true;
        }
        let focus = (draft.target.control != 0).then_some(draft.target.control);
        !self
            .sources
            .is_editable_empty_since(draft.target.window, focus, draft.created_at, now)
    }

    fn show_partial(
        &self,
        generation: u64,
        request: &Arc<DraftRequest>,
        event: TranslationEvent<'_>,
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
        let now = Instant::now();
        let composing = state.composing;
        let Some(draft) = state
            .draft
            .as_ref()
            .filter(|d| d.generation == generation && !d.closed)
        else {
            return StreamControl::Cancel;
        };
        if !self.draft_focus_valid(draft, now) || !self.draft_still_nonempty(draft, composing, now)
        {
            state.clear_draft();
            return StreamControl::Cancel;
        }
        let draft = state.draft.as_mut().unwrap();
        if let Translation::Refining { phase, .. } = &mut draft.status {
            *phase = match event {
                TranslationEvent::Thinking => RefinePhase::Thinking,
                TranslationEvent::Content(text) => RefinePhase::Streaming(text.to_owned()),
            };
        } else {
            draft.status = match event {
                TranslationEvent::Thinking => Translation::Thinking,
                TranslationEvent::Content(text) => Translation::Translating(text.to_owned()),
            };
        }
        StreamControl::Continue
    }

    fn view(&self) -> Option<View> {
        let config = self.config.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        self.refresh_settings(&mut state, &config);
        let now = Instant::now();
        let composing = state.composing;
        let draft = state.draft.as_ref()?;
        if self.is_paused(draft.target, &draft.context)
            || !self.draft_focus_valid(draft, now)
            || !self.draft_still_nonempty(draft, composing, now)
        {
            state.clear_draft();
            self.wake.notify_one();
            return None;
        }
        if draft.closed || self.stopped.load(Ordering::Acquire) {
            return None;
        }
        let mut view = View::from_draft(draft, &config, state.temporary_position);
        view.full_cached = view.split_send() && draft.cached_full(&state.cache, &config).is_some();
        Some(view)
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
        let think_supported = local_translation_model(config).is_some();
        let (mut status_kind, mut status_label, mut body) = match &draft.status {
            Translation::Debouncing => (StatusKind::Loading, "翻译中…", ""),
            Translation::Thinking => (StatusKind::Thinking, "思考中…", ""),
            Translation::Translating(text) if text.is_empty() => {
                (StatusKind::Loading, "翻译中…", "")
            }
            Translation::Translating(text) => (StatusKind::Streaming, "翻译中…", text.as_str()),
            Translation::Refining { base, phase } => match phase {
                RefinePhase::Waiting => (StatusKind::Ready, "待精翻", base.as_str()),
                RefinePhase::Thinking => (StatusKind::Thinking, "思考精翻中…", base.as_str()),
                RefinePhase::Streaming(text) => (
                    StatusKind::Streaming,
                    "精翻中…",
                    if text.is_empty() { base } else { text }.as_str(),
                ),
            },
            Translation::Ready(text) => (StatusKind::Ready, "就绪", text.as_str()),
            Translation::Failed(error) => (StatusKind::Failed, "翻译失败", error.as_str()),
        };
        if let Some(error) = &draft.send_error {
            (status_kind, status_label, body) = (StatusKind::Failed, "发送失败", error);
        } else if draft.sending.is_some() {
            status_kind = StatusKind::Sending;
            status_label = if draft.sending == Some(SendKind::Original) {
                "正在发送原文…"
            } else {
                "正在发送译文…"
            };
        }
        if draft
            .copied_feedback_until
            .is_some_and(|until| Instant::now() < until)
        {
            status_label = "已复制";
        }
        let main_button = draft.main_button();
        Self {
            session: draft.session,
            pinned_position: config.translate.pinned_position,
            temporary_position,
            generation: draft.generation,
            target: draft.target,
            status_kind,
            status_label: if draft.pending_auto_send.is_some() {
                format!("{status_label} · 待发送")
            } else {
                status_label.to_owned()
            },
            direction: direction.to_owned(),
            body: body.to_owned(),
            mode,
            think_supported,
            think_enabled: think_supported && config.translate.think,
            send_enabled: draft.send_kind(main_button, mode).is_some(),
            main_button,
            full_cached: false,
            sending: draft.sending.is_some(),
            scope_label: draft.scope_label(),
            selection: draft.scope == TranslateScopeKind::EditableSelection,
            multiline: draft.multiline,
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
    weasel_anchor: Option<WeaselAnchor>,
    weasel_hwnd: Option<HWND>,
    primary_extra_dip: Option<i32>,
    primary_resize: Option<(Instant, i32)>,
    view: Option<View>,
    rect: Option<RECT>,
    dpi: u32,
    pressed: Option<(u64, Button, TranslateEnterMode)>,
    menu: Option<PauseMenu>,
}

struct Hud {
    shared: Arc<Shared>,
    panel: RefCell<Panel>,
    palette: std::cell::Cell<ThemePalette>,
    native_border: std::cell::Cell<bool>,
    tooltip_native_border: std::cell::Cell<bool>,
    tooltip: std::cell::Cell<HWND>,
    menu_window: std::cell::Cell<HWND>,
    menu_native_border: std::cell::Cell<bool>,
    tip: RefCell<Option<Tip>>,
}

fn hud_loop(shared: Arc<Shared>, ready: SyncSender<Result<usize>>) {
    let _ = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let hud = Hud::new(shared);
    let run = || -> Result<()> {
        let instance = HINSTANCE(unsafe { GetModuleHandleW(PCWSTR::null())? }.0);
        let bar_class = WindowClass::register(instance, CLASS, Some(window_proc))?;
        let tip_class = WindowClass::register(instance, TOOLTIP_CLASS, Some(tooltip_proc))?;
        let menu_class = WindowClass::register(instance, MENU_CLASS, Some(menu_proc))?;
        let window = bar_class.create(&hud, WS_EX_LAYERED)?;
        let menu = menu_class.create(&hud, WINDOW_EX_STYLE(0))?;
        hud.menu_window.set(menu.0);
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
        WM_CREATE | WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_THEMECHANGED | WM_THEME_REFRESH => {
            let palette = ThemePalette::for_shared(&hud.shared);
            hud.palette.set(palette);
            hud.native_border.set(false);
            hud.repaint_bar(window);
            let menu = hud.menu_window.get();
            if !menu.is_invalid() {
                hud.menu_native_border
                    .set(prefer_rounded_corners(menu, palette.border));
                let _ = unsafe { InvalidateRect(Some(menu), None, false) };
            }
            let tooltip = hud.tooltip.get();
            if !tooltip.is_invalid() {
                hud.tooltip_native_border
                    .set(prefer_rounded_corners(tooltip, palette.border));
                let _ = unsafe { InvalidateRect(Some(tooltip), None, false) };
            }
            LRESULT(0)
        }
        WM_TIMER | WM_DRAFT_CHANGED => {
            hud.update(window);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _ = unsafe { BeginPaint(window, &mut ps) };
            let _ = unsafe { EndPaint(window, &ps) };
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            hud.clear_hover(window);
            let point = message_point(lp);
            if hud.panel.borrow().hover_at(point) != Some(HoverTarget::Button(Button::Pause)) {
                hud.hide_menu();
            }
            let mut panel = hud.panel.borrow_mut();
            panel.pressed = panel.press_at(point);
            if !panel.start_scroll_drag(point)
                && !matches!(panel.hover_at(point), Some(HoverTarget::Button(_)))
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
            hud.repaint_bar(window);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let point = message_point(lp);
            track_mouse_leave(window);
            hud.drag_to(window, point);
            if hud.panel.borrow_mut().drag_scroll_to(point.y) {
                hud.repaint_bar(window);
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
            hud.hide_menu();
            hud.clear_hover(window);
            if hud.panel.borrow_mut().wheel(((wp.0 >> 16) as i16) as i32) {
                hud.repaint_bar(window);
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            hud.end_drag();
            let mut panel = hud.panel.borrow_mut();
            panel.pressed = None;
            panel.scroll_drag = None;
            drop(panel);
            hud.repaint_bar(window);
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
                    Button::Think => hud.shared.toggle_think(generation),
                    Button::Mode => hud.shared.toggle_mode(generation),
                    Button::Pin => {
                        if let Some(position) = position {
                            hud.shared.toggle_pin(generation, position);
                        }
                    }
                    Button::Pause => hud.toggle_menu(window),
                    Button::Close => hud.shared.dismiss(generation),
                    Button::Send | Button::SendSelection | Button::SendAll | Button::Copy => {
                        hud.shared.press_send(generation, button, mode);
                    }
                }
            }
            hud.update(window);
            hud.hover_at(window, message_point(lp));
            hud.repaint_bar(window);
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

fn track_mouse_leave(window: HWND) {
    let _ = unsafe {
        TrackMouseEvent(&mut TRACKMOUSEEVENT {
            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: window,
            ..Default::default()
        })
    };
}

fn message_point(lp: LPARAM) -> POINT {
    POINT {
        x: i32::from(lp.0 as i16),
        y: i32::from((lp.0 >> 16) as i16),
    }
}

impl Hud {
    fn new(shared: Arc<Shared>) -> Self {
        let initial_palette = ThemePalette::for_shared(&shared);
        Self {
            shared,
            panel: Default::default(),
            palette: std::cell::Cell::new(initial_palette),
            native_border: Default::default(),
            tooltip_native_border: Default::default(),
            tooltip: Default::default(),
            menu_window: Default::default(),
            menu_native_border: Default::default(),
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
        if current != moved && position_window(window, moved, weasel, false).is_ok() {
            self.panel.borrow_mut().rect = Some(moved);
        }
    }

    fn end_drag(&self) {
        let mut panel = self.panel.borrow_mut();
        if let Some(drag) = panel.drag.take() {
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
        }
        let old_work = panel.work;
        let old_primary_width = panel.primary_extra_dip;
        let Some((bounds, dpi, weasel)) = place_window(window, &view, &mut panel) else {
            drop(panel);
            self.hide(window);
            return;
        };
        let moved = panel.rect != Some(bounds);
        let show = panel.rect.is_none();
        let reorder = weasel.is_some() && panel.weasel_hwnd != weasel;
        let primary_changed = old_primary_width != panel.primary_extra_dip
            || panel
                .view
                .as_ref()
                .is_some_and(|old| old.main_button != view.main_button);
        let repaint =
            panel.view.as_ref() != Some(&view) || primary_changed || moved || panel.dpi != dpi;
        let close_menu = panel
            .menu
            .is_some_and(|menu| menu.generation != view.generation);
        let reposition_menu = panel.menu.is_some()
            && (moved || panel.dpi != dpi || old_work != panel.work || panel.weasel_hwnd != weasel);
        panel.sync_scroll(view.generation);
        panel.view = Some(view);
        panel.rect = Some(bounds);
        panel.weasel_hwnd = weasel;
        panel.dpi = dpi;
        let capture = panel.interacting();
        drop(panel);
        if close_menu {
            self.hide_menu();
        }
        if !capture {
            release_capture(window);
        }
        if repaint {
            self.repaint_bar(window);
        }
        if (moved || reorder) && position_window(window, bounds, weasel, show).is_err() {
            self.hide(window);
            return;
        }
        if reposition_menu && !close_menu {
            self.show_menu(window);
        }
        if (moved || primary_changed) && self.panel.borrow().hovered.is_some() {
            let mut cursor = POINT::default();
            if unsafe { GetCursorPos(&mut cursor) }.is_ok()
                && unsafe { ScreenToClient(window, &mut cursor) }.as_bool()
            {
                self.hover_at(window, cursor);
            }
        }
        self.update_tooltip();
    }

    fn repaint_bar(&self, window: HWND) {
        let panel = self.panel.borrow();
        let (Some(bounds), Some(layout)) = (panel.rect, panel.layout()) else {
            return;
        };
        let (w, h) = (layout.bounds.right, layout.bounds.bottom);
        let screen = unsafe { GetDC(None) };
        if screen.is_invalid() {
            return;
        }
        if let Some(mut surface) = DibSurface::compatible(screen, w, h) {
            panel.paint(&mut surface, &layout, self.palette.get(), self.native_border.get());
            let _ = unsafe { GdiFlush() };
            surface.commit_layered(
                window,
                POINT {
                    x: bounds.left,
                    y: bounds.top,
                },
            );
        }
        unsafe { ReleaseDC(None, screen) };
    }

    fn hide(&self, window: HWND) {
        if self.reset_panel(window) || unsafe { IsWindowVisible(window) }.as_bool() {
            let _ = unsafe { ShowWindow(window, SW_HIDE) };
        }
    }

    fn reset_panel(&self, window: HWND) -> bool {
        self.hide_menu();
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
            panel.hover_since = target
                .filter(|t| *t != HoverTarget::Scrollbar)
                .map(|_| Instant::now());
            drop(panel);
            self.repaint_bar(window);
            self.hide_tooltip();
        }
    }

    fn clear_hover(&self, window: HWND) {
        let mut panel = self.panel.borrow_mut();
        panel.hover_since = None;
        if panel.hovered.take().is_some() {
            drop(panel);
            self.repaint_bar(window);
        } else {
            drop(panel);
        }
        self.hide_tooltip();
    }

    fn toggle_menu(&self, bar: HWND) {
        if self.panel.borrow().menu.is_some() {
            self.hide_menu();
        } else {
            self.show_menu(bar);
        }
    }

    fn show_menu(&self, bar: HWND) {
        let window = self.menu_window.get();
        let mut panel = self.panel.borrow_mut();
        let Some(menu) = PauseMenu::at_button(bar, &panel) else {
            return;
        };
        let bounds = menu.bounds;
        let weasel = panel.weasel_hwnd;
        panel.menu = Some(menu);
        drop(panel);
        self.hide_tooltip();
        if position_window(window, bounds, weasel, true).is_err() {
            self.hide_menu();
        } else {
            let _ = unsafe { InvalidateRect(Some(window), None, false) };
            self.repaint_bar(bar);
        }
    }

    fn hide_menu(&self) {
        let menu = self.panel.borrow_mut().menu.take();
        if let Some(menu) = menu {
            let _ = unsafe { ShowWindow(self.menu_window.get(), SW_HIDE) };
            self.repaint_bar(menu.bar);
        }
    }

    fn hover_menu(&self, window: HWND, point: Option<POINT>) {
        if let Some(menu) = &mut self.panel.borrow_mut().menu {
            let hovered = point.and_then(|p| menu.hit(p));
            if menu.hovered != hovered {
                menu.hovered = hovered;
                let _ = unsafe { InvalidateRect(Some(window), None, false) };
            }
        }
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
        if panel.interacting() || panel.menu.is_some() {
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
        let pad_x = scaled(8, dpi);
        let pad_y = scaled(5, dpi);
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
            let mut extent = rect(0, 0, (work.right - work.left - 2 * pad_x).max(1), 0);
            draw_text(dc, &text, &mut extent, DT_WORDBREAK | DT_CALCRECT);
            drop(font);
            unsafe { ReleaseDC(Some(window), dc) };
            (extent.right + 2 * pad_x, extent.bottom + 2 * pad_y)
        };
        let gap = scaled(4, dpi);
        let above = bar.top - gap - size.1;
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
        if position_window(window, bounds, weasel, true).is_err() {
            self.hide_tooltip();
        } else {
            let _ = unsafe { InvalidateRect(Some(window), None, false) };
        }
    }
}

// Optional Windows 11 decoration. Older DWM versions may reject the attribute.
fn prefer_rounded_corners(window: HWND, border: COLORREF) -> bool {
    use windows::{
        Win32::{
            Foundation::FreeLibrary,
            System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
        },
        core::s,
    };
    unsafe {
        let Ok(dwm) = LoadLibraryExW(w!("dwmapi.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) else {
            return false;
        };
        let applied = GetProcAddress(dwm, s!("DwmSetWindowAttribute")).is_some_and(|proc| {
            type SetAttribute = unsafe extern "system" fn(HWND, u32, *const u32, u32) -> i32;
            let set: SetAttribute = std::mem::transmute(proc);
            const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
            const DWMWA_BORDER_COLOR: u32 = 34;
            const DWMWCP_ROUND: u32 = 2;
            set(
                window,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &DWMWCP_ROUND,
                size_of::<u32>() as u32,
            );
            set(
                window,
                DWMWA_BORDER_COLOR,
                &border.0,
                size_of::<u32>() as u32,
            ) >= 0
        });
        let _ = FreeLibrary(dwm);
        applied
    }
}

fn position_window(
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
        WM_CREATE | WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_THEMECHANGED => {
            if let Some(hud) = unsafe { hud.as_ref() } {
                let palette = ThemePalette::for_shared(&hud.shared);
                hud.palette.set(palette);
                hud.tooltip_native_border
                    .set(prefer_rounded_corners(window, palette.border));
                let _ = unsafe { InvalidateRect(Some(window), None, false) };
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = unsafe { BeginPaint(window, &mut ps) };
            if let Some(hud) = unsafe { hud.as_ref() }
                && let Some(tip) = hud.tip.borrow().as_ref()
            {
                let mut area = RECT::default();
                let _ = unsafe { GetClientRect(window, &mut area) };
                let palette = hud.palette.get();
                fill(dc, area, palette.surface, false);
                if palette.high_contrast || !hud.tooltip_native_border.get() {
                    fill(dc, area, palette.border, true);
                }
                let pad_x = scaled(8, tip.dpi);
                let pad_y = scaled(5, tip.dpi);
                let _font = Font::select(dc, scaled(12, tip.dpi));
                unsafe {
                    SetBkMode(dc, TRANSPARENT);
                    SetTextColor(dc, palette.text_primary);
                }
                let mut body = rect(pad_x, pad_y, area.right - pad_x, area.bottom - pad_y);
                draw_text(dc, &tip.text, &mut body, DT_WORDBREAK);
            }
            let _ = unsafe { EndPaint(window, &ps) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, msg, wp, lp) },
    }
}

const MENU_ITEMS: [(PauseOption, &str); 3] = [
    (PauseOption::ThisDialog, "当前对话框暂停翻译"),
    (PauseOption::UntilRestart, "暂停至下次重新打开"),
    (PauseOption::Permanent, "永久停用实时翻译"),
];
const MENU_PAD: i32 = 10;
const MENU_ROW: i32 = 30;

#[derive(Clone, Copy)]
struct PauseMenu {
    bar: HWND,
    generation: u64,
    bounds: RECT,
    dpi: u32,
    hovered: Option<PauseOption>,
}

impl PauseMenu {
    fn at_button(bar: HWND, panel: &Panel) -> Option<Self> {
        let generation = panel.view.as_ref()?.generation;
        let card = panel.rect?;
        let button = panel.layout()?.pause;
        let dpi = panel.dpi;
        let width = scaled(166, dpi);
        let height = 2 * scaled(MENU_PAD, dpi) + MENU_ITEMS.len() as i32 * scaled(MENU_ROW, dpi);
        let above = card.top - height;
        let y = if above >= panel.work.top {
            above
        } else {
            card.bottom
        };
        let bounds = clamp_position(
            (card.left + button.right - width, y),
            (width, height),
            panel.work,
        );
        Some(Self {
            bar,
            generation,
            bounds,
            dpi,
            hovered: None,
        })
    }

    fn rows(&self) -> impl Iterator<Item = (PauseOption, &'static str, RECT)> + '_ {
        let pad = scaled(MENU_PAD, self.dpi);
        let height = scaled(MENU_ROW, self.dpi);
        let right = self.bounds.right - self.bounds.left - pad;
        MENU_ITEMS
            .into_iter()
            .enumerate()
            .map(move |(i, (option, label))| {
                let top = pad + i as i32 * height;
                (option, label, rect(pad, top, right, top + height))
            })
    }

    fn hit(&self, point: POINT) -> Option<PauseOption> {
        self.rows()
            .find(|(_, _, row)| unsafe { PtInRect(row, point) }.as_bool())
            .map(|(option, _, _)| option)
    }

    fn paint(&self, surface: &mut DibSurface, palette: ThemePalette, native_border: bool) {
        let area = rect(0, 0, surface.width, surface.height);
        surface.pixels_mut().fill(bgra(palette.surface));
        if palette.high_contrast || !native_border {
            surface.aa_round_rect(area, scaled(8, self.dpi) as f32, None, Some(palette.border));
        }
        let _font = Font::select(surface.dc, scaled(13, self.dpi));
        unsafe { SetBkMode(surface.dc, TRANSPARENT) };
        for (option, label, mut row) in self.rows() {
            let mut fg = palette.text_primary;
            if self.hovered == Some(option) {
                let bg = if option == PauseOption::Permanent {
                    fg = palette.close_hover_fg;
                    palette.close_hover_bg
                } else {
                    fg = palette.active_tint_fg;
                    palette.active_tint_bg
                };
                surface.aa_round_rect(row, scaled(5, self.dpi) as f32, Some(bg), None);
            }
            unsafe { SetTextColor(surface.dc, fg) };
            row.left += scaled(MENU_PAD, self.dpi);
            draw_text(
                surface.dc,
                label,
                &mut row,
                DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
            );
        }
    }
}

unsafe extern "system" fn menu_proc(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some(hud) = (unsafe { window_hud(window, msg, lp).as_ref() }) else {
        return unsafe { DefWindowProcW(window, msg, wp, lp) };
    };
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => LRESULT(HTCLIENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_CREATE | WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_THEMECHANGED => {
            let palette = ThemePalette::for_shared(&hud.shared);
            hud.palette.set(palette);
            hud.menu_native_border
                .set(prefer_rounded_corners(window, palette.border));
            let _ = unsafe { InvalidateRect(Some(window), None, false) };
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = unsafe { BeginPaint(window, &mut ps) };
            if let Some(menu) = hud.panel.borrow().menu {
                let w = menu.bounds.right - menu.bounds.left;
                let h = menu.bounds.bottom - menu.bounds.top;
                if let Some(mut surface) = DibSurface::compatible(dc, w, h) {
                    menu.paint(
                        &mut surface,
                        hud.palette.get(),
                        hud.menu_native_border.get(),
                    );
                    let _ = unsafe { BitBlt(dc, 0, 0, w, h, Some(surface.dc), 0, 0, SRCCOPY) };
                }
            }
            let _ = unsafe { EndPaint(window, &ps) };
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            track_mouse_leave(window);
            hud.hover_menu(window, Some(message_point(lp)));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            hud.hover_menu(window, None);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            hud.hide_menu();
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let menu = hud.panel.borrow().menu;
            if let Some(menu) = menu
                && let Some(option) = menu.hit(message_point(lp))
            {
                hud.shared.pause_translation(menu.generation, option);
                hud.hide_menu();
                hud.update(menu.bar);
            }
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
    input: Option<RECT>,
    work: RECT,
    size: (i32, i32),
    gap: i32,
    bottom_inset: i32,
) -> RECT {
    let (width, height) = size;
    let position = if let Some(input) = input {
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

fn virtual_screen_rect() -> RECT {
    let (left, top, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    if width > 0 && height > 0 {
        RECT {
            left,
            top,
            right: left + width,
            bottom: top + height,
        }
    } else {
        RECT {
            left: -32_768,
            top: -32_768,
            right: 32_768,
            bottom: 32_768,
        }
    }
}

pub(crate) fn weasel_candidate_visible() -> bool {
    weasel_candidate_windows(virtual_screen_rect())
        .into_iter()
        .any(|w| w.rect.right - w.rect.left >= 80 && w.rect.bottom - w.rect.top >= 28)
}

struct WeaselAnchor {
    session: u64,
    target_window: WindowKey,
    rect: RECT,
    live: bool,
    seen_at: Instant,
}

fn observe_weasel(
    windows: &[WeaselWindow],
    anchor: &mut Option<WeaselAnchor>,
    session: u64,
    target_window: WindowKey,
    now: Instant,
) -> Option<HWND> {
    if let Some(primary) = windows.iter().max_by_key(|w| overlap_area(w.rect, w.rect)) {
        *anchor = Some(WeaselAnchor {
            session,
            target_window,
            rect: primary.rect,
            live: true,
            seen_at: now,
        });
        Some(primary.hwnd)
    } else {
        if let Some(last) = anchor.as_mut() {
            if last.session == session && last.target_window == target_window {
                debug_assert!(last.seen_at <= now);
                last.live = false;
            } else {
                *anchor = None;
            }
        }
        None
    }
}

// A line (including a collapsed TextPattern selection) identifies the input monitor.
// A large control may straddle monitors, so its top-left corner is not a caret.
fn precise_input(caret: Option<RECT>, uia: Option<RECT>, dpi: u32) -> Option<RECT> {
    caret.or_else(|| uia.filter(|r| (1..=scaled(64, dpi)).contains(&(r.bottom - r.top))))
}

// UIA supplies a selection rectangle for a caret line when available, otherwise the control bounds.
fn placement_anchor(
    weasel: Option<&WeaselAnchor>,
    caret: Option<RECT>,
    uia: Option<RECT>,
) -> Option<RECT> {
    weasel.map(|w| w.rect).or(caret).or(uia)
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
    let caret =
        gui_thread_info(view.target.window).and_then(|info| caret_rect(info, target, window));
    let precise = if view.selection || view.scope_label == "划词" {
        anchor.or(caret)
    } else {
        precise_input(caret, anchor, unsafe { GetDpiForWindow(window) }.max(96))
    };
    let input_monitor = unsafe {
        if let Some(line) = precise {
            MonitorFromPoint(
                POINT {
                    x: line.left,
                    y: line.top,
                },
                MONITOR_DEFAULTTONEAREST,
            )
        } else {
            MonitorFromRect(&anchor.unwrap_or(target), MONITOR_DEFAULTTONEAREST)
        }
    };
    let input_work = work_area(input_monitor)?;
    let windows = weasel_candidate_windows(input_work);
    let primary = observe_weasel(
        &windows,
        &mut panel.weasel_anchor,
        view.session,
        view.target.window,
        Instant::now(),
    );
    let resized = panel.resize_primary(view, Instant::now());
    let weasel = panel.weasel_anchor.as_ref();
    let input = placement_anchor(weasel, precise, anchor);
    let monitor = unsafe {
        if let Some((x, y)) = fixed {
            MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST)
        } else if let Some(candidate) = weasel {
            MonitorFromRect(&candidate.rect, MONITOR_DEFAULTTONEAREST)
        } else {
            input_monitor
        }
    };
    let work = if monitor == input_monitor {
        input_work
    } else {
        work_area(monitor)?
    };
    let (mut dpi, mut dpi_y) = (96, 96);
    unsafe {
        if MonitorFromWindow(bar, MONITOR_DEFAULTTONEAREST) == monitor {
            dpi = GetDpiForWindow(bar).max(96);
        } else {
            let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
        }
    }
    let text = view.layout_text();
    if resized
        || panel.work != work
        || panel.dpi != dpi
        || panel.view.as_ref().is_none_or(|old| {
            old.layout_text() != text
                || old.footer_label() != view.footer_label()
                || old.main_button != view.main_button
        })
    {
        let dc = unsafe { GetDC(Some(bar)) };
        if dc.is_invalid() {
            return None;
        }
        panel.metrics = measure_card_with_toolbar(
            dc,
            view,
            work.right - work.left,
            work.bottom - work.top,
            dpi,
            panel.toolbar_width(dpi, view.split_send()),
        );
        unsafe { ReleaseDC(Some(bar), dc) };
    }
    panel.work = work;
    let size = (panel.metrics.width, panel.metrics.height);
    let mut obstacles: Vec<_> = windows.iter().map(|w| w.rect).collect();
    if let Some(last) = weasel.filter(|w| !w.live) {
        obstacles.push(last.rect);
    }
    let bounds = if let Some(position) = fixed {
        clamp_position(position, size, work)
    } else {
        let bar = default_placement(target, input, work, size, scaled(8, dpi), scaled(110, dpi));
        avoid_obstacles(bar, &obstacles, caret.or(anchor), work, scaled(8, dpi))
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
    Think,
    Mode,
    Pin,
    Send,
    SendSelection,
    SendAll,
    Copy,
    Pause,
    Close,
}

impl Button {
    fn is_primary(self) -> bool {
        matches!(
            self,
            Self::Send | Self::SendSelection | Self::SendAll | Self::Copy
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoverTarget {
    Status,
    Scrollbar,
    Button(Button),
}

fn tooltip_for(view: &View, target: HoverTarget) -> String {
    let original = view.mode == TranslateEnterMode::Original;
    match target {
        HoverTarget::Scrollbar => return String::new(),
        HoverTarget::Status => {
            let think = if !view.think_supported {
                "仅Ollama"
            } else if view.think_enabled {
                "开"
            } else {
                "关"
            };
            let scope = if view.scope_label.is_empty() {
                String::new()
            } else {
                format!("{} · ", view.scope_label)
            };
            return format!(
                "{scope}{} · {} · 思考：{think}（按住空白处拖动位置）",
                view.status_label, view.direction
            );
        }
        HoverTarget::Button(Button::Think) if !view.think_supported => {
            "思考模式：仅本地 Ollama 可用"
        }
        HoverTarget::Button(Button::Think) if view.think_enabled => "思考模式：开启（点击关闭）",
        HoverTarget::Button(Button::Think) => "思考模式：关闭（点击开启）",
        HoverTarget::Button(Button::Copy) => "复制译文",
        HoverTarget::Button(Button::SendAll) if view.full_cached => {
            "发送全部译文（已就绪，不重翻）"
        }
        HoverTarget::Button(Button::SendAll) => "发送全部译文",
        HoverTarget::Button(Button::SendSelection | Button::Send)
            if view.selection && view.send_enabled =>
        {
            "替换选中内容为译文"
        }
        HoverTarget::Button(Button::SendSelection | Button::Send) if view.selection => {
            "发送选中译文（等待译文就绪）"
        }
        HoverTarget::Button(Button::Send) if view.multiline && view.send_enabled => "发送全部译文",
        HoverTarget::Button(Button::Send) if view.multiline => "发送译文（等待译文就绪）",
        HoverTarget::Button(Button::SendSelection) => "发送选中译文（等待译文就绪）",
        HoverTarget::Button(Button::Mode) if view.main_button == Button::Copy => {
            "当前范围仅支持预览与复制"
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
        HoverTarget::Button(Button::Pause) => "暂停或停用实时翻译（点击选择范围）",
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
    stacked: bool,
    label_width: i32,
}

struct Layout {
    bounds: RECT,
    status: RECT,
    divider: RECT,
    body: RECT,
    scrollbar: Option<RECT>,
    scrollbar_thumb: Option<RECT>,
    toolbar_pod: RECT,
    think: RECT,
    send: RECT,
    send_all: RECT,
    mode: RECT,
    pin: RECT,
    pause: RECT,
    close: RECT,
}

const BUTTONS: [Button; TOOL_COUNT] = [
    Button::Think,
    Button::Mode,
    Button::Pin,
    Button::Send,
    Button::Pause,
    Button::Close,
];

impl Layout {
    fn target_rect(&self, target: HoverTarget) -> RECT {
        match target {
            HoverTarget::Status => self.status,
            HoverTarget::Scrollbar => self.scrollbar_thumb.unwrap_or_default(),
            HoverTarget::Button(Button::Think) => self.think,
            HoverTarget::Button(Button::Send | Button::SendSelection | Button::Copy) => self.send,
            HoverTarget::Button(Button::SendAll) => self.send_all,
            HoverTarget::Button(Button::Mode) => self.mode,
            HoverTarget::Button(Button::Pin) => self.pin,
            HoverTarget::Button(Button::Pause) => self.pause,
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
    fn resize_primary(&mut self, view: &View, now: Instant) -> bool {
        let target = if view.split_send() { ICON_SIZE } else { 0 };
        if self.view.is_none() {
            self.primary_extra_dip = Some(target);
            return true;
        }
        let previous = self.primary_extra_dip.unwrap_or(target);
        if self
            .view
            .as_ref()
            .is_some_and(|old| old.split_send() != view.split_send())
        {
            let mut enabled = BOOL::default();
            let animated = unsafe {
                SystemParametersInfoW(
                    SPI_GETCLIENTAREAANIMATION,
                    0,
                    Some((&raw mut enabled).cast()),
                    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
                )
            }
            .is_ok()
                && enabled.as_bool();
            self.primary_resize = animated.then_some((now, previous));
        }
        let next = if let Some((start, from)) = self.primary_resize {
            let elapsed = now.saturating_duration_since(start).as_millis().min(140) as i32;
            if elapsed == 140 {
                self.primary_resize = None;
            }
            from + (target - from) * elapsed / 140
        } else {
            target
        };
        self.primary_extra_dip = Some(next);
        next != previous
    }

    fn toolbar_width(&self, dpi: u32, split_send: bool) -> i32 {
        let full = toolbar_width(dpi, split_send);
        self.primary_extra_dip
            .map_or(full, |extra| toolbar_width(dpi, false) + scaled(extra, dpi))
    }

    fn press_at(&self, point: POINT) -> Option<(u64, Button, TranslateEnterMode)> {
        let view = self.view.as_ref()?;
        let HoverTarget::Button(button) = self.hover_at(point)? else {
            return None;
        };
        view.button_enabled(button)
            .then_some((view.generation, button, view.mode))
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
        if self.metrics.scrollable {
            (self.metrics.content_height - self.metrics.visible_body_height).max(0)
        } else {
            0
        }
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
        self.wheel_accum += delta * (2 * self.metrics.line_height).max(scaled(28, self.dpi));
        let pixels = self.wheel_accum / WHEEL_DELTA as i32;
        self.wheel_accum %= WHEEL_DELTA as i32;
        self.scroll_by(-pixels)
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
        let split = self.view.as_ref().is_some_and(View::split_send);
        let toolbar_w = self.toolbar_width(self.dpi, split);
        let right_inset = px(POD_MARGIN) + px(POD_PAD);
        let toolbar_left = width - right_inset - toolbar_w;
        let stacked = self.metrics.stacked;
        let row_top = if stacked {
            height - px(ACTION_ROW_HEIGHT)
        } else {
            0
        };
        let pod_margin = px(POD_MARGIN);
        let pod_pad = px(POD_PAD);
        let y = (row_top + height - icon) / 2;
        let mut x = toolbar_left;
        let [think, mode, pin, send, pause, close] = BUTTONS.map(|button| {
            if button != Button::Think {
                x += px(if button == Button::Send {
                    PRIMARY_GAP
                } else {
                    ICON_GAP
                });
            }
            let left = x;
            x += icon;
            if button == Button::Send {
                x += toolbar_w - toolbar_width(self.dpi, false);
            }
            rect(left, y, x, y + icon)
        });
        let toolbar_pod = rect(
            think.left - pod_pad,
            row_top + pod_margin,
            close.right + pod_pad,
            height - pod_margin,
        );
        let (send, send_all) = if split {
            let middle = (send.left + send.right) / 2;
            (
                rect(send.left, send.top, middle, send.bottom),
                rect(middle, send.top, send.right, send.bottom),
            )
        } else {
            (send, RECT::default())
        };
        let status_left = px(PAD_X);
        let status_end = status_left + px(STATUS_W);
        let (status_right, divider, mut body) = if stacked {
            let divider = rect(status_left, row_top - 1, width - px(PAD_X), row_top);
            let end = (status_end + px(STATUS_GAP) + self.metrics.label_width)
                .min(toolbar_pod.left - px(8));
            (
                end,
                divider,
                rect(
                    status_left,
                    px(PAD_Y),
                    divider.right,
                    divider.top - px(PAD_Y),
                ),
            )
        } else {
            let x = toolbar_left - px(DIVIDER_GAP) - 1;
            let top = (height - px(16)) / 2;
            (
                status_end,
                rect(x, top, x + 1, top + px(16)),
                rect(status_end + px(STATUS_GAP), 0, x - px(DIVIDER_GAP), height),
            )
        };
        let status = rect(status_left, y, status_right, y + icon);
        let (scrollbar, scrollbar_thumb) = if self.metrics.scrollable && self.max_scroll() > 0 {
            let right = body.right;
            let track = rect(right - px(SCROLLBAR_W), body.top, right, body.bottom);
            body.right = track.left - px(4);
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
            divider,
            body,
            scrollbar,
            scrollbar_thumb,
            toolbar_pod,
            think,
            send,
            send_all,
            mode,
            pin,
            pause,
            close,
        })
    }

    fn hover_at(&self, point: POINT) -> Option<HoverTarget> {
        let layout = self.layout()?;
        std::iter::once(HoverTarget::Status)
            .chain(self.view.as_ref()?.buttons().map(HoverTarget::Button))
            .chain(layout.scrollbar_thumb.map(|_| HoverTarget::Scrollbar))
            .find(|target| unsafe { PtInRect(&layout.target_rect(*target), point) }.as_bool())
    }

    fn capsule_radius(&self, height: i32) -> f32 {
        if self.metrics.stacked {
            (scaled(19, self.dpi) as f32).min(height as f32 / 2.0)
        } else {
            height as f32 / 2.0
        }
    }

    #[cfg(test)]
    fn paint_buffered(&self, dc: HDC, palette: ThemePalette, native_border: bool) {
        let Some(layout) = self.layout() else { return };
        let (w, h) = (layout.bounds.right, layout.bounds.bottom);
        if let Some(mut surface) = DibSurface::compatible(dc, w, h) {
            self.paint(&mut surface, &layout, palette, native_border);
            let _ = unsafe { BitBlt(dc, 0, 0, w, h, Some(surface.dc), 0, 0, SRCCOPY) };
        }
    }

    fn paint(
        &self,
        surface: &mut DibSurface,
        layout: &Layout,
        palette: ThemePalette,
        _native_border: bool,
    ) {
        let Some(view) = &self.view else { return };
        let px = |v| scaled(v, self.dpi);
        surface.pixels_mut().fill(bgra(palette.surface));
        self.draw_labels(surface.dc, view, layout, palette);
        // GDI can batch text writes and treats the high byte of BI_RGB pixels as reserved.
        let _ = unsafe { GdiFlush() };
        for pixel in surface.pixels_mut() {
            *pixel |= 0xff00_0000;
        }
        if self.metrics.scrollable {
            surface.fade_edges(
                layout.body,
                px(FADE_H),
                self.scroll_y > 0,
                self.scroll_y < self.max_scroll(),
                palette.surface,
            );
        }
        if self.metrics.stacked || palette.high_contrast {
            surface.fill_rect(layout.divider, palette.divider);
        }
        let dot = match view.status_kind {
            StatusKind::Ready => palette.status_ready,
            StatusKind::Failed => palette.status_error,
            StatusKind::Thinking => palette.status_thinking,
            _ => palette.status_loading,
        };
        let center = (
            layout.status.left as f32 + px(STATUS_W) as f32 / 2.0,
            (layout.status.top + layout.status.bottom) as f32 / 2.0,
        );
        let radius = px(STATUS_DOT) as f32 / 2.0;
        if layout.status.right >= layout.status.left + px(STATUS_W) {
            if matches!(view.status_kind, StatusKind::Thinking | StatusKind::Loading) {
                surface.aa_circle(center, radius + px(2) as f32, dot, 0.20);
            }
            surface.aa_circle(center, radius, dot, 1.0);
        }
        if let Some(thumb) = layout.scrollbar_thumb {
            let highlighted =
                self.hovered == Some(HoverTarget::Scrollbar) || self.scroll_drag.is_some();
            let color = if highlighted {
                palette.scroll_thumb_hover
            } else {
                palette.scroll_thumb
            };
            surface.aa_round_rect(
                thumb,
                (thumb.right - thumb.left) as f32 / 2.0,
                Some(color),
                None,
            );
        }
        surface.aa_round_rect(
            layout.toolbar_pod,
            (layout.toolbar_pod.bottom - layout.toolbar_pod.top) as f32 / 2.0,
            Some(palette.pod_bg),
            palette.high_contrast.then_some(palette.border),
        );
        for button in view.buttons() {
            let target = HoverTarget::Button(button);
            paint_button(
                surface,
                layout.target_rect(target),
                view.split_send()
                    .then(|| union_rect(layout.send, layout.send_all)),
                button,
                view,
                palette,
                self.hovered == Some(target),
                self.pressed == Some((view.generation, button, view.mode)),
                self.menu.is_some(),
            );
        }
        let border_px = if palette.high_contrast {
            1.0
        } else {
            (self.dpi as f32 / 96.0).round().max(1.0)
        };
        surface.apply_capsule_mask(
            layout.bounds,
            self.capsule_radius(layout.bounds.bottom),
            border_px,
            palette.border,
        );
    }

    fn draw_labels(&self, dc: HDC, view: &View, layout: &Layout, palette: ThemePalette) {
        unsafe { SetBkMode(dc, TRANSPARENT) };
        if self.metrics.stacked {
            let _font = Font::select(dc, scaled(11, self.dpi));
            let mut label = layout.status;
            label.left += scaled(STATUS_W, self.dpi) + scaled(STATUS_GAP, self.dpi);
            unsafe { SetTextColor(dc, palette.text_muted) };
            if label.right > label.left {
                draw_text(
                    dc,
                    &view.footer_label(),
                    &mut label,
                    DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
                );
            }
        }
        let body = layout.body;
        if body.right <= body.left || body.bottom <= body.top || unsafe { SaveDC(dc) } == 0 {
            return;
        }
        let color = match view.status_kind {
            StatusKind::Failed => palette.status_error,
            StatusKind::Loading | StatusKind::Thinking if view.body.is_empty() => {
                palette.text_muted
            }
            StatusKind::Sending => palette.text_muted,
            _ => palette.text_primary,
        };
        unsafe {
            IntersectClipRect(dc, body.left, body.top, body.right, body.bottom);
            SetTextColor(dc, color);
        }
        {
            let _font = Font::select(dc, scaled(14, self.dpi));
            let mut area = body;
            let flags = if self.metrics.stacked {
                area.top -= self.scroll_y;
                area.bottom = area.top.saturating_add(self.metrics.content_height);
                BODY_FLAGS
            } else {
                DT_SINGLELINE | DT_VCENTER
            };
            draw_text(dc, view.display_text(), &mut area, flags);
        }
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

impl Brush {
    fn select(dc: HDC, color: COLORREF) -> Self {
        Self::new(dc, unsafe { CreateSolidBrush(color) })
    }
}

// A selected top-down DIB. GDI and the software rasterizer share these pixels on the HUD thread.
#[derive(Default)]
struct DibSurface {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u32,
    width: i32,
    height: i32,
}

type PointF = (f32, f32);

impl DibSurface {
    fn compatible(reference: HDC, width: i32, height: i32) -> Option<Self> {
        if width <= 0 || height <= 0 || i64::from(width) * i64::from(height) > isize::MAX as i64 / 4
        {
            return None;
        }
        let mut surface = Self {
            dc: unsafe { CreateCompatibleDC(Some(reference)) },
            width,
            height,
            ..Self::default()
        };
        if surface.dc.is_invalid() {
            return None;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        surface.bitmap =
            unsafe { CreateDIBSection(Some(reference), &info, DIB_RGB_COLORS, &mut bits, None, 0) }
                .ok()?;
        surface.bits = bits.cast();
        surface.previous = unsafe { SelectObject(surface.dc, surface.bitmap.into()) };
        (!surface.bits.is_null() && !surface.previous.is_invalid()).then_some(surface)
    }

    fn pixels_mut(&mut self) -> &mut [u32] {
        // CreateDIBSection owns height tightly packed rows of width BGRA pixels until Drop.
        unsafe {
            std::slice::from_raw_parts_mut(self.bits, self.width as usize * self.height as usize)
        }
    }

    fn clip(&self, area: RECT) -> RECT {
        rect(
            area.left.clamp(0, self.width),
            area.top.clamp(0, self.height),
            area.right.clamp(0, self.width),
            area.bottom.clamp(0, self.height),
        )
    }

    fn fill_rect(&mut self, area: RECT, color: COLORREF) {
        let r = self.clip(area);
        if r.left >= r.right {
            return;
        }
        let stride = self.width as usize;
        let pixels = self.pixels_mut();
        for y in r.top..r.bottom {
            let row = y as usize * stride;
            pixels[row + r.left as usize..row + r.right as usize].fill(bgra(color));
        }
    }

    fn raster(&mut self, area: RECT, color: COLORREF, coverage: impl Fn(f32, f32) -> f32) {
        let r = self.clip(area);
        let stride = self.width as usize;
        let ink = bgra(color);
        let pixels = self.pixels_mut();
        for y in r.top..r.bottom {
            for x in r.left..r.right {
                let a = coverage(x as f32 + 0.5, y as f32 + 0.5).clamp(0.0, 1.0);
                if a > 0.0 {
                    let pixel = &mut pixels[y as usize * stride + x as usize];
                    *pixel = blend(*pixel, ink, a);
                }
            }
        }
    }

    fn aa_circle(&mut self, (cx, cy): PointF, r: f32, color: COLORREF, opacity: f32) {
        self.raster(
            pixel_bounds(cx - r, cy - r, cx + r, cy + r),
            color,
            |x, y| (r + 0.5 - (x - cx).hypot(y - cy)).clamp(0.0, 1.0) * opacity,
        );
    }

    fn aa_circle_ring(&mut self, (cx, cy): PointF, radius: f32, stroke: f32, color: COLORREF) {
        let r = radius + stroke / 2.0;
        self.raster(
            pixel_bounds(cx - r, cy - r, cx + r, cy + r),
            color,
            |x, y| stroke / 2.0 + 0.5 - ((x - cx).hypot(y - cy) - radius).abs(),
        );
    }

    fn aa_round_rect(
        &mut self,
        area: RECT,
        radius: f32,
        fill: Option<COLORREF>,
        stroke: Option<COLORREF>,
    ) {
        self.aa_round_rect_piece(area, area, radius, fill, stroke);
    }

    fn aa_round_rect_piece(
        &mut self,
        area: RECT,
        clip: RECT,
        radius: f32,
        fill: Option<COLORREF>,
        stroke: Option<COLORREF>,
    ) {
        let hw = (area.right - area.left) as f32 / 2.0;
        let hh = (area.bottom - area.top) as f32 / 2.0;
        if hw <= 0.0 || hh <= 0.0 {
            return;
        }
        let r = radius.min(hw).min(hh);
        let distance = |x: f32, y: f32| {
            let dx = (x - (area.left as f32 + hw)).abs() - hw + r;
            let dy = (y - (area.top as f32 + hh)).abs() - hh + r;
            dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - r
        };
        if let Some(fill) = fill {
            self.raster(clip, fill, |x, y| 0.5 - distance(x, y));
        }
        if let Some(stroke) = stroke {
            self.raster(clip, stroke, |x, y| 1.0 - (distance(x, y) + 0.5).abs());
        }
    }

    fn aa_segment(&mut self, a: PointF, b: PointF, stroke: f32, color: COLORREF) {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let radius = stroke / 2.0;
        let bounds = pixel_bounds(
            a.0.min(b.0) - radius,
            a.1.min(b.1) - radius,
            a.0.max(b.0) + radius,
            a.1.max(b.1) + radius,
        );
        let len_sq = (dx * dx + dy * dy).max(f32::EPSILON);
        self.raster(bounds, color, |x, y| {
            let t = (((x - a.0) * dx + (y - a.1) * dy) / len_sq).clamp(0.0, 1.0);
            radius + 0.5 - (x - a.0 - t * dx).hypot(y - a.1 - t * dy)
        });
    }

    fn aa_filled_polygon(&mut self, vertices: &[PointF], color: COLORREF) {
        let Some(&first) = vertices.first() else {
            return;
        };
        let (mut left, mut top) = first;
        let (mut right, mut bottom) = first;
        for &(x, y) in vertices {
            left = left.min(x);
            right = right.max(x);
            top = top.min(y);
            bottom = bottom.max(y);
        }
        self.raster(pixel_bounds(left, top, right, bottom), color, |cx, cy| {
            let mut covered = 0;
            for sy in 0..4 {
                for sx in 0..4 {
                    let x = cx + (sx as f32 - 1.5) * 0.25;
                    let y = cy + (sy as f32 - 1.5) * 0.25;
                    let mut inside = false;
                    let mut a = *vertices.last().unwrap();
                    for &b in vertices {
                        if (a.1 > y) != (b.1 > y) && x < a.0 + (y - a.1) * (b.0 - a.0) / (b.1 - a.1)
                        {
                            inside = !inside;
                        }
                        a = b;
                    }
                    covered += u32::from(inside);
                }
            }
            covered as f32 / 16.0
        });
    }

    fn fade_edges(&mut self, body: RECT, height: i32, top: bool, bottom: bool, color: COLORREF) {
        let h = height.min((body.bottom - body.top) / 2);
        let ink = bgra(color);
        let stride = self.width as usize;
        let r = self.clip(body);
        if r.right <= r.left {
            return;
        }
        let pixels = self.pixels_mut();
        for i in 0..h {
            let alpha = 1.0 - i as f32 / (h - 1).max(1) as f32;
            for (enabled, y) in [(top, body.top + i), (bottom, body.bottom - 1 - i)] {
                if enabled && (r.top..r.bottom).contains(&y) {
                    let row = y as usize * stride;
                    for pixel in &mut pixels[row + r.left as usize..row + r.right as usize] {
                        *pixel = blend(*pixel, ink, alpha);
                    }
                }
            }
        }
    }

    fn apply_capsule_mask(
        &mut self,
        area: RECT,
        radius: f32,
        border_width: f32,
        border: COLORREF,
    ) {
        let hw = (area.right - area.left) as f32 / 2.0;
        let hh = (area.bottom - area.top) as f32 / 2.0;
        if hw <= 0.0 || hh <= 0.0 {
            return;
        }
        let r = radius.min(hw).min(hh);
        let border_ink = bgra(border);
        let stride = self.width as usize;
        let clip = self.clip(area);
        let pixels = self.pixels_mut();
        let cx0 = area.left as f32 + hw;
        let cy0 = area.top as f32 + hh;
        for y in clip.top..clip.bottom {
            let dy = (y as f32 + 0.5 - cy0).abs() - hh + r;
            let row = y as usize * stride;
            for x in clip.left..clip.right {
                let dx = (x as f32 + 0.5 - cx0).abs() - hw + r;
                let dist = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - r;
                let outer = (0.5 - dist).clamp(0.0, 1.0);
                let pixel = &mut pixels[row + x as usize];
                if outer <= 0.0 {
                    *pixel = 0;
                } else {
                    let inner = (0.5 - (dist + border_width)).clamp(0.0, 1.0);
                    let rgb = blend(border_ink, *pixel, inner);
                    *pixel = premultiply(rgb, outer);
                }
            }
        }
    }

    fn commit_layered(&self, window: HWND, origin: POINT) {
        let size = SIZE {
            cx: self.width,
            cy: self.height,
        };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = unsafe {
            UpdateLayeredWindow(
                window,
                None,
                Some(&origin),
                Some(&size),
                Some(self.dc),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
        };
    }
}

fn premultiply(pixel: u32, alpha: f32) -> u32 {
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u32;
    if a == 0 {
        return 0;
    }
    if a == 255 {
        return 0xff00_0000 | (pixel & 0x00ff_ffff);
    }
    let channel = |shift: u32| (((pixel >> shift) & 255) * a + 127) / 255;
    (a << 24) | (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

fn pixel_bounds(left: f32, top: f32, right: f32, bottom: f32) -> RECT {
    rect(
        left.floor() as i32,
        top.floor() as i32,
        right.ceil() as i32,
        bottom.ceil() as i32,
    )
}

fn bgra(color: COLORREF) -> u32 {
    0xff00_0000 | color.0.swap_bytes() >> 8
}

fn blend(pixel: u32, ink: u32, coverage: f32) -> u32 {
    let a = (coverage * 255.0).round() as u32;
    let channel = |shift: u32| {
        let src = (ink >> shift) & 255;
        let dst = (pixel >> shift) & 255;
        ((src * a + dst * (255 - a) + 127) / 255) << shift
    };
    0xff00_0000 | channel(16) | channel(8) | channel(0)
}

impl Drop for DibSurface {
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

const fn rgb(r: u32, g: u32, b: u32) -> COLORREF {
    COLORREF(r | (g << 8) | (b << 16))
}

#[derive(Clone, Copy)]
struct ThemePalette {
    high_contrast: bool,
    surface: COLORREF,
    border: COLORREF,
    divider: COLORREF,
    text_primary: COLORREF,
    text_muted: COLORREF,
    accent: COLORREF,
    accent_hover: COLORREF,
    accent_pressed: COLORREF,
    on_accent: COLORREF,
    pod_bg: COLORREF,
    pod_btn_hover: COLORREF,
    pod_btn_pressed: COLORREF,
    pod_btn_fg: COLORREF,
    pod_btn_hover_fg: COLORREF,
    pod_btn_disabled_text: COLORREF,
    active_tint_bg: COLORREF,
    active_tint_hover: COLORREF,
    active_tint_fg: COLORREF,
    think_on_bg: COLORREF,
    think_on_hover: COLORREF,
    think_on_fg: COLORREF,
    close_hover_bg: COLORREF,
    close_hover_fg: COLORREF,
    scroll_thumb: COLORREF,
    scroll_thumb_hover: COLORREF,
    status_ready: COLORREF,
    status_loading: COLORREF,
    status_thinking: COLORREF,
    status_error: COLORREF,
}

impl ThemePalette {
    #[cfg(test)]
    const LIGHT: Self = Self {
        high_contrast: false,
        surface: rgb(245, 242, 255),
        border: rgb(203, 193, 245),
        divider: rgb(218, 210, 244),
        text_primary: rgb(27, 28, 36),
        text_muted: rgb(88, 79, 126),
        accent: rgb(212, 245, 66),
        accent_hover: rgb(224, 250, 96),
        accent_pressed: rgb(188, 224, 44),
        on_accent: rgb(21, 22, 29),
        pod_bg: rgb(27, 28, 36),
        pod_btn_hover: rgb(45, 47, 64),
        pod_btn_pressed: rgb(62, 64, 88),
        pod_btn_fg: rgb(216, 210, 242),
        pod_btn_hover_fg: rgb(255, 255, 255),
        pod_btn_disabled_text: rgb(144, 140, 168),
        active_tint_bg: rgb(102, 84, 224),
        active_tint_hover: rgb(114, 96, 234),
        active_tint_fg: rgb(255, 255, 255),
        think_on_bg: rgb(212, 245, 66),
        think_on_hover: rgb(224, 250, 96),
        think_on_fg: rgb(21, 22, 29),
        close_hover_bg: rgb(120, 32, 48),
        close_hover_fg: rgb(255, 216, 220),
        scroll_thumb: rgb(176, 166, 216),
        scroll_thumb_hover: rgb(102, 84, 224),
        status_ready: rgb(16, 128, 68),
        status_loading: rgb(96, 76, 220),
        status_thinking: rgb(164, 78, 8),
        status_error: rgb(188, 24, 52),
    };

    #[cfg(test)]
    const DARK: Self = Self {
        high_contrast: false,
        surface: rgb(23, 24, 32),
        border: rgb(70, 63, 112),
        divider: rgb(54, 50, 82),
        text_primary: rgb(245, 243, 255),
        text_muted: rgb(168, 162, 198),
        accent: rgb(212, 245, 66),
        accent_hover: rgb(224, 250, 96),
        accent_pressed: rgb(188, 224, 44),
        on_accent: rgb(21, 22, 29),
        pod_bg: rgb(42, 38, 68),
        pod_btn_hover: rgb(58, 52, 94),
        pod_btn_pressed: rgb(72, 65, 114),
        pod_btn_fg: rgb(220, 214, 248),
        pod_btn_hover_fg: rgb(255, 255, 255),
        pod_btn_disabled_text: rgb(156, 150, 190),
        active_tint_bg: rgb(102, 84, 224),
        active_tint_hover: rgb(114, 96, 234),
        active_tint_fg: rgb(255, 255, 255),
        think_on_bg: rgb(212, 245, 66),
        think_on_hover: rgb(224, 250, 96),
        think_on_fg: rgb(21, 22, 29),
        close_hover_bg: rgb(120, 32, 48),
        close_hover_fg: rgb(255, 216, 220),
        scroll_thumb: rgb(88, 82, 126),
        scroll_thumb_hover: rgb(140, 125, 245),
        status_ready: rgb(212, 245, 66),
        status_loading: rgb(164, 150, 255),
        status_thinking: rgb(252, 218, 86),
        status_error: rgb(255, 118, 134),
    };

    fn high_contrast(
        surface: COLORREF,
        text: COLORREF,
        accent: COLORREF,
        on_accent: COLORREF,
        muted: COLORREF,
    ) -> Self {
        let text = readable_text(text, surface);
        let on_accent = readable_text(on_accent, accent);
        let muted = if contrast(muted, surface) >= 4.5 {
            muted
        } else {
            text
        };
        Self {
            high_contrast: true,
            surface,
            border: text,
            divider: muted,
            text_primary: text,
            text_muted: text,
            accent,
            on_accent,
            accent_hover: accent,
            accent_pressed: accent,
            status_ready: text,
            status_loading: readable_text(accent, surface),
            status_thinking: muted,
            status_error: text,
            pod_bg: surface,
            pod_btn_hover: surface,
            pod_btn_pressed: surface,
            pod_btn_fg: text,
            pod_btn_hover_fg: text,
            pod_btn_disabled_text: muted,
            active_tint_bg: accent,
            active_tint_hover: accent,
            active_tint_fg: on_accent,
            think_on_bg: accent,
            think_on_hover: accent,
            think_on_fg: on_accent,
            close_hover_bg: text,
            close_hover_fg: surface,
            scroll_thumb: muted,
            scroll_thumb_hover: text,
        }
    }

    fn high_contrast_system() -> Option<Self> {
        use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
        let mut hc = HIGHCONTRASTW {
            cbSize: size_of::<HIGHCONTRASTW>() as u32,
            ..Default::default()
        };
        if unsafe {
            SystemParametersInfoW(
                SPI_GETHIGHCONTRAST,
                hc.cbSize,
                Some((&raw mut hc).cast()),
                Default::default(),
            )
        }
        .is_ok()
            && hc.dwFlags.contains(HCF_HIGHCONTRASTON)
        {
            let color = |index| COLORREF(unsafe { GetSysColor(index) });
            return Some(Self::high_contrast(
                color(COLOR_WINDOW),
                color(COLOR_WINDOWTEXT),
                color(COLOR_HIGHLIGHT),
                color(COLOR_HIGHLIGHTTEXT),
                color(COLOR_GRAYTEXT),
            ));
        }
        None
    }

    fn from_hud_rgb(p: &crate::theme::HudRgbPalette) -> Self {
        let c = |[r, g, b]: [u8; 3]| rgb(r.into(), g.into(), b.into());
        Self {
            high_contrast: false,
            surface: c(p.surface),
            border: c(p.border),
            divider: c(p.divider),
            text_primary: c(p.text_primary),
            text_muted: c(p.text_muted),
            accent: c(p.accent),
            accent_hover: c(p.accent_hover),
            accent_pressed: c(p.accent_pressed),
            on_accent: c(p.on_accent),
            pod_bg: c(p.pod_bg),
            pod_btn_hover: c(p.pod_btn_hover),
            pod_btn_pressed: c(p.pod_btn_pressed),
            pod_btn_fg: c(p.pod_btn_fg),
            pod_btn_hover_fg: c(p.pod_btn_hover_fg),
            pod_btn_disabled_text: c(p.pod_btn_disabled_text),
            active_tint_bg: c(p.active_tint_bg),
            active_tint_hover: c(p.active_tint_hover),
            active_tint_fg: c(p.active_tint_fg),
            think_on_bg: c(p.think_on_bg),
            think_on_hover: c(p.think_on_hover),
            think_on_fg: c(p.think_on_fg),
            close_hover_bg: c(p.close_hover_bg),
            close_hover_fg: c(p.close_hover_fg),
            scroll_thumb: c(p.scroll_thumb),
            scroll_thumb_hover: c(p.scroll_thumb_hover),
            status_ready: c(p.status_ready),
            status_loading: c(p.status_loading),
            status_thinking: c(p.status_thinking),
            status_error: c(p.status_error),
        }
    }

    fn for_shared(shared: &Shared) -> Self {
        if let Some(hc) = Self::high_contrast_system() {
            return hc;
        }
        let (theme_id, color_mode) = {
            let cfg = shared.config.lock().unwrap();
            (cfg.ui_theme.clone(), cfg.ui_color_mode)
        };
        let data_dir = shared.theme_data_dir.lock().unwrap().clone();
        let registry = match data_dir.as_deref() {
            Some(dir) => crate::theme::ThemeRegistry::load(dir),
            None => crate::theme::ThemeRegistry::builtins_only(),
        };
        Self::from_hud_rgb(registry.hud_rgb_for(&theme_id, color_mode))
    }
}

fn contrast(a: COLORREF, b: COLORREF) -> f64 {
    let luminance = |color: COLORREF| {
        let channel = |shift: u32| {
            let x = f64::from((color.0 >> shift) & 255) / 255.0;
            if x <= 0.04045 {
                x / 12.92
            } else {
                ((x + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(0) + 0.7152 * channel(8) + 0.0722 * channel(16)
    };
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

fn readable_text(preferred: COLORREF, background: COLORREF) -> COLORREF {
    let black = rgb(0, 0, 0);
    if contrast(preferred, background) >= 4.5 {
        preferred
    } else if contrast(black, background) >= 4.5 {
        black
    } else {
        rgb(255, 255, 255)
    }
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
    surface: &mut DibSurface,
    area: RECT,
    split_bounds: Option<RECT>,
    button: Button,
    view: &View,
    p: ThemePalette,
    hovered: bool,
    pressed: bool,
    menu_open: bool,
) {
    let enabled = view.button_enabled(button);
    let hot = hovered || pressed;
    let active = match button {
        Button::Mode => view.mode == TranslateEnterMode::Translation,
        Button::Pin => view.pinned_position.is_some(),
        Button::Pause => menu_open,
        _ => false,
    };
    let (mut bg, mut fg) = if !enabled {
        (p.pod_bg, p.pod_btn_disabled_text)
    } else if button.is_primary() {
        let bg = if pressed {
            p.accent_pressed
        } else if hovered {
            p.accent_hover
        } else {
            p.accent
        };
        (bg, p.on_accent)
    } else if button == Button::Think && view.think_enabled {
        (
            if hot { p.think_on_hover } else { p.think_on_bg },
            p.think_on_fg,
        )
    } else if active {
        (
            if hot && button != Button::Pause {
                p.active_tint_hover
            } else {
                p.active_tint_bg
            },
            p.active_tint_fg,
        )
    } else if button == Button::Close && hot {
        (p.close_hover_bg, p.close_hover_fg)
    } else {
        let bg = if pressed {
            p.pod_btn_pressed
        } else if hovered {
            p.pod_btn_hover
        } else {
            p.pod_bg
        };
        (bg, if hot { p.pod_btn_hover_fg } else { p.pod_btn_fg })
    };
    if p.high_contrast && enabled && hot && button != Button::Close {
        std::mem::swap(&mut fg, &mut bg);
    }
    let scale = ((area.right - area.left).min(area.bottom - area.top)) as f32 / ICON_SIZE as f32;
    let shape = split_bounds.filter(|_| button.is_primary()).unwrap_or(area);
    let radius = (area.bottom - area.top) as f32 / 2.0;
    if bg != p.pod_bg || p.high_contrast || shape != area {
        surface.aa_round_rect_piece(
            shape,
            area,
            radius,
            Some(bg),
            p.high_contrast.then_some(p.text_primary),
        );
    }
    if button == Button::SendAll {
        surface.fill_rect(
            rect(
                area.left,
                area.top + (4.0 * scale) as i32,
                area.left + 1,
                area.bottom - (4.0 * scale) as i32,
            ),
            if enabled {
                p.on_accent
            } else {
                p.pod_btn_disabled_text
            },
        );
    }
    // Displace only the pressed glyph. The hit target and toolbar stay stationary.
    let dy = if pressed && enabled { scale } else { 0.0 };
    let cx = (area.left + area.right) as f32 / 2.0;
    let cy = (area.top + area.bottom) as f32 / 2.0;
    let pt = |x: f32, y: f32| (cx + (x - 12.0) * scale, cy + (y - 12.0) * scale + dy);
    let stroke = 1.5 * scale;
    let line =
        |s: &mut DibSurface, x1, y1, x2, y2| s.aa_segment(pt(x1, y1), pt(x2, y2), stroke, fg);
    let glyph = if button == Button::Send && view.selection {
        Button::SendSelection
    } else {
        button
    };
    match glyph {
        Button::Think => {
            surface.aa_circle_ring(pt(12.0, 10.5), 3.8 * scale, stroke, fg);
            line(surface, 10.0, 14.0, 10.5, 16.0);
            line(surface, 14.0, 14.0, 13.5, 16.0);
            line(surface, 10.5, 16.0, 13.5, 16.0);
            line(surface, 11.0, 18.5, 13.0, 18.5);
            if !enabled {
                line(surface, 5.5, 18.5, 18.5, 5.5);
            } else if view.think_enabled {
                line(surface, 12.0, 3.0, 12.0, 4.5);
                line(surface, 4.5, 7.0, 6.0, 8.0);
                line(surface, 18.0, 8.0, 19.5, 7.0);
            }
        }
        Button::Mode => {
            line(surface, 18.0, 7.0, 18.0, 13.0);
            line(surface, 18.0, 13.0, 6.0, 13.0);
            line(surface, 6.0, 13.0, 10.0, 9.0);
            line(surface, 6.0, 13.0, 10.0, 17.0);
        }
        Button::Pin => {
            let head = [
                pt(8.5, 5.5),
                pt(15.5, 5.5),
                pt(15.0, 10.0),
                pt(17.0, 13.5),
                pt(7.0, 13.5),
                pt(9.0, 10.0),
            ];
            if active {
                surface.aa_filled_polygon(&head, fg);
            } else {
                for (a, b) in head.iter().zip(head.iter().cycle().skip(1)) {
                    surface.aa_segment(*a, *b, stroke, fg);
                }
            }
            line(surface, 12.0, 13.5, 12.0, 19.0);
        }
        Button::Copy => {
            line(surface, 9.0, 5.0, 18.0, 5.0);
            line(surface, 18.0, 5.0, 18.0, 15.0);
            let edges = [(6.0, 9.0), (14.0, 9.0), (14.0, 19.0), (6.0, 19.0)];
            for (&(x1, y1), &(x2, y2)) in edges.iter().zip(edges.iter().cycle().skip(1)) {
                line(surface, x1, y1, x2, y2);
            }
        }
        Button::SendSelection => {
            line(surface, 8.0, 5.0, 5.0, 5.0);
            line(surface, 5.0, 5.0, 5.0, 19.0);
            line(surface, 5.0, 19.0, 8.0, 19.0);
            line(surface, 18.0, 5.0, 19.0, 5.0);
            line(surface, 19.0, 5.0, 19.0, 19.0);
            line(surface, 19.0, 19.0, 18.0, 19.0);
            line(surface, 8.0, 12.0, 16.0, 12.0);
            line(surface, 13.0, 9.0, 16.0, 12.0);
            line(surface, 13.0, 15.0, 16.0, 12.0);
        }
        Button::Send | Button::SendAll => {
            let plane = [
                pt(4.5, 10.5),
                pt(19.5, 5.0),
                pt(15.0, 19.0),
                pt(11.0, 14.5),
                pt(9.0, 17.0),
                pt(9.0, 13.0),
                pt(15.5, 8.5),
                pt(8.5, 12.0),
            ];
            surface.aa_filled_polygon(&plane, fg);
        }
        Button::Pause => {
            line(surface, 9.0, 6.5, 9.0, 17.5);
            line(surface, 15.0, 6.5, 15.0, 17.5);
        }
        Button::Close => {
            line(surface, 7.5, 7.5, 16.5, 16.5);
            line(surface, 7.5, 16.5, 16.5, 7.5);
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

fn toolbar_width(dpi: u32, split_send: bool) -> i32 {
    (TOOL_COUNT as i32 + i32::from(split_send)) * scaled(ICON_SIZE, dpi)
        + 4 * scaled(ICON_GAP, dpi)
        + scaled(PRIMARY_GAP, dpi)
}

fn text_width(dc: HDC, text: &str) -> i32 {
    let mut area = RECT::default();
    draw_text(dc, text, &mut area, DT_SINGLELINE | DT_CALCRECT);
    area.right
}

#[cfg(test)]
fn measure_card(dc: HDC, view: &View, max_work_w: i32, max_work_h: i32, dpi: u32) -> CardMetrics {
    measure_card_with_toolbar(
        dc,
        view,
        max_work_w,
        max_work_h,
        dpi,
        toolbar_width(dpi, view.split_send()),
    )
}

fn measure_card_with_toolbar(
    dc: HDC,
    view: &View,
    max_work_w: i32,
    max_work_h: i32,
    dpi: u32,
    toolbar: i32,
) -> CardMetrics {
    let px = |x| scaled(x, dpi);
    let _font = Font::select(dc, px(14));
    let mut metrics = TEXTMETRICW::default();
    let _ = unsafe { GetTextMetricsW(dc, &mut metrics) };
    let line_height = metrics.tmHeight.max(1);
    let max_w = px(MAX_CARD_WIDTH).min(max_work_w).max(1);
    let max_h = px(MAX_CARD_HEIGHT).min(max_work_h).max(1);
    let chrome_w = px(PAD_X)
        + px(STATUS_W)
        + px(STATUS_GAP)
        + 2 * px(DIVIDER_GAP)
        + 1
        + toolbar
        + px(POD_MARGIN)
        + px(POD_PAD);
    let text = view.layout_text();
    if !text.contains(['\r', '\n']) {
        let width = chrome_w.saturating_add(text_width(dc, text));
        if width <= max_w {
            let height = px(MIN_CARD_HEIGHT).min(max_h);
            return CardMetrics {
                width: width.max(px(MIN_CARD_WIDTH).min(max_w)),
                height,
                content_height: line_height,
                visible_body_height: height,
                line_height,
                ..Default::default()
            };
        }
    }

    let measure = |width: i32| {
        let mut area = rect(0, 0, width.max(1), 0);
        draw_text(dc, text, &mut area, BODY_FLAGS | DT_CALCRECT).max(line_height)
    };
    let body_width = max_w - 2 * px(PAD_X);
    let chrome_h = 2 * px(PAD_Y) + 1 + px(ACTION_ROW_HEIGHT);
    let mut content_height = measure(body_width);
    let scrollable = content_height > (max_h - chrome_h).max(0);
    if scrollable {
        content_height = measure(body_width - px(SCROLLBAR_W) - px(4));
    }
    let height = content_height.saturating_add(chrome_h).min(max_h);
    let _label_font = Font::select(dc, px(11));
    CardMetrics {
        width: max_w,
        height,
        content_height,
        visible_body_height: (height - chrome_h).max(0),
        line_height,
        scrollable,
        stacked: true,
        label_width: text_width(dc, &view.footer_label()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TranslateProviderMode;
    use std::io::Write;
    use tiny_http::{Request, Response, Server};

    impl DibSurface {
        fn new(width: i32, height: i32) -> Self {
            let screen = unsafe { GetDC(None) };
            let buffer = Self::compatible(screen, width, height);
            unsafe { ReleaseDC(None, screen) };
            buffer.expect("create color memory DC")
        }
    }

    #[test]
    fn placement_prefers_weasel_then_caret_then_uia_then_window() {
        let work = rect(0, 20, 1000, 820);
        let target = rect(100, 60, 900, 700);
        let control = rect(190, 200, 710, 520);
        let caret = rect(450, 380, 451, 397);
        assert_eq!(precise_input(None, Some(control), 96), None);
        assert_eq!(precise_input(None, Some(caret), 96), Some(caret));
        let scaled_line = rect(450, 380, 451, 450);
        assert_eq!(precise_input(None, Some(scaled_line), 96), None);
        assert_eq!(
            precise_input(None, Some(scaled_line), 144),
            Some(scaled_line)
        );
        let candidate = WeaselAnchor {
            session: 1,
            target_window: (1, 1),
            rect: rect(200, 250, 320, 280),
            live: true,
            seen_at: Instant::now(),
        };
        let place =
            |w, c, a| default_placement(target, placement_anchor(w, c, a), work, (340, 90), 8, 110);
        assert_eq!(
            place(Some(&candidate), Some(caret), Some(control)),
            rect(200, 152, 540, 242)
        );
        assert_eq!(
            place(None, Some(caret), Some(control)),
            rect(450, 282, 790, 372)
        );
        assert_eq!(place(None, None, Some(control)), rect(190, 102, 530, 192));
        assert_eq!(place(None, None, Some(caret)), rect(450, 282, 790, 372));
        assert_eq!(place(None, None, None), rect(330, 500, 670, 590));
        let top = WeaselAnchor {
            rect: rect(200, 40, 320, 75),
            ..candidate
        };
        assert_eq!(place(Some(&top), None, None), rect(200, 83, 540, 173));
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

    fn test_coordinator(config: GuiConfig) -> (TranslateCoordinator, Receiver<Action>) {
        let (actions, queued) = mpsc::channel();
        let shared = Arc::new(Shared {
            config: Arc::new(Mutex::new(config)),
            pause: Arc::default(),
            commit_tx: mpsc::channel().0,
            deduper: Default::default(),
            sources: Default::default(),
            blocked_processes: Vec::new(),
            adapters_path: None,
            theme_data_dir: Mutex::new(None),
            privacy_locked: Arc::default(),
            state: Default::default(),
            wake: Default::default(),
            actions,
            stopped: false.into(),
            injecting: false.into(),
            reset_composer: Mutex::default(),
        });
        let bar = TranslateCoordinator {
            shared,
            window: 0,
            hud: None,
            workers: vec![],
        };
        (bar, queued)
    }

    #[test]
    fn symbol_prefixed_edit_clears_ready_translation_and_cannot_intercept_or_send() {
        let mut config = GuiConfig::default();
        config.translate.enabled = true;
        config.translate.enter_mode = TranslateEnterMode::Translation;
        let (bar, queued) = test_coordinator(config);
        let window = foreground_window();
        let context = RimeContext {
            window_id: window.0,
            process_id: window.1,
            app: "test".into(),
            window_title: String::new(),
            peer_name: None,
        };
        bar.on_draft_changed(window, &context, &input("你好"), None);
        assert!(bar.should_intercept_enter(window, &context, "你好"));
        bar.shared
            .state
            .lock()
            .unwrap()
            .draft
            .as_mut()
            .unwrap()
            .status = Translation::Ready("Hello".into());
        bar.on_draft_changed(window, &context, &input("@你好"), None);
        assert!(bar.shared.state.lock().unwrap().draft.is_none());
        assert!(!bar.should_intercept_enter(window, &context, "@你好"));
        bar.request_send_translation(window, context, "/recall".into(), None);
        assert!(bar.shared.state.lock().unwrap().draft.is_none());
        assert!(matches!(queued.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    fn pause_fixture() -> (
        TranslateCoordinator,
        Receiver<Action>,
        WindowKey,
        RimeContext,
    ) {
        let mut config = GuiConfig::default();
        config.translate.enabled = true;
        config.translate.enter_mode = TranslateEnterMode::Translation;
        let (bar, actions) = test_coordinator(config);
        let window = foreground_window();
        let context = RimeContext {
            window_id: window.0,
            process_id: window.1,
            app: "fixture".into(),
            window_title: String::new(),
            peer_name: Some("甲".into()),
        };
        bar.on_draft_changed(window, &context, &input("你好"), None);
        (bar, actions, window, context)
    }

    #[test]
    fn dialog_pause_survives_return_to_peer_and_leaves_other_dialogs_active() {
        let (bar, actions, window, context) = pause_fixture();
        let generation = {
            let mut state = bar.shared.state.lock().unwrap();
            let draft = state.draft.as_mut().unwrap();
            draft.target.control = draft.target.control.wrapping_add(1);
            draft.generation
        };
        bar.shared
            .pause_translation(generation, PauseOption::ThisDialog);
        assert!(bar.shared.state.lock().unwrap().draft.is_none());
        let other = RimeContext {
            peer_name: Some("乙".into()),
            ..context.clone()
        };
        bar.on_draft_changed(window, &other, &input("其他对话"), None);
        assert!(bar.should_intercept_enter(window, &other, "其他对话"));
        assert!(bar.shared.state.lock().unwrap().draft.is_some());
        let other_window = (window.0, window.1.wrapping_add(1));
        let other_app = RimeContext {
            process_id: other_window.1,
            app: "other".into(),
            ..context.clone()
        };
        bar.on_draft_changed(other_window, &other_app, &input("其他应用"), None);
        assert!(bar.shared.state.lock().unwrap().draft.is_some());

        bar.on_draft_changed(window, &context, &input("再次输入"), None);
        assert!(bar.shared.state.lock().unwrap().draft.is_none());
        assert!(!bar.should_intercept_enter(window, &context, "再次输入"));
        bar.request_send_translation(window, context.clone(), "再次输入".into(), None);
        assert!(bar.shared.view().is_none());
        assert!(bar.shared.state.lock().unwrap().draft.is_none());
        assert!(actions.try_recv().is_err());
        assert_eq!(
            bar.shared
                .pause
                .lock()
                .unwrap()
                .snapshot()
                .muted_dialog_count,
            1
        );
        bar.shared.pause.lock().unwrap().resume_all();
        bar.on_draft_changed(window, &context, &input("已恢复"), None);
        assert!(bar.should_intercept_enter(window, &context, "已恢复"));
    }

    #[test]
    fn pause_scope_matches_controls_without_peers_and_evicts_in_fifo_order() {
        let scope = |window_id, control_id| TranslatePauseScope {
            window_id,
            process_id: 2,
            control_id,
            app: "fixture".into(),
            peer_name: None,
        };
        let context = RimeContext {
            window_id: 1,
            process_id: 2,
            app: "fixture".into(),
            window_title: String::new(),
            peer_name: None,
        };
        assert!(scope(1, 0).matches((1, 2), 3, &context));
        let mut pause = TranslatePauseState::default();
        pause.mute_scope(scope(1, 3));
        pause.mute_scope(scope(1, 3));
        assert_eq!(pause.snapshot().muted_dialog_count, 1);
        assert!(pause.is_paused_for((1, 2), 0, &context));
        assert!(pause.is_paused_for((1, 2), 3, &context));
        assert!(!pause.is_paused_for((1, 2), 4, &context));
        assert!(!pause.is_paused_for((2, 2), 3, &context));
        let named = RimeContext {
            peer_name: Some("甲".into()),
            ..context.clone()
        };
        assert!(!pause.is_paused_for((1, 2), 0, &named));
        for id in 2..=65 {
            pause.mute_scope(scope(id, 3));
        }
        assert_eq!(pause.snapshot().muted_dialog_count, 64);
        assert!(!pause.is_paused_for((1, 2), 3, &context));
        assert!(pause.is_paused_for((2, 2), 3, &context));
        pause.mute_scope(scope(2, 0));
        assert_eq!(pause.snapshot().muted_dialog_count, 64);
        assert!(pause.is_paused_for((2, 2), 4, &context));
    }

    #[test]
    fn session_pause_blocks_all_drafts_until_resume_and_keeps_enabled_setting() {
        let (bar, actions, window, context) = pause_fixture();
        let generation = bar.shared.state.lock().unwrap().generation;
        bar.shared
            .pause_translation(generation.wrapping_add(1), PauseOption::UntilRestart);
        assert!(!bar.shared.pause.lock().unwrap().snapshot().session_paused);
        bar.shared
            .pause_translation(generation, PauseOption::UntilRestart);
        assert!(bar.shared.pause.lock().unwrap().snapshot().session_paused);
        assert!(bar.shared.config.lock().unwrap().translate.enabled);
        let other = RimeContext {
            peer_name: None,
            ..context
        };
        bar.on_draft_changed(window, &other, &input("另一段"), None);
        assert!(!bar.should_intercept_enter(window, &other, "另一段"));
        bar.request_send_translation(window, other.clone(), "另一段".into(), None);
        assert!(bar.shared.state.lock().unwrap().draft.is_none());
        assert!(actions.try_recv().is_err());
        bar.shared.pause.lock().unwrap().resume_all();
        assert_eq!(
            bar.shared.pause.lock().unwrap().snapshot(),
            TranslatePauseSnapshot::default()
        );
        bar.on_draft_changed(window, &other, &input("恢复"), None);
        assert!(bar.should_intercept_enter(window, &other, "恢复"));
        assert!(bar.shared.state.lock().unwrap().draft.is_some());
    }

    #[test]
    fn permanent_pause_notifies_enabled_change_and_only_applies_to_live_generation() -> Result<()> {
        let (mut bar, actions, window, context) = pause_fixture();
        let (tx, rx) = mpsc::channel();
        let shared = Arc::clone(&bar.shared);
        bar.workers.push(thread::spawn(move || {
            action_loop(
                &shared,
                0,
                actions,
                None,
                None,
                None,
                Some(Arc::new(move |enabled| tx.send(enabled).unwrap())),
            )
        }));
        let generation = bar.shared.state.lock().unwrap().generation;
        bar.shared.dismiss(generation);
        bar.shared
            .pause_translation(generation, PauseOption::Permanent);
        assert!(bar.shared.config.lock().unwrap().translate.enabled);
        bar.on_clear();
        bar.on_draft_changed(window, &context, &input("你好"), None);
        let generation = bar.shared.state.lock().unwrap().generation;
        bar.shared
            .pause_translation(generation, PauseOption::Permanent);
        assert!(!rx.recv_timeout(Duration::from_secs(5))?);
        assert!(!bar.shared.config.lock().unwrap().translate.enabled);
        assert!(bar.shared.state.lock().unwrap().draft.is_none());
        bar.shared.pause.lock().unwrap().resume_all();
        assert!(!bar.should_intercept_enter(window, &context, "你好"));
        Ok(())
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
        state.set_draft(target, context.clone(), &input("你"), &config);
        let first = state.generation;
        let position = Some((-100, 50));
        state.temporary_position = position;
        target.anchor = Some(AnchorRect {
            left: 100,
            top: 200,
            right: 101,
            bottom: 220,
        });
        state.set_draft(target, context.clone(), &input("你好"), &config);
        assert_ne!(state.generation, first);
        assert_eq!(state.draft.as_ref().unwrap().session, first);
        assert_eq!(state.temporary_position, position);

        target.control += 1;
        state.set_draft(target, context.clone(), &input("新输入框"), &config);
        assert_eq!(state.temporary_position, None);
        state.temporary_position = position;
        context.peer_name = Some("新会话".into());
        state.set_draft(target, context.clone(), &input("新会话"), &config);
        assert_eq!(state.temporary_position, None);
        state.temporary_position = position;
        state.clear_draft();
        state.set_draft(target, context, &input("重新输入"), &config);
        assert_eq!(state.temporary_position, None);
    }

    fn input(text: &str) -> TranslatePayload {
        TranslatePayload::current_line(text, Some(text.to_owned()), false)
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
            mode: TranslateEnterMode::Original,
            think_supported: true,
            think_enabled: false,
            send_enabled: true,
            main_button: Button::Send,
            full_cached: false,
            sending: false,
            scope_label: "",
            selection: false,
            multiline: false,
        }
    }

    fn measured_panel(dc: HDC, text: &str, dpi: u32) -> Panel {
        let view = view_with_body(text);
        let metrics = measure_card(dc, &view, 1600, 1200, dpi);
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
        let dc = DibSurface::new(1000, 550);
        for dpi in [96, 120, 144, 192] {
            let px = |v| scaled(v, dpi);
            let measure = |text: &str, w, h| measure_card(dc.dc, &view_with_body(text), w, h, dpi);
            let short = measured_panel(dc.dc, "Hi", dpi);
            assert_eq!(short.metrics, measure("", 1600, 1200));
            assert_eq!(
                (short.metrics.width, short.metrics.height),
                (px(280), px(38))
            );
            assert!(!short.metrics.stacked && !short.metrics.scrollable);
            let bar = short.layout().unwrap();
            assert_eq!(bar.body.left, bar.status.right + px(STATUS_GAP));
            assert_eq!(bar.body.right + px(DIVIDER_GAP), bar.divider.left);
            assert_eq!(bar.divider.right + px(DIVIDER_GAP), bar.think.left);
            assert_eq!(bar.divider.bottom - bar.divider.top, px(16));

            let text = "这是一条长度适中的译文";
            let natural = measure(text, 1600, 1200);
            assert!(short.metrics.width < natural.width && natural.width < px(520));
            assert!(!measure(text, natural.width, 1200).stacked);
            assert!(measure(text, natural.width - 1, 1200).stacked);

            let three = measured_panel(dc.dc, "第一行\r\n第二行\n第三行", dpi);
            assert!(three.metrics.stacked && !three.metrics.scrollable);
            assert_eq!(three.metrics.content_height, 3 * three.metrics.line_height);
            let card = three.layout().unwrap();
            assert_eq!(
                (card.body.left, card.body.right),
                (px(PAD_X), px(520) - px(PAD_X))
            );
            assert_eq!(card.body.bottom + px(PAD_Y), card.divider.top);
            assert_eq!(card.bounds.bottom - card.divider.bottom, px(ACTION_ROW_HEIGHT));
            assert!(card.scrollbar.is_none());
            assert!(card.status.right > card.status.left + px(STATUS_W));

            let long = measured_panel(dc.dc, &"这是一段会换行的长译文。".repeat(180), dpi);
            assert!(long.metrics.stacked && long.metrics.scrollable);
            assert!(measure(&"W".repeat(1200), 1600, 1200).scrollable);
            assert_eq!(
                (long.metrics.width, long.metrics.height),
                (px(520), px(148))
            );
            let layout = long.layout().unwrap();
            assert_eq!(layout.body.top, px(PAD_Y));
            assert_eq!(
                long.metrics.visible_body_height,
                layout.body.bottom - layout.body.top
            );
            let track = layout.scrollbar.unwrap();
            assert_eq!(track.right - track.left, px(SCROLLBAR_W));
            assert_eq!(layout.body.right + px(4), track.left);
            assert_eq!(track.right, layout.bounds.right - px(PAD_X));
            assert_eq!(layout.status.top, layout.think.top);

            assert_eq!(
                bar.toolbar_pod.top,
                bar.bounds.bottom - bar.toolbar_pod.bottom
            );
            assert_eq!(
                bar.toolbar_pod.top,
                bar.bounds.right - bar.toolbar_pod.right
            );
            assert_eq!(bar.toolbar_pod.top, px(POD_MARGIN));
            assert_eq!(
                layout.toolbar_pod.top - layout.divider.bottom,
                layout.bounds.bottom - layout.toolbar_pod.bottom
            );
            assert_eq!(
                layout.bounds.bottom - layout.toolbar_pod.bottom,
                layout.bounds.right - layout.toolbar_pod.right
            );
            assert_eq!(layout.bounds.bottom - layout.toolbar_pod.bottom, px(POD_MARGIN));

            for layout in [&bar, &layout] {
                assert_eq!(
                    layout.close.right - layout.think.left,
                    toolbar_width(dpi, false)
                );
                assert_eq!(
                    layout.close.right + px(POD_MARGIN) + px(POD_PAD),
                    layout.bounds.right
                );
                let icons = [
                    layout.think,
                    layout.mode,
                    layout.pin,
                    layout.send,
                    layout.pause,
                    layout.close,
                ];
                for (index, button) in BUTTONS.into_iter().enumerate() {
                    let r = layout.target_rect(HoverTarget::Button(button));
                    assert_eq!(r, icons[index]);
                    assert_eq!(r.right - r.left, px(ICON_SIZE));
                    if index > 0 {
                        assert_eq!(
                            r.left - icons[index - 1].right,
                            px(if button == Button::Send {
                                PRIMARY_GAP
                            } else {
                                ICON_GAP
                            })
                        );
                    }
                }
            }
            let _font = Font::select(dc.dc, px(14));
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
            let small = measure("缩小工作区", 165, 30);
            assert_eq!((small.width, small.height), (165, 30));
        }
    }

    #[test]
    fn wheel_accumulates_and_stream_updates_preserve_scroll_until_generation_changes() {
        let dc = DibSurface::new(460, 120);
        let mut panel = measured_panel(dc.dc, &"多行文本\n".repeat(40), 96);
        let step = (panel.metrics.line_height * 2).max(28);
        assert!(panel.wheel(-30));
        assert!(panel.scroll_y > 0 && panel.scroll_y < step);
        assert!(panel.wheel(-60));
        assert!(panel.wheel(-30));
        assert_eq!(panel.scroll_y, step);
        assert!(panel.wheel(-240));
        assert_eq!(panel.scroll_y, 3 * step);
        assert!(panel.wheel(120));
        assert_eq!(panel.scroll_y, 2 * step);
        assert!(panel.scroll_by(i32::MAX));
        assert_eq!(panel.scroll_y, panel.max_scroll());
        panel.metrics = measure_card(
            dc.dc,
            &view_with_body(&"短一些\n".repeat(12)),
            1600,
            1200,
            96,
        );
        panel.sync_scroll(1);
        assert_eq!(panel.scroll_y, panel.max_scroll());
        panel.metrics = measure_card(
            dc.dc,
            &view_with_body(&"继续追加\n".repeat(100)),
            1600,
            1200,
            96,
        );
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
        let dc = DibSurface::new(460, 120);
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
    fn dib_renders_distinct_button_states_and_keeps_actions_fixed_while_scrolling() {
        let dc = DibSurface::new(520, 148);
        let pixels = |r: RECT| {
            (r.top..r.bottom)
                .flat_map(|y| (r.left..r.right).map(move |x| unsafe { GetPixel(dc.dc, x, y) }))
                .collect::<Vec<_>>()
        };
        for palette in [
            ThemePalette::LIGHT,
            ThemePalette::DARK,
            ThemePalette::high_contrast(
                rgb(0, 0, 0),
                rgb(255, 255, 255),
                rgb(255, 255, 0),
                rgb(0, 0, 0),
                rgb(190, 190, 190),
            ),
        ] {
            let mut panel = measured_panel(
                dc.dc,
                &format!("开头\n{}结尾", "流式追加的一行\n".repeat(24)),
                96,
            );
            let layout = panel.layout().unwrap();
            panel.paint_buffered(dc.dc, palette, true);
            let status = pixels(layout.status);
            assert!(status.contains(&palette.status_ready));
            for button in BUTTONS {
                let target = HoverTarget::Button(button);
                let area = layout.target_rect(target);
                let point = POINT {
                    x: (area.left + area.right) / 2,
                    y: (area.top + area.bottom) / 2,
                };
                assert_eq!(panel.hover_at(point), Some(target));
                assert!(panel.press_at(point).is_some());
                let normal = pixels(area);
                panel.hovered = Some(target);
                panel.paint_buffered(dc.dc, palette, true);
                let hover = pixels(area);
                assert_ne!(hover, normal, "{button:?}");
                panel.pressed = panel.press_at(point);
                panel.paint_buffered(dc.dc, palette, true);
                assert_ne!(pixels(area), hover, "{button:?}");
                panel.pressed = None;
                panel.hovered = None;
                panel.paint_buffered(dc.dc, palette, true);
            }
            let body = pixels(layout.body);
            let toolbar = rect(
                layout.think.left,
                layout.think.top,
                layout.close.right,
                layout.close.bottom,
            );
            let toolbar_pixels = pixels(toolbar);
            assert!(panel.scroll_by(i32::MAX));
            panel.paint_buffered(dc.dc, palette, true);
            assert_ne!(pixels(layout.body), body);
            assert_eq!(pixels(layout.status), status);
            assert_eq!(pixels(toolbar), toolbar_pixels);

            let off = pixels(layout.think);
            assert!(off.contains(&palette.pod_bg) && off.contains(&palette.pod_btn_fg));
            panel.view.as_mut().unwrap().think_enabled = true;
            panel.paint_buffered(dc.dc, palette, true);
            let on = pixels(layout.think);
            assert_ne!(on, off);
            assert!(on.contains(&palette.think_on_bg) && on.contains(&palette.think_on_fg));
            let view = panel.view.as_mut().unwrap();
            view.think_supported = false;
            view.think_enabled = false;
            panel.paint_buffered(dc.dc, palette, true);
            let disabled = pixels(layout.think);
            assert_ne!(disabled, off);
            assert_ne!(disabled, on);
            assert!(
                disabled.contains(&palette.pod_bg)
                    && disabled.contains(&palette.pod_btn_disabled_text)
            );
        }
    }

    #[test]
    fn scrolling_fades_only_edges_with_more_text_and_leaves_the_thumb_track_clear() {
        let p = ThemePalette::DARK;
        let mut raw = DibSurface::new(520, 148);
        let mut painted = DibSurface::new(520, 148);
        let mut panel =
            measured_panel(raw.dc, &"密集的译文 Mixed text 0123456789\n".repeat(24), 96);
        for offset in [0, panel.metrics.line_height / 2, panel.max_scroll()] {
            panel.scroll_y = offset;
            let layout = panel.layout().unwrap();
            raw.pixels_mut().fill(bgra(p.surface));
            panel.draw_labels(raw.dc, panel.view.as_ref().unwrap(), &layout, p);
            let _ = unsafe { GdiFlush() };
            panel.paint(&mut painted, &layout, p, true);
            let body = layout.body;
            let mut changed = [false; 2];
            let original = raw.pixels_mut();
            let frame = painted.pixels_mut();
            for y in body.top..body.bottom {
                let top = y - body.top;
                let bottom = body.bottom - 1 - y;
                let distance = if top < FADE_H && offset > 0 {
                    Some(top)
                } else if bottom < FADE_H && offset < panel.max_scroll() {
                    Some(bottom)
                } else {
                    None
                };
                for x in body.left..body.right {
                    let i = (y * 520 + x) as usize;
                    let ink = original[i] | 0xff00_0000;
                    let expected = distance.map_or(ink, |d| {
                        blend(
                            ink,
                            bgra(p.surface),
                            (FADE_H - 1 - d) as f32 / (FADE_H - 1) as f32,
                        )
                    });
                    assert_eq!(frame[i], expected, "offset={offset}, x={x}, y={y}");
                    if frame[i] != ink {
                        changed[usize::from(bottom < top)] = true;
                    }
                }
            }
            assert_eq!(changed, [offset > 0, offset < panel.max_scroll()]);
            let track = layout.scrollbar.unwrap();
            let thumb = layout.scrollbar_thumb.unwrap();
            let x = (track.left + track.right) / 2;
            for y in track.top..track.bottom {
                if !(thumb.top..thumb.bottom).contains(&y) {
                    assert_eq!(frame[(y * 520 + x) as usize], bgra(p.surface));
                }
            }
            let point = POINT {
                x,
                y: (thumb.top + thumb.bottom) / 2,
            };
            let i = (point.y * 520 + x) as usize;
            assert_eq!(frame[i], bgra(p.scroll_thumb));
            panel.hovered = panel.hover_at(point);
            assert_eq!(panel.hovered, Some(HoverTarget::Scrollbar));
            panel.paint(&mut painted, &layout, p, true);
            assert_eq!(painted.pixels_mut()[i], bgra(p.scroll_thumb_hover));
            panel.hovered = None;
            assert!(panel.start_scroll_drag(point));
            panel.paint(&mut painted, &layout, p, true);
            assert_eq!(painted.pixels_mut()[i], bgra(p.scroll_thumb_hover));
            panel.scroll_drag = None;
        }
    }

    #[test]
    fn status_pixels_native_border_and_active_icons_follow_the_view() {
        let mut surface = DibSurface::new(520, 148);
        let mut panel = measured_panel(surface.dc, "Sample", 96);
        let layout = panel.layout().unwrap();
        let sample = |s: &DibSurface, x, y| unsafe { GetPixel(s.dc, x, y) };
        for p in [ThemePalette::LIGHT, ThemePalette::DARK] {
            let x = layout.status.left + STATUS_W / 2;
            let y = (layout.status.top + layout.status.bottom) / 2;
            for (kind, dot, halo) in [
                (StatusKind::Ready, p.status_ready, false),
                (StatusKind::Loading, p.status_loading, true),
                (StatusKind::Thinking, p.status_thinking, true),
                (StatusKind::Failed, p.status_error, false),
            ] {
                panel.view.as_mut().unwrap().status_kind = kind;
                panel.paint(&mut surface, &layout, p, true);
                assert_eq!(sample(&surface, x, y), dot);
                assert_eq!(sample(&surface, x + 4, y) != p.surface, halo);
                let edge = sample(&surface, x + 3, y);
                assert!(edge != dot && edge != p.surface);
                assert_eq!(surface.pixels_mut()[0], 0);
                assert_eq!(sample(&surface, layout.bounds.right / 2, 0), p.border);
            }
            let view = panel.view.as_mut().unwrap();
            view.mode = TranslateEnterMode::Translation;
            view.pinned_position = Some((0, 0));
            view.send_enabled = false;
            panel.paint(&mut surface, &layout, p, false);
            assert_eq!(surface.pixels_mut()[0], 0);
            assert_eq!(sample(&surface, layout.bounds.right / 2, 0), p.border);
            for area in [layout.mode, layout.pin] {
                assert_eq!(
                    sample(&surface, area.left + 4, area.top + 4),
                    p.active_tint_bg
                );
            }
            assert_eq!(
                sample(&surface, layout.send.left + 4, layout.send.top + 4),
                p.pod_bg
            );
            assert!(
                panel
                    .press_at(POINT {
                        x: layout.send.left + 4,
                        y: layout.send.top + 4
                    })
                    .is_none()
            );
        }
    }

    #[test]
    fn palette_text_contrast_includes_every_button_state() {
        let black = rgb(0, 0, 0);
        let white = rgb(255, 255, 255);
        let mut palettes = vec![
            ThemePalette::LIGHT,
            ThemePalette::DARK,
            ThemePalette::high_contrast(black, white, rgb(255, 255, 0), black, rgb(80, 80, 80)),
            ThemePalette::high_contrast(white, black, rgb(0, 0, 110), white, rgb(200, 200, 200)),
        ];
        for def in crate::theme::builtin_themes() {
            palettes.push(ThemePalette::from_hud_rgb(&def.hud_light));
            palettes.push(ThemePalette::from_hud_rgb(&def.hud_dark));
        }
        for p in palettes {
            assert!(contrast(p.text_primary, p.surface) >= 4.5);
            for bg in [p.accent, p.accent_hover, p.accent_pressed] {
                assert!(contrast(p.on_accent, bg) >= 4.5);
            }
            for (fg, bg) in [
                (p.text_muted, p.surface),
                (p.pod_btn_fg, p.pod_bg),
                (p.pod_btn_fg, p.pod_btn_hover),
                (p.pod_btn_fg, p.pod_btn_pressed),
                (p.pod_btn_hover_fg, p.pod_btn_hover),
                (p.pod_btn_hover_fg, p.pod_btn_pressed),
                (p.pod_btn_disabled_text, p.pod_bg),
                (p.think_on_fg, p.think_on_bg),
                (p.think_on_fg, p.think_on_hover),
                (p.active_tint_fg, p.active_tint_bg),
                (p.active_tint_fg, p.active_tint_hover),
                (p.close_hover_fg, p.close_hover_bg),
                (p.status_ready, p.surface),
                (p.status_loading, p.surface),
                (p.status_thinking, p.surface),
            ] {
                assert!(contrast(fg, bg) >= 4.5, "{fg:?} on {bg:?}");
            }
            assert!(contrast(p.status_error, p.surface) >= 4.5);
        }
    }

    #[test]
    fn painting_restores_gdi_selections_and_releases_the_back_buffer() {
        // Process-wide GDI counts need isolation from the concurrent window and clipboard tests.
        const ISOLATED: &str = "TYPERIARY_GDI_RESOURCE_TEST_CHILD";
        if std::env::var_os(ISOLATED).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    std::thread::current().name().unwrap(),
                    "--nocapture",
                ])
                .env(ISOLATED, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        use windows::Win32::System::Threading::{
            GR_GDIOBJECTS, GetCurrentProcess, GetGuiResources,
        };
        let count = || unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) };
        let mut surface = DibSurface::new(520, 148);
        let dc = surface.dc;
        let originals = || {
            [OBJ_PEN, OBJ_BRUSH, OBJ_FONT, OBJ_BITMAP]
                .map(|kind| unsafe { GetCurrentObject(dc, kind) })
        };
        let before = originals();
        let panel = measured_panel(dc, &"测试\n".repeat(40), 96);
        let layout = panel.layout().unwrap();
        panel.paint_buffered(dc, ThemePalette::DARK, true);
        let _ = unsafe { GdiFlush() };
        let baseline = count();
        assert!(baseline > 0);
        for _ in 0..16 {
            panel.paint(&mut surface, &layout, ThemePalette::LIGHT, false);
            panel.paint_buffered(dc, ThemePalette::DARK, true);
            assert_eq!(originals(), before);
        }
        let _ = unsafe { GdiFlush() };
        assert_eq!(count(), baseline);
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
    fn scoped_footer_uses_the_same_separator_as_the_status_tooltip() {
        let mut view = view_with_body("Hello");
        view.scope_label = "选区";
        view.status_label = "就绪".into();
        assert_eq!(view.footer_label(), "选区 · 中→英");
        assert!(tooltip_for(&view, HoverTarget::Status).starts_with("选区 · 就绪 · 中→英"));

        view.status_kind = StatusKind::Loading;
        view.status_label = "翻译中…".into();
        assert_eq!(view.footer_label(), "选区 · 翻译中…");
        assert!(tooltip_for(&view, HoverTarget::Status).starts_with(&view.footer_label()));
    }

    #[test]
    fn scoped_actions_split_at_the_middle_and_route_each_half() {
        let (bar, actions, window, context) = pause_fixture();
        let mode = TranslateEnterMode::Translation;
        let dc = DibSurface::new(640, 300);
        let mut payload = TranslatePayload {
            kind: TranslateScopeKind::EditableSelection,
            text: "第一行".into(),
            full_text: Some("第一行\n第二行".into()),
            multiline: true,
        };
        bar.on_draft_changed(window, &context, &payload, None);
        let waiting = bar.shared.view().unwrap();
        let tip = |view: &View, button| tooltip_for(view, HoverTarget::Button(button));
        assert!(waiting.split_send());
        assert!(!waiting.button_enabled(Button::SendSelection));
        assert!(waiting.button_enabled(Button::SendAll));
        assert_eq!(
            tip(&waiting, Button::SendSelection),
            "发送选中译文（等待译文就绪）"
        );
        assert_eq!(tip(&waiting, Button::SendAll), "发送全部译文");
        {
            let config = bar.shared.config.lock().unwrap();
            let mut state = bar.shared.state.lock().unwrap();
            state.cache.insert(
                config.translate.target,
                provider_tag(&config, false),
                "第一行\n第二行".into(),
                "First\nSecond".into(),
            );
            state.draft.as_mut().unwrap().status = Translation::Ready("First".into());
        }
        let view = bar.shared.view().unwrap();
        assert_eq!(tip(&view, Button::SendSelection), "替换选中内容为译文");
        assert_eq!(
            tip(&view, Button::SendAll),
            "发送全部译文（已就绪，不重翻）"
        );
        for dpi in [96, 120, 144, 192] {
            let metrics = measure_card(dc.dc, &view, 1600, 900, dpi);
            let panel = Panel {
                metrics,
                dpi,
                view: Some(view.clone()),
                rect: Some(rect(0, 0, metrics.width, metrics.height)),
                ..Default::default()
            };
            let layout = panel.layout().unwrap();
            assert_eq!(layout.send.right - layout.send.left, scaled(24, dpi));
            assert_eq!(
                layout.send_all.right - layout.send_all.left,
                scaled(24, dpi)
            );
            assert_eq!(layout.send.right, layout.send_all.left);
            for (x, button) in [
                (layout.send.right - 1, Button::SendSelection),
                (layout.send_all.left, Button::SendAll),
            ] {
                let point = POINT {
                    x,
                    y: layout.send.top,
                };
                assert_eq!(panel.press_at(point), Some((view.generation, button, mode)));
            }
        }
        for (button, kind) in [
            (Button::SendSelection, SendKind::Selection),
            (Button::SendAll, SendKind::All),
        ] {
            bar.shared.press_send(view.generation, button, mode);
            assert!(
                matches!(actions.try_recv().unwrap(), Action::Send(g, k) if g == view.generation && k == kind)
            );
            bar.shared
                .state
                .lock()
                .unwrap()
                .draft
                .as_mut()
                .unwrap()
                .sending = None;
        }

        payload.full_text = Some(payload.text.clone());
        bar.on_draft_changed(window, &context, &payload, None);
        let view = bar.shared.view().unwrap();
        assert_eq!(view.main_button, Button::Send);
        assert!(!view.split_send());
        payload.full_text = None;
        bar.on_draft_changed(window, &context, &payload, None);
        bar.shared
            .state
            .lock()
            .unwrap()
            .draft
            .as_mut()
            .unwrap()
            .status = Translation::Ready("First".into());
        let view = bar.shared.view().unwrap();
        assert_eq!(view.main_button, Button::Copy);
        assert!(!view.split_send());
        assert!(!view.button_enabled(Button::Mode));
        assert_eq!(tip(&view, Button::Mode), "当前范围仅支持预览与复制");
        assert_eq!(tip(&view, Button::Copy), "复制译文");
        bar.shared.press_send(view.generation, Button::Copy, mode);
        assert!(matches!(
            actions.try_recv().unwrap(),
            Action::Send(_, SendKind::Copy)
        ));
    }

    #[test]
    fn send_scope_controls_keys_memory_and_enter_interception() {
        assert_eq!(SendKind::Selection.paste_keys(), &[(VK_V, true, 90)]);
        assert_eq!(
            SendKind::All.paste_keys(),
            &[(VK_A, true, 35), (VK_V, true, 90), (VK_RETURN, false, 60)]
        );
        assert!(SendKind::Copy.paste_keys().is_empty());
        assert!(!SendKind::Copy.records_commit());
        assert!(!SendKind::Selection.records_commit());
        assert!(SendKind::All.records_commit());

        let (bar, actions, window, context) = pause_fixture();
        let full = "第一行\n第二行";
        for (kind, original, intercept) in [
            (TranslateScopeKind::ReadOnlySelection, None, false),
            (
                TranslateScopeKind::EditableSelection,
                Some(full.into()),
                false,
            ),
            (TranslateScopeKind::EditableCurrentLine, None, false),
            (
                TranslateScopeKind::EditableCurrentLine,
                Some(full.into()),
                true,
            ),
            (
                TranslateScopeKind::EditableCurrentLine,
                Some("中".repeat(1366)),
                false,
            ),
            (
                TranslateScopeKind::EditableCurrentLine,
                Some("正文\n".repeat(21)),
                false,
            ),
        ] {
            let payload = TranslatePayload {
                kind,
                text: "第二行".into(),
                full_text: original,
                multiline: true,
            };
            bar.on_draft_changed(window, &context, &payload, None);
            assert_eq!(
                bar.should_intercept_enter(window, &context, full),
                intercept
            );
            assert!(!bar.should_intercept_enter((u64::MAX, 123), &context, full));
        }
        let payload = TranslatePayload::current_line("第二行", Some(full.into()), true);
        bar.on_draft_changed(window, &context, &payload, None);
        bar.shared
            .state
            .lock()
            .unwrap()
            .draft
            .as_mut()
            .unwrap()
            .status = Translation::Ready("Second".into());
        assert_eq!(bar.shared.view().unwrap().scope_label, "当前行");
        bar.request_send_translation(window, context.clone(), full.into(), None);
        assert!(matches!(
            actions.try_recv().unwrap(),
            Action::Send(_, SendKind::Automatic)
        ));
        bar.shared.config.lock().unwrap().translate.enter_mode = TranslateEnterMode::Original;
        assert!(!bar.should_intercept_enter(window, &context, full));
        bar.shared.config.lock().unwrap().translate.enabled = false;
        assert!(!bar.should_intercept_enter(window, &context, full));
    }

    #[test]
    fn full_send_cache_hits_skip_http_and_selection_cancel_restores_cached_line() -> Result<()> {
        let backend = Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
        let mut config = GuiConfig {
            ollama_base_url: format!("http://{}", backend.server_addr()),
            ..GuiConfig::default()
        };
        config.translate.think = true;
        let (_, _, window, context) = pause_fixture();
        let full = "第一行\n第二行";
        let payload = TranslatePayload {
            kind: TranslateScopeKind::EditableSelection,
            text: "第一行".into(),
            full_text: Some(full.into()),
            multiline: true,
        };
        let target = FocusTarget::capture(window, None);
        let mut state = State::default();
        state.set_draft(target, context.clone(), &payload, &config);
        let lang = config.translate.target;
        let tag = provider_tag(&config, false);
        state
            .cache
            .insert(lang, tag, "第一行".into(), "First".into());
        state
            .cache
            .insert(lang, tag, "第二行".into(), "Second".into());
        for (expected, whole) in [("First\nSecond", false), ("Whole", true)] {
            if whole {
                state.cache.insert(lang, tag, full.into(), "Whole".into());
            }
            let cached = state
                .draft
                .as_ref()
                .unwrap()
                .cached_full(&state.cache, &config);
            assert_eq!(
                resolve_send_translation(cached, &config, full, |_| {
                    panic!("a full cache hit must not call the model or cache a new result")
                })?,
                expected
            );
        }
        let restored = TranslatePayload::current_line("第二行", Some(full.into()), true);
        state.set_draft(target, context, &restored, &config);
        assert!(
            matches!(&state.draft.as_ref().unwrap().status, Translation::Ready(text) if text == "Second")
        );
        assert!(backend.recv_timeout(Duration::from_millis(80))?.is_none());
        Ok(())
    }

    #[test]
    fn send_hit_testing_follows_the_draft_state() {
        let dc = DibSurface::new(400, 240);
        let mut panel = measured_panel(dc.dc, "Hello", 96);
        let target = panel.view.as_ref().unwrap().target;
        let mut config = GuiConfig::default();
        let mut state = State::default();
        state.set_draft(
            target,
            RimeContext {
                window_id: 1,
                process_id: 1,
                app: "test".into(),
                window_title: String::new(),
                peer_name: None,
            },
            &input("你好"),
            &config,
        );
        let draft = state.draft.as_mut().unwrap();
        let send = panel.layout().unwrap().send;
        let point = POINT {
            x: send.left + 10,
            y: send.top + 10,
        };
        for mode in [
            TranslateEnterMode::Original,
            TranslateEnterMode::Translation,
        ] {
            config.translate.enter_mode = mode;
            for status in [
                Translation::Debouncing,
                Translation::Thinking,
                Translation::Translating("H".into()),
                Translation::Failed("翻译失败".into()),
                Translation::Ready("Hello".into()),
            ] {
                let enabled = mode == TranslateEnterMode::Translation
                    || matches!(status, Translation::Ready(_));
                draft.status = status;
                let view = View::from_draft(draft, &config, None);
                panel.view = Some(view);
                assert_eq!(panel.press_at(point).is_some(), enabled);
            }
        }
        config.translate.pinned_position = Some((10, 20));
        draft.sending = Some(SendKind::Original);
        let view = View::from_draft(draft, &config, None);
        panel.view = Some(view);
        assert!(panel.press_at(point).is_none());
    }

    #[test]
    fn tooltips_describe_every_status_and_action() {
        let mut view = view_with_body("");
        assert!(view.body.is_empty());
        let tip = |v: &View, button| tooltip_for(v, HoverTarget::Button(button));
        assert_eq!(
            tooltip_for(&view, HoverTarget::Status),
            "实时翻译 · 中→英 · 思考：关（按住空白处拖动位置）"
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
        assert_eq!(
            tip(&view, Button::Pause),
            "暂停或停用实时翻译（点击选择范围）"
        );
        assert_eq!(tip(&view, Button::Close), "隐藏本次翻译条");
    }

    #[test]
    fn think_icon_hit_and_tooltips_follow_the_effective_provider() {
        use crate::config::BackendMode;
        let dc = DibSurface::new(460, 120);
        let mut panel = measured_panel(dc.dc, "Hi", 96);
        let area = panel.layout().unwrap().think;
        let point = POINT {
            x: area.left + 11,
            y: area.top + 11,
        };
        let target = HoverTarget::Button(Button::Think);
        let mut config = GuiConfig::default();
        config.translate.enabled = true;
        config.local_model = "fixture".into();
        let mut state = State::default();
        state.set_draft(
            panel.view.as_ref().unwrap().target,
            RimeContext {
                window_id: 1,
                process_id: 1,
                app: "test".into(),
                window_title: String::new(),
                peer_name: None,
            },
            &input("你好"),
            &config,
        );
        for (main, provider, enabled, supported, status, tip) in [
            (
                BackendMode::CustomApi,
                TranslateProviderMode::LocalOllama,
                false,
                true,
                "关",
                "思考模式：关闭（点击开启）",
            ),
            (
                BackendMode::LocalOllama,
                TranslateProviderMode::FollowMain,
                true,
                true,
                "开",
                "思考模式：开启（点击关闭）",
            ),
            (
                BackendMode::CustomApi,
                TranslateProviderMode::FollowMain,
                true,
                false,
                "仅Ollama",
                "思考模式：仅本地 Ollama 可用",
            ),
            (
                BackendMode::LocalOllama,
                TranslateProviderMode::CustomApi,
                true,
                false,
                "仅Ollama",
                "思考模式：仅本地 Ollama 可用",
            ),
        ] {
            config.mode = main;
            config.translate.provider_mode = provider;
            config.translate.think = enabled;
            let view = View::from_draft(state.draft.as_ref().unwrap(), &config, None);
            assert_eq!(
                (view.think_supported, view.think_enabled),
                (supported, supported && enabled)
            );
            assert_eq!(tooltip_for(&view, target), tip);
            assert!(tooltip_for(&view, HoverTarget::Status).contains(&format!("思考：{status}（")));
            panel.view = Some(view);
            assert_eq!(panel.hover_at(point), Some(target));
            assert_eq!(
                panel.press_at(point).map(|(_, b, _)| b),
                supported.then_some(Button::Think)
            );
        }
    }

    struct RefinementFixture {
        bar: TranslateCoordinator,
        actions: Receiver<Action>,
        backend: Server,
        window: WindowKey,
        context: RimeContext,
    }

    impl RefinementFixture {
        fn new(delay: u64) -> Result<Self> {
            let backend = Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
            let mut config = GuiConfig {
                ollama_base_url: format!("http://{}", backend.server_addr()),
                ..Default::default()
            };
            config.translate.enabled = true;
            config.translate.think = true;
            config.translate.think_delay_ms = delay;
            config.translate.debounce_ms = 0;
            let (mut bar, actions) = test_coordinator(config);
            let window = foreground_window();
            let context = RimeContext {
                window_id: window.0,
                process_id: window.1,
                app: "test".into(),
                window_title: String::new(),
                peer_name: None,
            };
            bar.on_draft_changed(window, &context, &input("你好"), None);
            let shared = bar.shared.clone();
            bar.workers
                .push(thread::spawn(move || translation_loop(&shared)));
            Ok(Self {
                bar,
                actions,
                backend,
                window,
                context,
            })
        }

        fn fast_reply(&self) -> Result<()> {
            receive_chat(&self.backend, "你好", None)?.respond(Response::from_string(
                r#"{"message":{"content":"Hello"},"done":true}"#,
            ))?;
            Ok(())
        }

        fn thinking_stream(&self) -> Result<Box<dyn Write + Send>> {
            let mut writer = receive_chat(&self.backend, "你好", Some("Hello"))?.into_writer();
            write!(writer, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")?;
            writeln!(writer, "{}", r#"{"message":{"content":"<notes>tone"}}"#)?;
            writer.flush()?;
            Ok(writer)
        }

        fn view(&self, label: &str, text: &str) -> Result<View> {
            let until = Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(view) = self.bar.shared.view()
                    && view.status_label == label
                    && view.display_text() == text
                {
                    return Ok(view);
                }
                ensure!(Instant::now() < until, "missing translation state {label}");
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn receive_chat(backend: &Server, original: &str, draft: Option<&str>) -> Result<Request> {
        let receive = || {
            backend
                .recv_timeout(Duration::from_secs(5))?
                .context("missing Ollama request")
        };
        let ps = receive()?;
        assert_eq!(ps.url(), "/api/ps");
        ps.respond(Response::from_string("{}"))?;
        let mut chat = receive()?;
        assert_eq!(chat.url(), "/api/chat");
        let body: serde_json::Value = serde_json::from_reader(chat.as_reader())?;
        assert_eq!(body["think"], false);
        assert_eq!(
            body["options"]["num_predict"],
            if draft.is_some() { 512 } else { 256 }
        );
        let user =
            draft.map(|draft| format!("Source text:\n{original}\n\nDraft translation:\n{draft}"));
        assert_eq!(
            body["messages"][1]["content"],
            user.as_deref().unwrap_or(original)
        );
        Ok(chat)
    }

    #[test]
    fn fast_translation_stays_visible_until_refinement_streams_and_is_cached() -> Result<()> {
        let f = RefinementFixture::new(5000)?;
        f.fast_reply()?;
        let waiting = f.view("待精翻", "Hello")?;
        assert_eq!(waiting.status_kind, StatusKind::Ready);
        assert_eq!(waiting.footer_label(), "待精翻");
        assert!(waiting.send_enabled);
        let edited = f
            .bar
            .shared
            .state
            .lock()
            .unwrap()
            .draft
            .as_ref()
            .unwrap()
            .edited_at
            .unwrap();
        f.bar.shared.config.lock().unwrap().translate.think_delay_ms = 200;
        assert_eq!(f.view("待精翻", "Hello")?.generation, waiting.generation);
        let mut stream = f.thinking_stream()?;
        assert!(edited.elapsed() >= Duration::from_millis(200));
        let thinking = f.view("思考精翻中…", "Hello")?;
        assert_eq!(thinking.status_kind, StatusKind::Thinking);
        assert!(thinking.send_enabled);
        writeln!(
            stream,
            "{}",
            r#"{"message":{"content":"</notes>\n<translation>Good"}}"#
        )?;
        stream.flush()?;
        assert_eq!(
            f.view("精翻中…", "Good")?.status_kind,
            StatusKind::Streaming
        );
        writeln!(
            stream,
            "{}",
            r#"{"message":{"content":" morning!</translation>extra"},"done":true}"#
        )?;
        stream.flush()?;
        f.view("就绪", "Good morning!")?;
        f.bar
            .on_draft_changed(f.window, &f.context, &input("你好"), None);
        assert_ne!(
            f.view("就绪", "Good morning!")?.generation,
            waiting.generation
        );
        assert!(f.backend.try_recv()?.is_none());
        Ok(())
    }

    #[test]
    fn editing_while_thinking_disconnects_and_starts_a_new_fast_request() -> Result<()> {
        let f = RefinementFixture::new(200)?;
        f.fast_reply()?;
        let mut old_stream = f.thinking_stream()?;
        f.view("思考精翻中…", "Hello")?;
        f.bar
            .on_draft_changed(f.window, &f.context, &input("再见"), None);
        // The new draft must start while the old response still has no final frame.
        let new_chat = receive_chat(&f.backend, "再见", None)?;
        let until = Instant::now() + Duration::from_secs(2);
        while old_stream
            .write_all(b"{\"message\":{\"content\":\"more\"}}\n")
            .and_then(|_| old_stream.flush())
            .is_ok()
        {
            ensure!(
                Instant::now() < until,
                "old Ollama stream is still connected"
            );
            thread::sleep(Duration::from_millis(5));
        }
        new_chat.respond(Response::from_string(
            r#"{"message":{"content":"Goodbye"},"done":true}"#,
        ))?;
        f.view("待精翻", "Goodbye")?;
        Ok(())
    }

    #[test]
    fn truncated_refinement_falls_back_to_the_complete_fast_translation() -> Result<()> {
        let f = RefinementFixture::new(200)?;
        f.fast_reply()?;
        receive_chat(&f.backend, "你好", Some("Hello"))?.respond(Response::from_string(
            r#"{"message":{"content":"Good mor"},"done":true,"done_reason":"length"}"#,
        ))?;
        let view = f.view("就绪", "Hello")?;
        assert_eq!(view.status_kind, StatusKind::Ready);
        assert!(view.send_enabled);
        Ok(())
    }

    #[test]
    fn composing_freezes_active_translation_and_refinement_without_clearing_ready() {
        let mut config = GuiConfig::default();
        config.translate.enabled = true;
        let (bar, _) = test_coordinator(config.clone());
        let window = foreground_window();
        let context = RimeContext {
            window_id: window.0,
            process_id: window.1,
            app: "fixture".into(),
            window_title: String::new(),
            peer_name: None,
        };
        bar.on_draft_changed(window, &context, &input("你好"), None);
        {
            let mut state = bar.shared.state.lock().unwrap();
            state.draft.as_mut().unwrap().status = Translation::Translating("Hel".into());
            assert!(state.set_composing(true));
            assert!(!state.set_composing(true));
            assert!(matches!(
                state.draft.as_ref().unwrap().status,
                Translation::Debouncing
            ));
            let past = Instant::now() - Duration::from_secs(5);
            state.draft.as_mut().unwrap().edited_at = Some(past);
            assert!(state.set_composing(false));
            assert!(state.draft.as_ref().unwrap().edited_at.unwrap() > past);

            state.draft.as_mut().unwrap().status = Translation::Refining {
                base: "Hello".into(),
                phase: RefinePhase::Thinking,
            };
            assert!(state.set_composing(true));
            match &state.draft.as_ref().unwrap().status {
                Translation::Refining { base, phase } => {
                    assert_eq!(base, "Hello");
                    assert!(matches!(phase, RefinePhase::Waiting));
                }
                other => panic!("unexpected status: {:?}", other.sendable_text()),
            }
            assert!(state.set_composing(false));

            state.draft.as_mut().unwrap().status = Translation::Ready("Hello".into());
            assert!(state.set_composing(true));
            assert_eq!(
                state.draft.as_ref().unwrap().status.sendable_text(),
                Some("Hello")
            );
            assert!(state.set_composing(false));
        }
    }

    #[test]
    fn composing_prevents_translation_requests_until_selection_completes() -> Result<()> {
        let backend = Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
        let mut config = GuiConfig {
            ollama_base_url: format!("http://{}", backend.server_addr()),
            ..Default::default()
        };
        config.translate.enabled = true;
        config.translate.think = true;
        config.translate.think_delay_ms = 180;
        config.translate.debounce_ms = 0;
        let (mut bar, _actions) = test_coordinator(config);
        let window = foreground_window();
        let context = RimeContext {
            window_id: window.0,
            process_id: window.1,
            app: "test".into(),
            window_title: String::new(),
            peer_name: None,
        };
        bar.set_composing(true);
        bar.on_draft_changed(window, &context, &input("你好"), None);
        let shared = bar.shared.clone();
        bar.workers
            .push(thread::spawn(move || translation_loop(&shared)));
        thread::sleep(Duration::from_millis(120));
        assert!(backend.try_recv()?.is_none());

        bar.set_composing(false);
        receive_chat(&backend, "你好", None)?.respond(Response::from_string(
            r#"{"message":{"content":"Hello"},"done":true}"#,
        ))?;
        let until = Instant::now() + Duration::from_secs(3);
        while !bar
            .shared
            .view()
            .is_some_and(|v| v.status_label == "待精翻" && v.display_text() == "Hello")
        {
            ensure!(Instant::now() < until, "missing 待精翻 state");
            thread::sleep(Duration::from_millis(5));
        }

        // Candidate selection re-opens during the thinking delay -> refinement stays parked.
        bar.set_composing(true);
        thread::sleep(Duration::from_millis(240));
        assert!(backend.try_recv()?.is_none());

        bar.set_composing(false);
        receive_chat(&backend, "你好", Some("Hello"))?.respond(Response::from_string(
            r#"{"message":{"content":"Good morning!"},"done":true}"#,
        ))?;
        let until = Instant::now() + Duration::from_secs(3);
        while !bar
            .shared
            .view()
            .is_some_and(|v| v.status_label == "就绪" && v.display_text() == "Good morning!")
        {
            ensure!(Instant::now() < until, "missing 就绪 state");
            thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    #[test]
    fn sending_during_refinement_queues_the_complete_base_for_either_send_path() -> Result<()> {
        for mode in [
            TranslateEnterMode::Original,
            TranslateEnterMode::Translation,
        ] {
            let f = RefinementFixture::new(200)?;
            f.fast_reply()?;
            let mut stream = f.thinking_stream()?;
            writeln!(
                stream,
                "{}",
                r#"{"message":{"content":"</notes><translation>Good mor"}}"#
            )?;
            stream.flush()?;
            let view = f.view("精翻中…", "Good mor")?;
            f.bar.shared.config.lock().unwrap().translate.enter_mode = mode;
            let expected = if mode == TranslateEnterMode::Original {
                f.bar.shared.alternate(view.generation, mode);
                SendKind::Translation
            } else {
                f.bar
                    .request_send_translation(f.window, f.context.clone(), "你好".into(), None);
                SendKind::Automatic
            };
            assert!(
                matches!(f.actions.try_recv()?, Action::Send(g, kind) if g == view.generation && kind == expected)
            );
            let state = f.bar.shared.state.lock().unwrap();
            assert!(state.active_request.is_none());
            let draft = state.draft.as_ref().unwrap();
            assert!(draft.sending == Some(expected));
            assert_eq!(draft.status.sendable_text(), Some("Hello"));
        }
        Ok(())
    }

    #[test]
    fn pending_enter_sends_the_fast_result_without_starting_refinement() -> Result<()> {
        let f = RefinementFixture::new(200)?;
        let fast = receive_chat(&f.backend, "你好", None)?;
        f.bar.shared.config.lock().unwrap().translate.enter_mode = TranslateEnterMode::Translation;
        f.bar
            .request_send_translation(f.window, f.context.clone(), "你好".into(), None);
        fast.respond(Response::from_string(
            r#"{"message":{"content":"Hello"},"done":true}"#,
        ))?;
        assert!(matches!(
            f.actions.recv_timeout(Duration::from_secs(3))?,
            Action::Send(_, SendKind::Automatic)
        ));
        let state = f.bar.shared.state.lock().unwrap();
        assert!(
            matches!(&state.draft.as_ref().unwrap().status, Translation::Ready(text) if text == "Hello")
        );
        Ok(())
    }

    #[test]
    fn think_toggle_notifies_and_retranslates_the_same_draft() -> Result<()> {
        let backend = Server::http("127.0.0.1:0").map_err(|e| anyhow!("{e}"))?;
        let mut config = GuiConfig {
            ollama_base_url: format!("http://{}", backend.server_addr()),
            ..Default::default()
        };
        config.translate.enabled = true;
        config.translate.debounce_ms = 0;
        config.translate.provider_mode = TranslateProviderMode::CustomApi;
        let (mut bar, actions) = test_coordinator(config);
        let window = foreground_window();
        let context = RimeContext {
            window_id: window.0,
            process_id: window.1,
            app: "test".into(),
            window_title: String::new(),
            peer_name: None,
        };
        bar.on_draft_changed(window, &context, &input("你好"), None);
        let generation = || bar.shared.state.lock().unwrap().generation;
        bar.shared.toggle_think(generation());
        assert!(!bar.shared.config.lock().unwrap().translate.think);
        assert!(matches!(actions.try_recv(), Err(mpsc::TryRecvError::Empty)));
        {
            let mut config = bar.shared.config.lock().unwrap();
            config.translate.provider_mode = TranslateProviderMode::LocalOllama;
            config.translate.local_model = "fixture".into();
        }
        bar.on_draft_changed(window, &context, &input("你好"), None);
        let shared = Arc::clone(&bar.shared);
        bar.workers
            .push(thread::spawn(move || translation_loop(&shared)));
        let (changed, changes) = mpsc::channel();
        let shared = Arc::clone(&bar.shared);
        bar.workers.push(thread::spawn(move || {
            action_loop(
                &shared,
                0,
                actions,
                None,
                Some(Arc::new(move |v| changed.send(v).unwrap())),
                None,
                None,
            )
        }));
        let timeout = Duration::from_secs(5);
        for (index, enabled) in [false, true, false].into_iter().enumerate() {
            if index != 0 {
                bar.shared.config.lock().unwrap().translate.debounce_ms = 60_000;
                let old = generation();
                bar.shared.toggle_think(old);
                bar.shared.toggle_think(old); // stale button-up
                assert_eq!(changes.recv_timeout(timeout)?, enabled);
                assert!(changes.try_recv().is_err());
            }
            let chat = receive_chat(&backend, "你好", enabled.then_some("Hello 0"))?;
            let reply = format!("Hello {index}");
            chat.respond(Response::from_string(
                serde_json::json!({"message":{"content":reply}, "done":true}).to_string(),
            ))?;
            let until = Instant::now() + timeout;
            loop {
                if bar.shared.view().is_some_and(|v| {
                    v.status_kind == StatusKind::Ready && v.display_text() == reply
                }) {
                    break;
                }
                ensure!(Instant::now() < until, "expected the new translation");
                thread::sleep(Duration::from_millis(5));
            }
        }
        Ok(())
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
    fn hidden_weasel_keeps_placement_only_for_its_session_and_window() {
        let now = Instant::now();
        let later = now + Duration::from_secs(300);
        let windows = [WeaselWindow {
            hwnd: hwnd(2),
            rect: rect(55, 180, 300, 225),
        }];
        let mut anchor = None;
        let place = |a: &Option<WeaselAnchor>| {
            default_placement(
                rect(0, 0, 800, 600),
                placement_anchor(a.as_ref(), None, None),
                rect(0, 0, 800, 600),
                (340, 90),
                8,
                110,
            )
        };
        for (session, window) in [(2, (1, 2)), (1, (3, 4))] {
            assert_eq!(
                observe_weasel(&windows, &mut anchor, 1, (1, 2), now),
                Some(hwnd(2))
            );
            let live = place(&anchor);
            assert_eq!(observe_weasel(&[], &mut anchor, 1, (1, 2), later), None);
            assert_eq!(place(&anchor), live);
            assert!(!anchor.as_ref().unwrap().live);
            observe_weasel(&[], &mut anchor, session, window, later);
            assert!(anchor.is_none());
            assert_ne!(place(&anchor), live);
        }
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
        let primary = observe_weasel(&windows, &mut None, 1, (1, 2), Instant::now());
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
        position_window(bar.0, outside, primary, true)?;
        assert!(unsafe { IsWindowVisible(bar.0) }.as_bool());
        assert!(is_above(main.0, bar.0));
        position_window(bar.0, outside, Some(status.0), false)?;
        assert!(is_above(status.0, bar.0));
        let resized = rect(
            outside.left,
            outside.top,
            outside.right + 20,
            outside.bottom - 40,
        );
        position_window(bar.0, resized, None, false)?;
        assert!(is_above(status.0, bar.0));
        Ok(())
    }

    #[test]
    fn hud_uses_nonactivating_styles_and_shuts_down() -> Result<()> {
        let config = Arc::new(Mutex::new(GuiConfig::default()));
        let (commit, receive) = mpsc::channel();
        let bar = TranslateCoordinator::new(
            config,
            Arc::default(),
            commit,
            Arc::default(),
            RimeContextSources::default(),
            None,
            None,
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
        let mut windows = [HWND::default(); 2];
        unsafe extern "system" fn find_popups(window: HWND, param: LPARAM) -> BOOL {
            let mut name = [0; 64];
            let len = unsafe { GetClassNameW(window, &mut name) };
            let windows = unsafe { &mut *(param.0 as *mut [HWND; 2]) };
            for (slot, class) in windows.iter_mut().zip([TOOLTIP_CLASS, MENU_CLASS]) {
                if &name[..len as usize] == unsafe { class.as_wide() } {
                    *slot = window;
                }
            }
            BOOL(1)
        }
        let _ = unsafe {
            EnumThreadWindows(
                thread,
                Some(find_popups),
                LPARAM((&raw mut windows) as isize),
            )
        };
        let [tip, menu] = windows;
        assert!(!menu.is_invalid());
        let menu_style = WINDOW_EX_STYLE(unsafe { GetWindowLongPtrW(menu, GWL_EXSTYLE) } as u32);
        assert!(menu_style.contains(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST));
        assert_eq!(
            unsafe { SendMessageW(menu, WM_MOUSEACTIVATE, None, None) }.0,
            MA_NOACTIVATE as isize
        );
        assert_eq!(
            unsafe { SendMessageW(menu, WM_NCHITTEST, None, None) }.0,
            HTCLIENT as isize
        );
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
        assert!(!unsafe { IsWindow(Some(menu)) }.as_bool());
        let instance = HINSTANCE(unsafe { GetModuleHandleW(PCWSTR::null())? }.0);
        for class in [CLASS, TOOLTIP_CLASS, MENU_CLASS] {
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
        let bar = bar_class.create(&hud, WS_EX_LAYERED)?;
        let tip = tip_class.create(&hud, WS_EX_TRANSPARENT)?;
        hud.tooltip.set(tip.0);
        let mut view = view_with_body(&"测试正文\n".repeat(12));
        view.think_supported = false;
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
        mouse(WM_LBUTTONDOWN, layout.think);
        assert!(!hud.panel.borrow().interacting());
        for area in [layout.body, layout.status, layout.bounds] {
            mouse(WM_LBUTTONDOWN, area);
            assert!(hud.panel.borrow().drag.is_some());
            release_capture(bar.0);
            assert!(!hud.panel.borrow().interacting());
        }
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
        assert!(!unsafe { IsWindowVisible(tip.0) }.as_bool());
        hud.panel.borrow_mut().hover_since = Some(Instant::now() - TOOLTIP_DELAY);
        hud.update_tooltip();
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
        assert!(panel.weasel_anchor.is_none());
        Ok(())
    }

    #[test]
    fn pause_menu_handles_hover_selection_placement_and_draft_changes() -> Result<()> {
        let (model, _actions, window, context) = pause_fixture();
        let hud = Hud::new(model.shared.clone());
        let instance = HINSTANCE(unsafe { GetModuleHandleW(PCWSTR::null())? }.0);
        let bar_class =
            WindowClass::register(instance, w!("TranslatePauseBarTest"), Some(window_proc))?;
        let menu_class =
            WindowClass::register(instance, w!("TranslatePauseMenuTest"), Some(menu_proc))?;
        let bar = bar_class.create(&hud, WS_EX_LAYERED)?;
        let popup = menu_class.create(&hud, WINDOW_EX_STYLE(0))?;
        hud.menu_window.set(popup.0);
        let work =
            work_area(unsafe { MonitorFromWindow(bar.0, MONITOR_DEFAULTTONEAREST) }).unwrap();
        let mut view = view_with_body("Hello");
        view.target.window.0 = bar.0.0 as u64;
        let visible = || unsafe { IsWindowVisible(popup.0) }.as_bool();
        for (index, (option, _)) in MENU_ITEMS.into_iter().enumerate() {
            model.shared.pause.lock().unwrap().resume_all();
            model.on_draft_changed(window, &context, &input("你好"), None);
            view.generation = model.shared.state.lock().unwrap().generation;
            let y = if index == 0 { work.top } else { work.bottom };
            view.pinned_position = Some((work.left, y));
            hud.update_view(bar.0, Some(view.clone()));
            hud.toggle_menu(bar.0);
            assert!(visible());
            let menu = hud.panel.borrow().menu.unwrap();
            let card = hud.panel.borrow().rect.unwrap();
            assert!(menu.bounds.left >= work.left && menu.bounds.right <= work.right);
            if index == 0 {
                assert_eq!(menu.bounds.top, card.bottom);
            } else {
                assert_eq!(menu.bounds.bottom, card.top);
            }
            assert!(menu.hit(POINT { x: 0, y: 0 }).is_none());
            let (_, _, row) = menu.rows().nth(index).unwrap();
            let point = POINT {
                x: row.left + 4,
                y: (row.top + row.bottom) / 2,
            };
            let lp = LPARAM(((point.y << 16) | point.x) as isize);
            unsafe { SendMessageW(popup.0, WM_MOUSEMOVE, None, Some(lp)) };
            let menu = hud.panel.borrow().menu.unwrap();
            assert_eq!(menu.hovered, Some(option));
            let mut surface = DibSurface::new(
                menu.bounds.right - menu.bounds.left,
                menu.bounds.bottom - menu.bounds.top,
            );
            for palette in [ThemePalette::LIGHT, ThemePalette::DARK] {
                menu.paint(&mut surface, palette, false);
                let color = if option == PauseOption::Permanent {
                    palette.close_hover_bg
                } else {
                    palette.active_tint_bg
                };
                assert_eq!(unsafe { GetPixel(surface.dc, point.x, point.y) }, color);
            }
            unsafe { SendMessageW(popup.0, WM_LBUTTONUP, None, Some(lp)) };
            assert!(!visible());
            assert!(hud.panel.borrow().view.is_none());
            let pause = model.shared.pause.lock().unwrap().snapshot();
            assert_eq!(
                pause.muted_dialog_count,
                usize::from(option == PauseOption::ThisDialog)
            );
            assert_eq!(pause.session_paused, option == PauseOption::UntilRestart);
            assert_eq!(
                model.shared.config.lock().unwrap().translate.enabled,
                option != PauseOption::Permanent
            );
        }
        hud.update_view(bar.0, Some(view.clone()));
        hud.toggle_menu(bar.0);
        hud.toggle_menu(bar.0);
        assert!(!visible());
        hud.toggle_menu(bar.0);
        view.generation += 1;
        hud.update_view(bar.0, Some(view));
        assert!(!visible());
        hud.toggle_menu(bar.0);
        unsafe { SendMessageW(bar.0, WM_MOUSEWHEEL, None, None) };
        assert!(!visible());
        hud.toggle_menu(bar.0);
        hud.update_view(bar.0, None);
        assert!(!visible());
        Ok(())
    }

    #[test]
    fn status_distinguishes_thinking_streaming_pending_sending_and_error() {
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
        state.set_draft(target, context, &input("你好"), &config);
        let mut draft = state.draft.unwrap();
        let view = |d: &Draft| View::from_draft(d, &config, None);
        assert_eq!(view(&draft).display_text(), "翻译中…");
        let full = "长译文".repeat(2500);
        draft.status = Translation::Thinking;
        assert_eq!(view(&draft).status_label, "思考中…");
        assert_eq!(view(&draft).status_kind, StatusKind::Thinking);
        assert_eq!(view(&draft).display_text(), "思考中…");
        assert!(!view(&draft).send_enabled);
        draft.status = Translation::Translating(full.clone());
        assert_eq!(view(&draft).body, full);
        assert_eq!(view(&draft).status_kind, StatusKind::Streaming);
        draft.pending_auto_send = Some(draft.generation);
        assert!(view(&draft).status_label.ends_with("待发送"));
        assert_eq!(view(&draft).body, full);
        draft.sending = Some(SendKind::Original);
        draft.pending_auto_send = None;
        assert_eq!(view(&draft).status_label, "正在发送原文…");
        assert_eq!(view(&draft).display_text(), "正在发送原文…");
        draft.sending = Some(SendKind::Translation);
        assert_eq!(view(&draft).display_text(), "正在发送译文…");
        draft.send_error = Some("目标输入框已改变".into());
        let failed = view(&draft);
        assert_eq!(failed.status_kind, StatusKind::Failed);
        assert_eq!(failed.body, "目标输入框已改变");
        assert_eq!(failed.status_label, "发送失败");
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
        state.set_draft(target, context.clone(), &input("你好"), &config);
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
                let result = translate_with_agent_draft(
                    &request.agent,
                    request_config,
                    "你好",
                    None,
                    |_| panic!("server has not sent any translation"),
                );
                let _ = request.finished.send(result);
            });
            let (mut waiting, _) = backend.accept()?;
            waiting.set_read_timeout(Some(Duration::from_secs(2)))?;
            assert_eq!(waiting.peek(&mut [0])?, 1);
            state.set_draft(target, context, &input("你好！"), &config);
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

    #[test]
    fn translation_cache_clears_when_disabled_or_privacy_lock_activates() {
        let mut config = GuiConfig::default();
        config.translate.enabled = true;
        let (bar, _) = test_coordinator(config.clone());
        let tag = provider_tag(&config, false);
        {
            let mut state = bar.shared.state.lock().unwrap();
            state
                .cache
                .insert(TranslateTarget::English, tag, "你好".into(), "Hello".into());
            assert!(!state.cache.is_empty());
            state.refresh_with_lock(&config, true);
            assert!(state.cache.is_empty());

            state
                .cache
                .insert(TranslateTarget::English, tag, "再见".into(), "Bye".into());
            assert!(!state.cache.is_empty());
        }
        bar.set_privacy_locked(false);
        bar.set_privacy_locked(true);
        assert!(bar.shared.state.lock().unwrap().cache.is_empty());

        {
            let mut state = bar.shared.state.lock().unwrap();
            state.cache.insert(
                TranslateTarget::English,
                tag,
                "早安".into(),
                "Morning".into(),
            );
            assert!(!state.cache.is_empty());
            let mut disabled = config;
            disabled.translate.enabled = false;
            state.refresh_with_lock(&disabled, false);
            assert!(state.cache.is_empty());
        }
    }

    #[test]
    fn target_language_gating_skips_matching_drafts_and_clears_on_config_change() {
        let mut config = GuiConfig::default();
        config.translate.enabled = true;
        config.translate.enter_mode = TranslateEnterMode::Translation;
        config.translate.target = TranslateTarget::English;
        let (bar, _) = test_coordinator(config);
        let window = foreground_window();
        let context = RimeContext {
            window_id: window.0,
            process_id: window.1,
            app: "test".into(),
            window_title: String::new(),
            peer_name: None,
        };
        bar.on_draft_changed(window, &context, &input("Hello, world!"), None);
        assert!(bar.shared.state.lock().unwrap().draft.is_none());
        assert!(!bar.should_intercept_enter(window, &context, "Hello, world!"));

        bar.on_draft_changed(window, &context, &input("你好"), None);
        assert!(bar.shared.view().is_some());
        bar.shared.config.lock().unwrap().translate.target = TranslateTarget::Chinese;
        assert!(bar.shared.view().is_none());
        assert!(bar.shared.state.lock().unwrap().draft.is_none());

        bar.shared.config.lock().unwrap().translate.target = TranslateTarget::Japanese;
        bar.on_draft_changed(window, &context, &input("你好"), None);
        assert!(bar.shared.view().is_some());
        bar.on_draft_changed(window, &context, &input("こんにちは"), None);
        assert!(bar.shared.state.lock().unwrap().draft.is_none());
    }

    #[test]
    fn view_clears_draft_on_focus_peer_title_privacy_or_post_draft_empty_buffer() {
        use typeriary_poc_capture_win::core::{Access, ContextSnapshot, FocusTextScope};

        let mut config = GuiConfig::default();
        config.translate.enabled = true;
        config.translate.target = TranslateTarget::English;
        let (bar, _) = test_coordinator(config);
        let window = foreground_window();
        let sources = bar.shared.sources.clone();
        let make_ctx = |peer: Option<&str>, title: &str| RimeContext {
            window_id: window.0,
            process_id: window.1,
            app: "editor.exe".into(),
            window_title: title.into(),
            peer_name: peer.map(str::to_owned),
        };
        let make_snap = |peer: Option<&str>, title: &str| ContextSnapshot {
            window_id: window.0,
            process_id: window.1,
            process_name: "editor.exe".into(),
            window_title: title.into(),
            peer_name: peer.map(str::to_owned),
            access: Access::Normal,
            ..Default::default()
        };
        let publish = |snap: &ContextSnapshot,
                       editable: Option<(u64, &str)>,
                       scope_id: Option<u64>,
                       scope: Option<FocusTextScope>,
                       at: Instant| {
            sources.publish_uia(snap, at);
            sources.publish_uia_scope(snap, editable, scope_id, scope, at);
        };

        // 1. Stale empty sample observed before draft.created_at does NOT clear.
        let before = Instant::now() - Duration::from_millis(20);
        let snap_a = make_snap(None, "Chat A");
        publish(
            &snap_a,
            Some((7, "")),
            Some(7),
            Some(FocusTextScope {
                editable: true,
                ..Default::default()
            }),
            before,
        );
        let ctx_a = make_ctx(None, "Chat A");
        bar.on_draft_changed(window, &ctx_a, &input("你好"), None);
        assert!(bar.shared.view().is_some());

        // 2. Suppressed empty sample after draft.created_at does NOT clear.
        let now = Instant::now();
        sources.suppress_uia_edit(window, Some(now + Duration::from_millis(50)));
        publish(
            &snap_a,
            Some((7, "")),
            Some(7),
            Some(FocusTextScope {
                editable: true,
                ..Default::default()
            }),
            now,
        );
        assert!(bar.shared.view().is_some());

        // 3. After suppression ends, fresh empty sample clears.
        thread::sleep(Duration::from_millis(65));
        let after = Instant::now();
        publish(
            &snap_a,
            Some((7, "")),
            Some(7),
            Some(FocusTextScope {
                editable: true,
                ..Default::default()
            }),
            after,
        );
        assert!(bar.shared.view().is_none());

        // 4. Fresh UIA changing focused_control clears view (even with text_scope: None).
        publish(
            &snap_a,
            Some((7, "你好")),
            Some(7),
            Some(FocusTextScope {
                editable: true,
                current_line: Some("你好".into()),
                ..Default::default()
            }),
            after,
        );
        bar.on_draft_changed(window, &ctx_a, &input("你好"), None);
        assert!(bar.shared.view().is_some());
        publish(&snap_a, None, Some(99), None, Instant::now());
        assert!(bar.shared.view().is_none());

        // 5. Dirty/unread badges keep the draft, while a different dialog title clears.
        publish(
            &snap_a,
            Some((7, "你好")),
            Some(7),
            Some(FocusTextScope {
                editable: true,
                current_line: Some("你好".into()),
                ..Default::default()
            }),
            Instant::now(),
        );
        bar.on_draft_changed(window, &ctx_a, &input("你好"), None);
        assert!(bar.shared.view().is_some());
        publish(&make_snap(None, "(1) * Chat A"), Some((7, "你好")), Some(7), None, Instant::now());
        assert!(bar.shared.view().is_some());
        publish(&make_snap(None, "Chat B"), Some((7, "你好")), Some(7), None, Instant::now());
        assert!(bar.shared.view().is_none());

        // 6. Peer change (Some -> Some and Some -> None) clears.
        let snap_p1 = make_snap(Some("甲"), "WeChat");
        let ctx_p1 = make_ctx(Some("甲"), "WeChat");
        sources.publish_wechat(window, Some("甲".into()));
        publish(&snap_p1, Some((7, "你好")), Some(7), None, Instant::now());
        bar.on_draft_changed(window, &ctx_p1, &input("你好"), None);
        assert!(bar.shared.view().is_some());
        sources.publish_wechat(window, Some("乙".into()));
        publish(&make_snap(Some("乙"), "WeChat"), Some((7, "你好")), Some(7), None, Instant::now());
        assert!(bar.shared.view().is_none());

        sources.publish_wechat(window, Some("甲".into()));
        publish(&snap_p1, Some((7, "你好")), Some(7), None, Instant::now());
        bar.on_draft_changed(window, &ctx_p1, &input("你好"), None);
        assert!(bar.shared.view().is_some());
        sources.publish_wechat(window, None);
        publish(&make_snap(None, "WeChat"), Some((7, "你好")), Some(7), None, Instant::now());
        assert!(bar.shared.view().is_none());

        // 7. privacy_denied clears.
        publish(&snap_a, Some((7, "你好")), Some(7), None, Instant::now());
        bar.on_draft_changed(window, &ctx_a, &input("你好"), None);
        assert!(bar.shared.view().is_some());
        sources.publish_uia(
            &ContextSnapshot {
                access: Access::BlockedPassword,
                ..snap_a
            },
            Instant::now(),
        );
        assert!(bar.shared.view().is_none());
    }

    #[test]
    fn numeric_and_punct_drafts_do_not_trigger_translation() {
        let mut config = GuiConfig::default();
        config.translate.enabled = true;
        config.translate.enter_mode = TranslateEnterMode::Translation;
        let (bar, _) = test_coordinator(config);
        let window = foreground_window();
        let context = RimeContext {
            window_id: window.0,
            process_id: window.1,
            app: "test".into(),
            window_title: String::new(),
            peer_name: None,
        };
        let numeric_drafts = [
            "12345",
            "3.14!",
            "2026-12-19",
            "1,000.50",
            "１２３，４５６！",
            "12:30",
            "100%",
        ];
        for target in [
            TranslateTarget::AutoZhEn,
            TranslateTarget::English,
            TranslateTarget::Chinese,
        ] {
            bar.shared.config.lock().unwrap().translate.target = target;
            for text in numeric_drafts {
                bar.on_draft_changed(window, &context, &input(text), None);
                assert!(
                    bar.shared.state.lock().unwrap().draft.is_none(),
                    "expected no draft for {text:?} -> {target:?}"
                );
                assert!(
                    bar.shared.view().is_none(),
                    "expected hidden view for {text:?} -> {target:?}"
                );
                assert!(
                    !bar.should_intercept_enter(window, &context, text),
                    "expected no enter intercept for {text:?} -> {target:?}"
                );
            }
        }

        bar.shared.config.lock().unwrap().translate.target = TranslateTarget::English;
        bar.on_draft_changed(window, &context, &input("你好"), None);
        assert!(bar.shared.view().is_some());
        bar.on_draft_changed(window, &context, &input("123.45!"), None);
        assert!(bar.shared.state.lock().unwrap().draft.is_none());
        assert!(bar.shared.view().is_none());

        bar.on_draft_changed(window, &context, &input("3点开会"), None);
        assert!(bar.shared.view().is_some());
    }

    #[test]
    fn pure_digit_translation_fallback_closes_bar_without_breaking_digit_prefixed_streams()
    -> Result<()> {
        let window = foreground_window();
        let context = RimeContext {
            window_id: window.0,
            process_id: window.1,
            app: "test".into(),
            window_title: String::new(),
            peer_name: None,
        };

        // 1. Shared::view() and should_intercept_enter() auto-clear Ready and Refining pure digits.
        let mut config = GuiConfig::default();
        config.translate.enabled = true;
        config.translate.enter_mode = TranslateEnterMode::Translation;
        config.translate.target = TranslateTarget::English;
        let (bar, _) = test_coordinator(config.clone());

        bar.on_draft_changed(window, &context, &input("一二三"), None);
        bar.shared.state.lock().unwrap().draft.as_mut().unwrap().status =
            Translation::Ready("12345".into());
        assert!(!bar.should_intercept_enter(window, &context, "一二三"));
        assert!(bar.shared.view().is_none());
        assert!(bar.shared.state.lock().unwrap().draft.is_none());

        bar.on_draft_changed(window, &context, &input("一二三"), None);
        bar.shared.state.lock().unwrap().draft.as_mut().unwrap().status = Translation::Refining {
            base: " １２３ ４５６ ".into(),
            phase: RefinePhase::Waiting,
        };
        assert!(!bar.should_intercept_enter(window, &context, "一二三"));
        assert!(bar.shared.view().is_none());
        assert!(bar.shared.state.lock().unwrap().draft.is_none());

        // 2. Cached restore (EditableSelection -> EditableCurrentLine) clears when cache holds pure digits.
        let target = FocusTarget::capture(window, None);
        let selection_payload = TranslatePayload {
            kind: TranslateScopeKind::EditableSelection,
            text: "一二三".into(),
            full_text: Some("一二三".into()),
            multiline: false,
        };
        let mut state = bar.shared.state.lock().unwrap();
        let tag = provider_tag(&config, false);
        state
            .cache
            .insert(TranslateTarget::English, tag, "一二三".into(), "123".into());
        state.set_draft(target, context.clone(), &selection_payload, &config);
        assert!(state.draft.is_some());
        state.set_draft(target, context.clone(), &input("一二三"), &config);
        assert!(state.draft.is_none());
        drop(state);

        // 3. Fast-only live translation returning pure digits clears draft and suppresses auto-send.
        {
            let backend = Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
            let mut config = GuiConfig {
                ollama_base_url: format!("http://{}", backend.server_addr()),
                ..Default::default()
            };
            config.translate.enabled = true;
            config.translate.enter_mode = TranslateEnterMode::Translation;
            config.translate.target = TranslateTarget::English;
            config.translate.think = false;
            config.translate.debounce_ms = 0;
            let (mut bar, actions) = test_coordinator(config);
            bar.on_draft_changed(window, &context, &input("一二三"), None);
            let generation = bar.shared.state.lock().unwrap().draft.as_ref().unwrap().generation;
            bar.shared
                .state
                .lock()
                .unwrap()
                .draft
                .as_mut()
                .unwrap()
                .pending_auto_send = Some(generation);
            let shared = bar.shared.clone();
            bar.workers
                .push(thread::spawn(move || translation_loop(&shared)));
            receive_chat(&backend, "一二三", None)?.respond(Response::from_string(
                r#"{"message":{"content":"123"},"done":true}"#,
            ))?;
            let until = Instant::now() + Duration::from_secs(3);
            loop {
                if bar.shared.state.lock().unwrap().draft.is_none() {
                    break;
                }
                ensure!(Instant::now() < until, "expected fast pure-digit draft to clear");
                thread::sleep(Duration::from_millis(5));
            }
            assert!(bar.shared.view().is_none());
            assert!(actions.try_recv().is_err());
        }

        // 4. Two-stage refinement returning pure digits clears the draft.
        {
            let backend = Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
            let mut config = GuiConfig {
                ollama_base_url: format!("http://{}", backend.server_addr()),
                ..Default::default()
            };
            config.translate.enabled = true;
            config.translate.target = TranslateTarget::English;
            config.translate.think = true;
            config.translate.think_delay_ms = 0;
            config.translate.debounce_ms = 0;
            let (mut bar, _) = test_coordinator(config);
            bar.on_draft_changed(window, &context, &input("一二三"), None);
            let shared = bar.shared.clone();
            bar.workers
                .push(thread::spawn(move || translation_loop(&shared)));
            receive_chat(&backend, "一二三", None)?.respond(Response::from_string(
                r#"{"message":{"content":"one two three"},"done":true}"#,
            ))?;
            receive_chat(&backend, "一二三", Some("one two three"))?.respond(
                Response::from_string(
                    r#"{"message":{"content":"<translation>123</translation>"},"done":true}"#,
                ),
            )?;
            let until = Instant::now() + Duration::from_secs(3);
            loop {
                if bar.shared.state.lock().unwrap().draft.is_none() {
                    break;
                }
                ensure!(
                    Instant::now() < until,
                    "expected refined pure-digit draft to clear"
                );
                thread::sleep(Duration::from_millis(5));
            }
            assert!(bar.shared.view().is_none());
        }

        // 5. Streaming digit-prefixed sentence does NOT close mid-stream and finishes Ready.
        {
            let backend = Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
            let mut config = GuiConfig {
                ollama_base_url: format!("http://{}", backend.server_addr()),
                ..Default::default()
            };
            config.translate.enabled = true;
            config.translate.target = TranslateTarget::English;
            config.translate.think = false;
            config.translate.debounce_ms = 0;
            let (mut bar, _) = test_coordinator(config);
            bar.on_draft_changed(window, &context, &input("3点开会"), None);
            let shared = bar.shared.clone();
            bar.workers
                .push(thread::spawn(move || translation_loop(&shared)));
            let mut writer = receive_chat(&backend, "3点开会", None)?.into_writer();
            write!(writer, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")?;
            writeln!(writer, "{{\"message\":{{\"content\":\"3\"}}}}")?;
            writer.flush()?;
            let until = Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(view) = bar.shared.view()
                    && view.display_text() == "3"
                {
                    break;
                }
                ensure!(
                    Instant::now() < until,
                    "expected digit-prefixed partial stream to remain visible"
                );
                thread::sleep(Duration::from_millis(5));
            }
            writeln!(
                writer,
                "{{\"message\":{{\"content\":\" PM meeting\"}},\"done\":true}}"
            )?;
            writer.flush()?;
            drop(writer);
            let until = Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(view) = bar.shared.view()
                    && view.status_label == "就绪"
                    && view.display_text() == "3 PM meeting"
                {
                    break;
                }
                ensure!(
                    Instant::now() < until,
                    "expected digit-prefixed stream to finish Ready"
                );
                thread::sleep(Duration::from_millis(5));
            }
        }
        Ok(())
    }
}
