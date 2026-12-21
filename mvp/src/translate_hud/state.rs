use std::{
    mem::size_of,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use typeriary_poc_hud_win::{
    inject::InjectError,
    win_clipboard::{
        ClipboardSwap, DEFAULT_RESTORE_DELAY, copy_unicode_text, flush_pending_restore,
    },
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, RECT, WPARAM},
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
            KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY, VK_A, VK_CONTROL, VK_LWIN, VK_MENU,
            VK_RETURN, VK_RWIN, VK_SHIFT, VK_V,
        },
        WindowsAndMessaging::{IsIconic, PostMessageW, WM_CLOSE},
    },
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

use super::{
    TOOL_COUNT, TranslatePauseSnapshot, WM_DRAFT_CHANGED, WM_THEME_REFRESH, hwnd,
    placement::{overlap_area, weasel_candidate_visible, window_anchor_rect},
    window::hud_loop,
};

pub(super) const BUTTONS: [Button; TOOL_COUNT] = [
    Button::Think,
    Button::Mode,
    Button::Pin,
    Button::Send,
    Button::Pause,
    Button::Close,
];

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
pub(super) enum PauseOption {
    ThisDialog,
    UntilRestart,
    Permanent,
}

pub(super) type EnabledChange = Arc<dyn Fn(bool) + Send + Sync>;
pub(super) type ModeChange = Arc<dyn Fn(TranslateEnterMode) + Send + Sync>;
pub(super) type ThinkChange = Arc<dyn Fn(bool) + Send + Sync>;
pub(super) type PinChange = Arc<dyn Fn(Option<(i32, i32)>) + Send + Sync>;

#[derive(Default)]
pub(super) struct ActionCallbacks {
    pub on_enter_mode_change: Option<ModeChange>,
    pub on_think_change: Option<ThinkChange>,
    pub on_pin_change: Option<PinChange>,
    pub on_enabled_change: Option<EnabledChange>,
}

pub struct TranslateCoordinator {
    pub(super) shared: Arc<Shared>,
    pub(super) window: usize,
    pub(super) hud: Option<JoinHandle<()>>,
    pub(super) workers: Vec<JoinHandle<()>>,
}

pub(super) struct Shared {
    pub pause: Arc<Mutex<TranslatePauseState>>,
    pub config: Arc<Mutex<GuiConfig>>,
    pub commit_tx: Sender<NewCommit>,
    pub deduper: Arc<Mutex<RecentRimeDeduper>>,
    pub sources: RimeContextSources,
    pub blocked_processes: Vec<String>,
    pub adapters_path: Option<PathBuf>,
    pub theme_data_dir: Mutex<Option<PathBuf>>,
    pub theme_registry: Mutex<Option<Arc<Mutex<crate::theme::ThemeRegistry>>>>,
    pub privacy_locked: Arc<AtomicBool>,
    pub hud_window: AtomicUsize,
    pub hud_dirty: AtomicBool,
    pub state: Mutex<State>,
    pub wake: Condvar,
    pub actions: Sender<Action>,
    pub action_agent: Mutex<Option<ureq::Agent>>,
    pub stopped: AtomicBool,
    pub injecting: AtomicBool,
    pub reset_composer: Mutex<Option<(RimeContext, Option<usize>)>>,
}

#[derive(Default)]
pub(super) struct State {
    pub generation: u64,
    pub draft: Option<Draft>,
    pub temporary_position: Option<(i32, i32)>,
    pub active_request: Option<Arc<DraftRequest>>,
    pub cache: TranslationCache,
    pub was_privacy_locked: bool,
    pub composing: bool,
}

type DraftResult = std::result::Result<StreamResult, StreamError>;

pub(super) struct DraftRequest {
    pub agent: ureq::Agent,
    pub finished: Sender<DraftResult>,
}

impl DraftRequest {
    pub(super) fn new(config: &GuiConfig) -> (Arc<Self>, Receiver<DraftResult>) {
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
pub(super) struct Draft {
    pub generation: u64,
    pub session: u64,
    pub target: FocusTarget,
    pub uia_control: Option<u64>,
    pub dialog_title: Option<String>,
    pub context: RimeContext,
    pub original: String,
    pub scope: TranslateScopeKind,
    pub full_original: Option<String>,
    pub multiline: bool,
    pub copied_feedback_until: Option<Instant>,
    pub settings: Settings,
    pub created_at: Instant,
    // None requests an immediate translation after a language, model or thinking-mode change.
    pub edited_at: Option<Instant>,
    pub status: Translation,
    pub pending_auto_send: Option<u64>,
    pub sending: Option<SendKind>,
    pub send_error: Option<String>,
    pub closed: bool,
}

impl Draft {
    pub(super) fn full_original(&self) -> Option<&str> {
        self.full_original
            .as_deref()
            .filter(|text| is_translatable_uia_buffer(text))
    }

    pub(super) fn can_send_full(&self) -> bool {
        self.scope != TranslateScopeKind::ReadOnlySelection && self.full_original().is_some()
    }

    pub(super) fn can_intercept_enter(&self) -> bool {
        self.scope == TranslateScopeKind::EditableCurrentLine && self.can_send_full()
    }

    pub(super) fn main_button(&self) -> Button {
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

    pub(super) fn scope_label(&self) -> &'static str {
        match self.scope {
            TranslateScopeKind::ReadOnlySelection => "划词",
            TranslateScopeKind::EditableSelection => "选区",
            TranslateScopeKind::EditableCurrentLine if self.multiline => "当前行",
            TranslateScopeKind::EditableCurrentLine => "",
        }
    }

    pub(super) fn cached_full(
        &self,
        cache: &TranslationCache,
        config: &GuiConfig,
    ) -> Option<String> {
        let (tags, start) = translation_provider_tags(config);
        let tags = &tags[start..];
        resolve_cached_full_translation(cache, self.settings.language, tags, self.full_original()?)
    }

    pub(super) fn cached_preview(&self, cache: &TranslationCache, config: &GuiConfig) -> bool {
        let (tags, start) = translation_provider_tags(config);
        let tags = &tags[start..];
        cache.contains(self.settings.language, tags, &self.original)
    }

    pub(super) fn send_kind(&self, button: Button, mode: TranslateEnterMode) -> Option<SendKind> {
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
pub(super) struct Settings {
    pub language: TranslateTarget,
    pub base_provider: u64,
    pub think: bool,
    pub think_delay_ms: u64,
    pub debounce_ms: u64,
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
pub(super) enum RefinePhase {
    Waiting,
    Thinking,
    Streaming(String),
}

#[derive(Clone)]
pub(super) enum Translation {
    Debouncing,
    Thinking,
    Translating(String),
    Refining { base: String, phase: RefinePhase },
    Ready(String),
    Failed(String),
}

impl Translation {
    pub(super) fn sendable_text(&self) -> Option<&str> {
        match self {
            Self::Ready(text) | Self::Refining { base: text, .. } => Some(text),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SendKind {
    Original,
    Translation,
    Automatic,
    Selection,
    All,
    Copy,
}

impl SendKind {
    pub(super) fn records_commit(self) -> bool {
        !matches!(self, Self::Selection | Self::Copy)
    }

    pub(super) fn paste_keys(self) -> &'static [(VIRTUAL_KEY, bool, u64)] {
        match self {
            // Clipboard restore is delayed asynchronously (~500ms), so Ctrl+V needs no sync sleep.
            Self::Selection => &[(VK_V, true, 0)],
            Self::All | Self::Automatic | Self::Translation => {
                &[(VK_A, true, 35), (VK_V, true, 60), (VK_RETURN, false, 0)]
            }
            Self::Original | Self::Copy => &[],
        }
    }
}

pub(super) enum Action {
    Send(u64, SendKind),
    ModeChanged(TranslateEnterMode),
    ThinkChanged(bool),
    EnabledChanged(bool),
    PinChanged(Option<(i32, i32)>),
    Stop,
}

impl TranslateCoordinator {
    pub fn set_theme_registry(&self, registry: Arc<Mutex<crate::theme::ThemeRegistry>>) {
        *self.shared.theme_registry.lock().unwrap() = Some(registry);
    }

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
        self.shared.notify_hud();
    }

    #[allow(clippy::too_many_arguments)]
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
            theme_registry: Mutex::new(None),
            privacy_locked,
            hud_window: AtomicUsize::new(0),
            hud_dirty: AtomicBool::new(false),
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
            actions,
            action_agent: Mutex::new(None),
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
        coordinator
            .shared
            .hud_window
            .store(coordinator.window, Ordering::Release);
        let shared = coordinator.shared.clone();
        let window = coordinator.window;
        coordinator.workers.push(
            thread::Builder::new()
                .name("RIME translation requests".into())
                .spawn(move || translation_loop(&shared))?,
        );
        let shared = coordinator.shared.clone();
        let callbacks = ActionCallbacks {
            on_enter_mode_change,
            on_think_change,
            on_pin_change,
            on_enabled_change,
        };
        coordinator.workers.push(
            thread::Builder::new()
                .name("RIME translation actions".into())
                .spawn(move || action_loop(&shared, window, receive, callbacks))?,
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
            drop(state);
            self.refresh_hud();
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
        // Cancel any in-flight synchronous full-text send translation before joining action_loop.
        if let Some(agent) = self.shared.action_agent.lock().unwrap().take() {
            agent.shutdown();
        }
        // Keep the clipboard owner alive through any in-flight restoration.
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        if self.window != 0 {
            flush_pending_restore(hwnd(self.window));
            let _ =
                unsafe { PostMessageW(Some(hwnd(self.window)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        if let Some(thread) = self.hud.take() {
            let _ = thread.join();
        }
    }
}

impl State {
    pub(super) fn cancel_request(&mut self) {
        if let Some(request) = self.active_request.take() {
            // A pending Winsock read may outlive shutdown. Release the coordinator
            // first so a socket error cannot race ahead of the cancellation.
            let _ = request.finished.send(Err(StreamError::Cancelled));
            request.agent.clone().shutdown();
        }
    }

    pub(super) fn clear_draft(&mut self) {
        self.cancel_request();
        self.draft = None;
        self.temporary_position = None;
    }

    #[cfg(test)]
    pub(super) fn set_draft(
        &mut self,
        target: FocusTarget,
        context: RimeContext,
        payload: &TranslatePayload,
        config: &GuiConfig,
    ) {
        self.set_draft_with_scope(target, None, None, context, payload, config);
    }

    pub(super) fn set_draft_with_scope(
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

    pub(super) fn sync_cache_policy(&mut self, translate_enabled: bool, privacy_locked: bool) {
        if !translate_enabled || (privacy_locked && !self.was_privacy_locked) {
            self.cache.clear();
        }
        self.was_privacy_locked = privacy_locked;
    }

    pub(super) fn set_composing(&mut self, composing: bool) -> bool {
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
    pub(super) fn refresh(&mut self, config: &GuiConfig) -> bool {
        let was_locked = self.was_privacy_locked;
        self.refresh_with_lock(config, was_locked)
    }

    pub(super) fn refresh_with_lock(&mut self, config: &GuiConfig, privacy_locked: bool) -> bool {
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
    pub(super) fn notify_hud(&self) {
        let window = self.hud_window.load(Ordering::Acquire);
        if window != 0 && !self.hud_dirty.swap(true, Ordering::AcqRel) {
            let _ = unsafe {
                PostMessageW(Some(hwnd(window)), WM_DRAFT_CHANGED, WPARAM(0), LPARAM(0))
            };
        }
    }

    pub(super) fn refresh_settings(&self, state: &mut State, config: &GuiConfig) {
        if state.refresh_with_lock(config, self.privacy_locked.load(Ordering::Acquire)) {
            self.wake.notify_one();
        }
    }

    pub(super) fn clear(&self) {
        self.state.lock().unwrap().clear_draft();
        self.wake.notify_one();
    }

    pub(super) fn queue_send(&self, state: &mut State, kind: SendKind) {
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
    pub(super) fn alternate(&self, generation: u64, shown_mode: TranslateEnterMode) {
        self.press_send(generation, Button::Send, shown_mode);
    }

    pub(super) fn press_send(
        &self,
        generation: u64,
        button: Button,
        shown_mode: TranslateEnterMode,
    ) {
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

    pub(super) fn toggle_mode(&self, generation: u64) {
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

    pub(super) fn toggle_think(&self, generation: u64) {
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

    pub(super) fn toggle_pin(&self, generation: u64, position: (i32, i32)) {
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

    pub(super) fn finish_drag(&self, drag: Drag, position: (i32, i32)) {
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

    pub(super) fn pause_translation(&self, generation: u64, option: PauseOption) {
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

    pub(super) fn is_paused(&self, target: FocusTarget, context: &RimeContext) -> bool {
        self.pause
            .lock()
            .unwrap()
            .is_paused_for(target.window, target.control, context)
    }

    pub(super) fn dismiss(&self, generation: u64) {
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

    pub(super) fn view(&self) -> Option<View> {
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
        drop(state);
        drop(config);
        self.refresh_hud();
    }

    fn update_context(&self, window: WindowKey, context: &RimeContext) {
        let mut state = self.shared.state.lock().unwrap();
        let cleared = if let Some(draft) = state.draft.as_mut().filter(|draft| {
            draft.target.window == window
                && draft.context.peer_name.is_none()
                && context.peer_name.is_some()
        }) {
            draft.context.peer_name = context.peer_name.clone();
            draft.dialog_title = None;
            if self.shared.is_paused(draft.target, &draft.context) {
                state.clear_draft();
                true
            } else {
                false
            }
        } else {
            false
        };
        drop(state);
        if cleared {
            self.shared.wake.notify_one();
            self.refresh_hud();
        }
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
            draft.target.anchor_window = target.anchor_window;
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
            drop(state);
            drop(config);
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
        drop(state);
        drop(config);
        self.refresh_hud();
    }
}

pub(super) fn translation_loop(shared: &Arc<Shared>) {
    let mut prev_worker_done: Option<Arc<(Mutex<bool>, Condvar)>> = None;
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
        if draft.pending_auto_send.is_none() && composing {
            drop(config);
            drop(
                shared
                    .wake
                    .wait_timeout(state, Duration::from_millis(80))
                    .unwrap(),
            );
            continue;
        }
        let check_weasel = draft.pending_auto_send.is_none();
        let draft_gen = draft.generation;
        if check_weasel {
            drop(state);
            drop(config);
            let weasel_open = weasel_candidate_visible();
            config = shared.config.lock().unwrap();
            state = shared.state.lock().unwrap();
            if shared.stopped.load(Ordering::Acquire) {
                return;
            }
            state.refresh_with_lock(&config, shared.privacy_locked.load(Ordering::Acquire));
            if weasel_open {
                drop(config);
                drop(
                    shared
                        .wake
                        .wait_timeout(state, Duration::from_millis(80))
                        .unwrap(),
                );
                continue;
            }
            if state.draft.as_ref().map(|d| d.generation) != Some(draft_gen) {
                continue;
            }
        }
        let draft = state.draft.as_ref().unwrap();
        let now = Instant::now();
        if !shared.draft_focus_valid(draft, now)
            || !shared.draft_still_nonempty(draft, state.composing, now)
        {
            state.clear_draft();
            drop(state);
            drop(config);
            shared.notify_hud();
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
            shared.notify_hud();
            let is_ollama = matches!(
                request_config.translate.provider_mode,
                crate::config::TranslateProviderMode::LocalOllama
            ) || (matches!(
                request_config.translate.provider_mode,
                crate::config::TranslateProviderMode::FollowMain
            ) && request_config.mode == crate::config::BackendMode::LocalOllama);
            if is_ollama && let Some(prev) = prev_worker_done.take() {
                // Briefly wait for a cancelled local Ollama stream to unwind so rapid typing
                // does not pile up queued generations on OLLAMA_NUM_PARALLEL=1.
                let (lock, cv) = &*prev;
                let guard = lock.lock().unwrap();
                if !*guard {
                    let _ = cv.wait_timeout_while(guard, Duration::from_millis(150), |done| !*done);
                }
            }
            let done_signal = Arc::new((Mutex::new(false), Condvar::new()));
            let worker_done = Arc::clone(&done_signal);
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
                    let (lock, cv) = &*worker_done;
                    *lock.lock().unwrap() = true;
                    cv.notify_all();
                });
            let result = match worker {
                Ok(_) => receive.recv().unwrap_or(Err(StreamError::Cancelled)),
                Err(error) => {
                    *done_signal.0.lock().unwrap() = true;
                    Err(StreamError::Failed(error.into()))
                }
            };
            if is_ollama && matches!(result, Err(StreamError::Cancelled)) {
                prev_worker_done = Some(done_signal);
            }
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
            drop(state);
            drop(config);
            shared.notify_hud();
            continue;
        }
        if let Ok(translated) = &result
            && is_pure_digits(translated)
        {
            state.clear_draft();
            drop(state);
            drop(config);
            shared.notify_hud();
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
        drop(state);
        drop(config);
        shared.notify_hud();
    }
}

pub(super) fn action_loop(
    shared: &Shared,
    owner: usize,
    actions: Receiver<Action>,
    callbacks: ActionCallbacks,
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
                if let Some(notify) = &callbacks.on_enter_mode_change {
                    notify(mode);
                }
            }
            Action::PinChanged(position) => {
                if let Some(notify) = &callbacks.on_pin_change {
                    notify(position);
                }
            }
            Action::EnabledChanged(enabled) => {
                if let Some(notify) = &callbacks.on_enabled_change {
                    notify(enabled);
                }
            }
            Action::ThinkChanged(enabled) => {
                if let Some(notify) = &callbacks.on_think_change {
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
        drop(state);
        drop(config);
        shared.notify_hud();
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
            let text = preview.context("译文尚未就绪")?;
            return copy_unicode_text(owner, text, Duration::from_millis(100), || {
                still_current().map_err(|err| InjectError(err.to_string()))
            })
            .map_err(|err| anyhow!("{err}"));
        }

        if translate_full && cached.is_none() {
            inspector.validate_send(draft.target.window, None, Some(original))?;
            still_current()?;
        }
        if kind != SendKind::Original {
            translated = Some(if translate_full {
                if let Some(cached) = cached {
                    cached
                } else {
                    let agent = crate::translate::translation_agent(&config_for_send);
                    *shared.action_agent.lock().unwrap() = Some(agent.clone());
                    let res = crate::translate::translate_with_agent(
                        &agent,
                        &config_for_send,
                        original,
                        |_| {
                            if shared.stopped.load(Ordering::Acquire) {
                                crate::translate::StreamControl::Cancel
                            } else {
                                crate::translate::StreamControl::Continue
                            }
                        },
                    );
                    *shared.action_agent.lock().unwrap() = None;
                    let stream = res.map_err(|err| anyhow!("{err}"))?;
                    let output = stream.translated;
                    still_current()?;
                    shared.state.lock().unwrap().cache.insert(
                        settings.language,
                        provider_tag(&config_for_send, settings.think),
                        original.to_owned(),
                        output.clone(),
                    );
                    output
                }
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
    shared.notify_hud();
    if injecting {
        thread::sleep(Duration::from_millis(120));
        shared.sources.set_injecting(false);
        shared.injecting.store(false, Ordering::Release);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct FocusTarget {
    pub window: WindowKey,
    pub control: usize,
    pub anchor: Option<AnchorRect>,
    pub anchor_window: Option<AnchorRect>,
}

impl FocusTarget {
    pub(super) fn capture(window: WindowKey, anchor: Option<AnchorRect>) -> Self {
        let control = gui_thread_info(window).map_or(0, |info| info.hwndFocus.0 as usize);
        let anchor_window = anchor.and_then(|_| window_anchor_rect(window));
        Self {
            window,
            control,
            anchor,
            anchor_window,
        }
    }

    pub(super) fn resolved_anchor(self, current_window: RECT) -> Option<RECT> {
        let anchor = self.anchor?;
        let (dx, dy) = self.anchor_window.map_or((0, 0), |origin| {
            (
                current_window.left.saturating_sub(origin.left),
                current_window.top.saturating_sub(origin.top),
            )
        });
        let moved = RECT {
            left: anchor.left.saturating_add(dx),
            top: anchor.top.saturating_add(dy),
            right: anchor.right.saturating_add(dx),
            bottom: anchor.bottom.saturating_add(dy),
        };
        (overlap_area(moved, current_window) > 0).then_some(moved)
    }

    pub(super) fn same_focus(self, other: Self) -> bool {
        self.window == other.window && self.control == other.control
    }

    pub(super) fn has_focus(self) -> bool {
        foreground_window() == self.window
            && (self.window.0 == 0 || !unsafe { IsIconic(hwnd(self.window.0 as usize)) }.as_bool())
            && (self.control == 0 || Self::capture(self.window, None).control == self.control)
    }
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

#[cfg(test)]
pub(super) fn resolve_send_translation(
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
        clipboard.stage(text).map_err(|err| anyhow!("{err}"))?;
        validate_input()?;
        for &(key, ctrl, delay) in kind.paste_keys() {
            check_focus()?;
            ensure!(clipboard.owns(), "剪贴板已被其他应用更新");
            if key == VK_V {
                *pasted = true;
            }
            keystroke(key, ctrl)?;
            if delay > 0 {
                thread::sleep(Duration::from_millis(delay));
            }
        }
        Ok(())
    })();
    if *pasted {
        // Delayed owner-checked restore avoids racing async paste handlers (Chromium/WeChat).
        clipboard.restore_delayed(DEFAULT_RESTORE_DELAY);
    } else if clipboard.restore_now().is_err() {
        eprintln!("RIME translation could not fully restore the clipboard");
    }
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StatusKind {
    Loading,
    Thinking,
    Streaming,
    Ready,
    Sending,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Button {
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
    pub(super) fn is_primary(self) -> bool {
        matches!(
            self,
            Self::Send | Self::SendSelection | Self::SendAll | Self::Copy
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HoverTarget {
    Status,
    Scrollbar,
    Button(Button),
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct View {
    pub generation: u64,
    pub session: u64,
    pub target: FocusTarget,
    pub status_kind: StatusKind,
    pub status_label: String,
    pub direction: String,
    pub body: String,
    pub original_cjk_chars: usize,
    pub original_other_chars: usize,
    pub original_has_newline: bool,
    pub mode: TranslateEnterMode,
    pub think_supported: bool,
    pub think_enabled: bool,
    pub send_enabled: bool,
    pub main_button: Button,
    pub full_cached: bool,
    pub sending: bool,
    pub scope_label: &'static str,
    pub selection: bool,
    pub multiline: bool,
    pub pinned_position: Option<(i32, i32)>,
    pub temporary_position: Option<(i32, i32)>,
}

fn count_original_chars(text: &str) -> (usize, usize, bool) {
    let mut cjk = 0usize;
    let mut other = 0usize;
    let mut has_newline = false;
    for ch in text.chars() {
        if ch == '\n' || ch == '\r' {
            has_newline = true;
        } else if matches!(
            ch,
            '\u{3000}'..='\u{30FF}'
                | '\u{3400}'..='\u{4DBF}'
                | '\u{4E00}'..='\u{9FFF}'
                | '\u{AC00}'..='\u{D7AF}'
                | '\u{FF00}'..='\u{FFEF}'
        ) {
            cjk += 1;
        } else {
            other += 1;
        }
    }
    (cjk, other, has_newline)
}

impl View {
    pub(super) fn display_text(&self) -> &str {
        if self.status_label == "已复制" {
            return &self.status_label;
        }
        self.layout_text()
    }

    pub(super) fn layout_text(&self) -> &str {
        match self.status_kind {
            StatusKind::Thinking if self.body.is_empty() => "思考中…",
            StatusKind::Loading if self.body.is_empty() => "翻译中…",
            StatusKind::Sending => &self.status_label,
            _ => &self.body,
        }
    }

    pub(super) fn footer_label(&self) -> String {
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

    pub(super) fn split_send(&self) -> bool {
        self.main_button == Button::SendSelection
    }

    pub(super) fn buttons(&self) -> impl Iterator<Item = Button> {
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

    pub(super) fn button_enabled(&self, button: Button) -> bool {
        match button {
            Button::Think => self.think_supported,
            Button::Send | Button::SendSelection | Button::Copy => self.send_enabled,
            Button::SendAll => !self.sending,
            Button::Mode => self.main_button != Button::Copy && !self.sending,
            _ => true,
        }
    }

    pub(super) fn from_draft(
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
        let (original_cjk_chars, original_other_chars, original_has_newline) =
            count_original_chars(&draft.original);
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
            original_cjk_chars,
            original_other_chars,
            original_has_newline,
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

pub(super) fn tooltip_for(view: &View, target: HoverTarget) -> String {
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

#[derive(Clone, Copy)]
pub(super) struct Drag {
    pub session: u64,
    pub pinned_position: Option<(i32, i32)>,
    pub origin: RECT,
    pub grab_rx: f32,
    pub grab_ry: f32,
}
