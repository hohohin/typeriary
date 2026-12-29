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
            KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY, VK_A, VK_CONTROL, VK_LWIN, VK_MENU, VK_RETURN,
            VK_RWIN, VK_SHIFT, VK_V,
        },
        WindowsAndMessaging::{IsIconic, PostMessageW, WM_CLOSE},
    },
};

use crate::{
    config::{CLOUD_TRANSLATE_MIN_IDLE_MS, GuiConfig, TranslateEnterMode, TranslateTarget},
    inference::coordination::CompileCoordinator,
    rime::{RecentRimeDeduper, RimeContext, next_session_id},
    rime_pipe::{
        AnchorRect, Apartment, ForegroundInspector, RimeContextSources, RimeTranslateBridge,
        TranslatePayload, TranslateScopeKind, WindowKey, foreground_window, gui_thread_info,
        is_translatable_uia_buffer,
    },
    store::NewCommit,
    translate::{
        CLOUD_SECRET_BLOCKED_MSG, LocalTargetResolution, StreamControl, StreamError, StreamResult,
        TranslationCache, TranslationEvent, TranslationTargetResolution, contains_outbound_secret,
        ensure_translation_target, is_pure_digits, provider_tag, resolve_cached_full_translation,
        resolve_local_target, resolve_target_language, should_translate_for_target,
        translate_with_agent_draft_for_translation_target,
        translate_with_agent_for_translation_target, translation_agent_for_translation_target,
        translation_supports_think,
    },
    unix_time_ms,
};

#[cfg(test)]
use crate::inference::routing::{VerifiedLocalTarget, VerifiedTranslationTarget};

const BUSY_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const BUSY_WAIT_HINT_THRESHOLD: Duration = Duration::from_secs(1);
const COMPILE_NOTICE_DURATION: Duration = Duration::from_millis(3000);
const COMPILE_PAUSE_HINT: &str = "复盘中，翻译已暂停";
const COMPILE_PAUSE_INTERCEPT_HINT: &str = "复盘中，翻译已暂停（已保留原文）";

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
            compile_paused: false,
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
    pub compile_coordinator: Mutex<Option<CompileCoordinator>>,
    pub data_dir: Mutex<Option<PathBuf>>,
    #[cfg(test)]
    pub test_target: Mutex<Option<VerifiedLocalTarget>>,
    #[cfg(test)]
    pub test_translation_target: Mutex<Option<VerifiedTranslationTarget>>,
    pub config: Arc<Mutex<GuiConfig>>,
    pub commit_tx: Sender<NewCommit>,
    pub deduper: Arc<Mutex<RecentRimeDeduper>>,
    pub sources: RimeContextSources,
    pub blocked_processes: Vec<String>,
    pub adapters_path: Option<PathBuf>,
    pub theme_data_dir: Mutex<Option<PathBuf>>,
    pub theme_registry: Mutex<Option<Arc<Mutex<crate::theme::ThemeRegistry>>>>,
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

#[derive(Clone)]
pub(super) struct Notice {
    pub generation: u64,
    pub session: u64,
    pub target: FocusTarget,
    pub text: String,
    pub expires_at: Instant,
}

#[derive(Default)]
pub(super) struct State {
    pub generation: u64,
    pub draft: Option<Draft>,
    pub notice: Option<Notice>,
    pub temporary_position: Option<(i32, i32)>,
    pub active_request: Option<Arc<DraftRequest>>,
    pub cache: TranslationCache,
    pub composing: bool,
}

type DraftResult = std::result::Result<StreamResult, StreamError>;

pub(super) struct DraftRequest {
    pub agent: ureq::Agent,
    pub finished: Sender<DraftResult>,
}

impl DraftRequest {
    pub(super) fn new(agent: ureq::Agent) -> (Arc<Self>, Receiver<DraftResult>) {
        let (finished, receive) = mpsc::channel();
        (Arc::new(Self { agent, finished }), receive)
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
    pub busy_since: Option<Instant>,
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
    pub is_cloud: bool,
    pub language: TranslateTarget,
    pub base_provider: u64,
    pub think: bool,
    pub think_delay_ms: u64,
    pub debounce_ms: u64,
}

impl Settings {
    fn read(config: &GuiConfig) -> Self {
        let is_cloud = config.translate.is_cloud();
        Self {
            is_cloud,
            language: config.translate.target,
            base_provider: provider_tag(config, false),
            think: if is_cloud {
                false
            } else {
                config.translate.think
            },
            think_delay_ms: config.translate.think_delay_ms,
            debounce_ms: config.translate.effective_debounce_ms(),
        }
    }

    fn same_base(self, other: Self) -> bool {
        self.is_cloud == other.is_cloud
            && self.language == other.language
            && self.base_provider == other.base_provider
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
    Waking,
    Thinking,
    Translating(String),
    Refining { base: String, phase: RefinePhase },
    Busy,
    Offline(String),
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

    pub fn set_compile_coordinator(&self, coordinator: CompileCoordinator) {
        *self.shared.compile_coordinator.lock().unwrap() = Some(coordinator);
    }

    pub fn set_data_dir(&self, data_dir: PathBuf) {
        *self.shared.data_dir.lock().unwrap() = Some(data_dir);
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
        on_enter_mode_change: Option<ModeChange>,
        on_think_change: Option<ThinkChange>,
        on_pin_change: Option<PinChange>,
        on_enabled_change: Option<EnabledChange>,
    ) -> Result<Self> {
        let (actions, receive) = mpsc::channel();
        let shared = Arc::new(Shared {
            pause,
            compile_coordinator: Mutex::new(None),
            data_dir: Mutex::new(None),
            #[cfg(test)]
            test_target: Mutex::new(None),
            #[cfg(test)]
            test_translation_target: Mutex::new(None),
            config,
            commit_tx,
            deduper,
            sources,
            blocked_processes,
            adapters_path,
            theme_data_dir: Mutex::new(None),
            theme_registry: Mutex::new(None),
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
        // RFC §4.1: automatic warmup on startup/poll/config-save is removed.
        // Local runtimes are woken strictly on demand or by explicit user action.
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

    pub(super) fn set_notice(&mut self, target: FocusTarget, text: &str, duration: Duration) {
        self.generation += 1;
        let session = self.draft.as_ref().map_or(self.generation, |d| d.session);
        self.notice = Some(Notice {
            generation: self.generation,
            session,
            target,
            text: text.to_owned(),
            expires_at: Instant::now() + duration,
        });
    }

    pub(super) fn clear_draft(&mut self) {
        self.cancel_request();
        self.draft = None;
        self.temporary_position = None;
    }

    pub(super) fn clear_draft_for_compile_pause(
        &mut self,
        target: Option<FocusTarget>,
        hint: Option<&str>,
    ) {
        let fallback_target = self.draft.as_ref().map(|d| d.target);
        self.cancel_request();
        self.generation += 1;
        self.draft = None;
        self.temporary_position = None;
        if let (Some(target), Some(text)) = (target.or(fallback_target), hint) {
            self.notice = Some(Notice {
                generation: self.generation,
                session: self.generation,
                target,
                text: text.to_owned(),
                expires_at: Instant::now() + COMPILE_NOTICE_DURATION,
            });
        }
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
                if payload.kind == TranslateScopeKind::ReadOnlySelection
                    && previous.original != payload.text
                {
                    self.temporary_position = None;
                    (self.generation, false)
                } else {
                    (previous.session, previous.closed)
                }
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
            busy_since: None,
            status,
            pending_auto_send: None,
            sending: None,
            send_error: None,
            closed,
        });
        self.notice = None;
    }

    pub(super) fn sync_cache_policy(&mut self, translate_enabled: bool) {
        if !translate_enabled {
            self.cache.clear();
        }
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

    pub(super) fn refresh(&mut self, config: &GuiConfig) -> bool {
        self.sync_cache_policy(config.translate.enabled);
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
                (Translation::Ready(base), true, true) if translation_supports_think(config) => {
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
            draft.busy_since = None;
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
            let _ =
                unsafe { PostMessageW(Some(hwnd(window)), WM_DRAFT_CHANGED, WPARAM(0), LPARAM(0)) };
        }
    }

    pub(super) fn refresh_settings(&self, state: &mut State, config: &GuiConfig) {
        if state.refresh(config) {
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
        if translation_supports_think(&config)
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
        let now = Instant::now();
        let valid = state.draft.as_mut().is_some_and(|d| {
            d.session == drag.session
                && !d.closed
                && self.draft_focus_valid(d, now)
                && self.adopt_late_peer(d, now)
        });
        if !valid || config.translate.pinned_position != drag.pinned_position {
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

    pub(super) fn is_compile_paused(&self) -> bool {
        self.compile_coordinator
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(CompileCoordinator::is_translation_paused_by_compile_fast)
    }

    pub(super) fn is_compile_paused_uncached(&self) -> bool {
        self.compile_coordinator
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(CompileCoordinator::is_translation_paused_by_compile)
    }

    #[allow(dead_code)]
    pub(super) fn resolve_target(&self, config: &GuiConfig) -> LocalTargetResolution {
        #[cfg(test)]
        if let Some(target) = self.test_target.lock().unwrap().clone() {
            return LocalTargetResolution::Ready {
                target,
                sleeping: false,
            };
        }
        let data_dir = self.data_dir.lock().unwrap().clone();
        match data_dir {
            Some(dir) => resolve_local_target(config, &dir),
            None => LocalTargetResolution::NotConfigured,
        }
    }

    pub(super) fn resolve_target_for_translation(
        &self,
        config: &GuiConfig,
        generation: u64,
    ) -> TranslationTargetResolution {
        #[cfg(test)]
        if let Some(target) = self.test_translation_target.lock().unwrap().clone() {
            return TranslationTargetResolution::Ready {
                target,
                sleeping: false,
            };
        }
        #[cfg(test)]
        if !config.translate.is_cloud()
            && let Some(target) = self.test_target.lock().unwrap().clone()
        {
            return TranslationTargetResolution::Ready {
                target: VerifiedTranslationTarget::Local(target),
                sleeping: false,
            };
        }
        if self.stopped.load(Ordering::Acquire) || self.is_compile_paused_uncached() {
            return TranslationTargetResolution::NotConfigured;
        }
        let data_dir = self.data_dir.lock().unwrap().clone();
        match data_dir {
            Some(dir) => ensure_translation_target(config, &dir, || {
                let mut state = self.state.lock().unwrap();
                if self.stopped.load(Ordering::Acquire) || self.is_compile_paused_uncached() {
                    return;
                }
                if let Some(draft) = state
                    .draft
                    .as_mut()
                    .filter(|d| d.generation == generation && !d.closed)
                {
                    draft.busy_since = None;
                    draft.status = Translation::Waking;
                    drop(state);
                    self.notify_hud();
                }
            }),
            None if config.translate.is_cloud() => {
                crate::translate::resolve_translation_target(config, std::path::Path::new("."))
            }
            None => TranslationTargetResolution::NotConfigured,
        }
    }

    pub(super) fn is_paused(&self, target: FocusTarget, context: &RimeContext) -> bool {
        self.is_compile_paused()
            || self
                .pause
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

    pub(super) fn draft_focus_valid(&self, draft: &Draft, now: Instant) -> bool {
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
        if let Some(saved_peer) = draft.context.peer_name.as_deref()
            && (live_peer.as_deref().is_some_and(|p| p != saved_peer)
                || (fresh_uia && live_peer.is_none()))
        {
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

    /// Adopts a late-arriving peer name (e.g. WeChat OCR finishing after typing began)
    /// and verifies the adopted scope is not paused/muted.
    fn adopt_late_peer(&self, draft: &mut Draft, now: Instant) -> bool {
        if draft.context.peer_name.is_none()
            && let Some(peer) = self.sources.peer_name(draft.target.window, now)
        {
            draft.context.peer_name = Some(peer);
            draft.dialog_title = None;
            return !self.is_paused(draft.target, &draft.context);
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
        if self.is_compile_paused() {
            let mut state = self.state.lock().unwrap();
            state.clear_draft_for_compile_pause(None, Some(COMPILE_PAUSE_HINT));
            drop(state);
            self.notify_hud();
            return StreamControl::Cancel;
        }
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
            .as_mut()
            .filter(|d| d.generation == generation && !d.closed)
        else {
            return StreamControl::Cancel;
        };
        if !self.draft_focus_valid(draft, now)
            || !self.adopt_late_peer(draft, now)
            || !self.draft_still_nonempty(draft, composing, now)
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
        if self.stopped.load(Ordering::Acquire) {
            state.notice = None;
            return None;
        }
        let now = Instant::now();
        let compile_paused = self.is_compile_paused();
        if state.draft.is_some() {
            if compile_paused {
                let target = state.draft.as_ref().unwrap().target;
                state.clear_draft_for_compile_pause(Some(target), Some(COMPILE_PAUSE_HINT));
                self.wake.notify_one();
            } else {
                let composing = state.composing;
                let keep = {
                    let draft = state.draft.as_mut().unwrap();
                    self.draft_focus_valid(draft, now)
                        && self.adopt_late_peer(draft, now)
                        && !self.pause.lock().unwrap().is_paused_for(
                            draft.target.window,
                            draft.target.control,
                            &draft.context,
                        )
                        && self.draft_still_nonempty(draft, composing, now)
                };
                if !keep {
                    state.clear_draft();
                    self.wake.notify_one();
                    return None;
                }
                let draft = state.draft.as_ref().unwrap();
                if draft.closed {
                    return None;
                }
                let mut view = View::from_draft(draft, &config, state.temporary_position);
                view.full_cached =
                    view.split_send() && draft.cached_full(&state.cache, &config).is_some();
                return Some(view);
            }
        }
        if let Some(notice) = state.notice.as_ref() {
            if now >= notice.expires_at || !notice.target.has_focus() || !compile_paused {
                state.notice = None;
                return None;
            }
            return Some(View::from_notice(notice, &config, state.temporary_position));
        }
        None
    }
}

impl RimeTranslateBridge for TranslateCoordinator {
    fn is_injecting(&self) -> bool {
        self.shared.injecting.load(Ordering::Acquire)
    }

    fn can_probe_selection(&self, window: WindowKey, context: &RimeContext) -> bool {
        if self.shared.stopped.load(Ordering::Acquire) || self.shared.is_compile_paused() {
            return false;
        }
        if !self.shared.config.lock().unwrap().translate.enabled {
            return false;
        }
        let target = FocusTarget::capture(window, None);
        !self
            .shared
            .pause
            .lock()
            .unwrap()
            .is_paused_for(target.window, target.control, context)
    }

    fn clipboard_owner_hwnd(&self) -> usize {
        self.shared.hud_window.load(Ordering::Acquire)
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
        state.sync_cache_policy(config.translate.enabled);
        let now = Instant::now();
        let target = FocusTarget::capture(window, anchor);
        let focus = (target.control != 0).then_some(target.control);
        let uia_control = self.shared.sources.focused_control(window, focus, now);
        let dialog_title = if context.peer_name.is_none() {
            self.shared.sources.dialog_title(window, now)
        } else {
            None
        };
        let compile_paused = self.shared.is_compile_paused();
        if compile_paused {
            let had_draft = state.draft.is_some();
            if had_draft {
                state.clear_draft_for_compile_pause(Some(target), Some(COMPILE_PAUSE_HINT));
            } else {
                state.clear_draft();
                if config.translate.enabled {
                    state.set_notice(target, COMPILE_PAUSE_HINT, COMPILE_NOTICE_DURATION);
                }
            }
        } else if config.translate.enabled
            && should_translate_for_target(&payload.text, config.translate.target)
            && payload
                .full_text
                .as_deref()
                .is_none_or(|t| t.chars().any(crate::rime::effective_char))
            && !self.shared.pause.lock().unwrap().is_paused_for(
                target.window,
                target.control,
                context,
            )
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
                    && current
                        .full_original()
                        .is_some_and(|full| full == draft.replace("\r\n", "\n").replace('\r', "\n"))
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
        if self.shared.is_compile_paused() {
            // RFC §5.1: Enter was already intercepted just as compile pause started.
            // Keep original text in input and notify user — NEVER auto-send original or translation!
            state.clear_draft_for_compile_pause(Some(target), Some(COMPILE_PAUSE_INTERCEPT_HINT));
            self.shared.wake.notify_one();
            drop(state);
            drop(config);
            self.refresh_hud();
            return;
        }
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
        state.refresh(&config);
        if shared.is_compile_paused() {
            if state.draft.is_some() {
                state.clear_draft_for_compile_pause(None, Some(COMPILE_PAUSE_HINT));
                drop(state);
                drop(config);
                shared.notify_hud();
                continue;
            }
            drop(config);
            drop(shared.wake.wait(state).unwrap());
            continue;
        }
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
                    Translation::Debouncing if draft.settings.is_cloud => {
                        draft.settings.debounce_ms.max(CLOUD_TRANSLATE_MIN_IDLE_MS)
                    }
                    Translation::Debouncing => draft.settings.debounce_ms,
                    Translation::Busy => BUSY_RETRY_INTERVAL.as_millis() as u64,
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
        let is_busy_retry = matches!(draft.status, Translation::Busy);
        let fast_cached = matches!(draft.status, Translation::Debouncing)
            && draft.edited_at.is_some()
            && draft.cached_preview(&state.cache, &config);
        if is_busy_retry {
            let wait_from = draft.busy_since.unwrap_or_else(Instant::now);
            let wait = BUSY_RETRY_INTERVAL.saturating_sub(wait_from.elapsed());
            if !wait.is_zero() {
                drop(config);
                drop(shared.wake.wait_timeout(state, wait).unwrap());
                continue;
            }
        } else if draft.pending_auto_send.is_none()
            && !fast_cached
            && let Some(edited_at) = draft.edited_at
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
            if shared.is_compile_paused() {
                state.clear_draft_for_compile_pause(None, Some(COMPILE_PAUSE_HINT));
                drop(state);
                drop(config);
                shared.notify_hud();
                continue;
            }
            state.refresh(&config);
            if weasel_open {
                if let Some(d) = state.draft.as_mut().filter(|d| {
                    d.generation == draft_gen
                        && d.settings.is_cloud
                        && d.pending_auto_send.is_none()
                }) {
                    // Restart the >1000ms idle timer until Weasel candidate input fully stops.
                    d.edited_at = Some(Instant::now());
                }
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
        let now = Instant::now();
        let composing = state.composing;
        let valid = {
            let draft = state.draft.as_mut().unwrap();
            shared.draft_focus_valid(draft, now)
                && shared.adopt_late_peer(draft, now)
                && shared.draft_still_nonempty(draft, composing, now)
        };
        if !valid {
            state.clear_draft();
            drop(state);
            drop(config);
            shared.notify_hud();
            continue;
        }
        let draft = state.draft.as_ref().unwrap();
        let generation = draft.generation;
        let original = draft.original.clone();
        let language = draft.settings.language;
        let refine_draft = match &draft.status {
            Translation::Refining { base, .. } => Some(base.clone()),
            _ => None,
        };
        let refining = refine_draft.is_some();
        let can_refine = draft.settings.think && translation_supports_think(&config);
        let is_cloud_draft = draft.settings.is_cloud;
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
        } else if is_cloud_draft && contains_outbound_secret(&original) {
            Err(anyhow!(CLOUD_SECRET_BLOCKED_MSG))
        } else {
            let resolve_cfg = config.clone();
            drop(state);
            drop(config);
            // Resolve, live-verify, and construct the pinned agent WITHOUT holding state/config locks (RFC §2.2).
            let resolution = shared.resolve_target_for_translation(&resolve_cfg, generation);
            let ready_with_agent = match resolution {
                TranslationTargetResolution::Ready { target, sleeping } => {
                    let agent_res = translation_agent_for_translation_target(&target, refining);
                    Ok((target, sleeping, agent_res))
                }
                other => Err(other),
            };
            config = shared.config.lock().unwrap();
            state = shared.state.lock().unwrap();
            if shared.stopped.load(Ordering::Acquire) {
                return;
            }
            if shared.is_compile_paused() {
                state.clear_draft_for_compile_pause(None, Some(COMPILE_PAUSE_HINT));
                drop(state);
                drop(config);
                shared.notify_hud();
                continue;
            }
            state.refresh(&config);
            if state.draft.as_ref().map(|d| d.generation) != Some(generation)
                || state.draft.as_ref().is_some_and(|d| d.closed)
            {
                continue;
            }
            let (target, sleeping, agent_res) = match ready_with_agent {
                Ok(ready) => ready,
                Err(TranslationTargetResolution::Busy) => {
                    let draft = state.draft.as_mut().unwrap();
                    draft.busy_since = Some(Instant::now());
                    draft.status = Translation::Busy;
                    drop(state);
                    drop(config);
                    shared.notify_hud();
                    continue;
                }
                Err(TranslationTargetResolution::BuiltinOffline) => {
                    let draft = state.draft.as_mut().unwrap();
                    draft.pending_auto_send = None;
                    draft.busy_since = None;
                    draft.status = Translation::Offline("内置本机模型未启动".into());
                    drop(state);
                    drop(config);
                    shared.notify_hud();
                    continue;
                }
                Err(
                    TranslationTargetResolution::ExternalOffline(msg)
                    | TranslationTargetResolution::CloudOffline(msg),
                ) => {
                    let draft = state.draft.as_mut().unwrap();
                    draft.pending_auto_send = None;
                    draft.busy_since = None;
                    draft.status = Translation::Offline(msg);
                    drop(state);
                    drop(config);
                    shared.notify_hud();
                    continue;
                }
                Err(TranslationTargetResolution::NotConfigured) => {
                    state.clear_draft();
                    drop(state);
                    drop(config);
                    shared.notify_hud();
                    continue;
                }
                Err(TranslationTargetResolution::Blocked(msg)) => {
                    let draft = state.draft.as_mut().unwrap();
                    draft.pending_auto_send = None;
                    draft.busy_since = None;
                    draft.status = Translation::Failed(msg);
                    drop(state);
                    drop(config);
                    shared.notify_hud();
                    continue;
                }
                Err(TranslationTargetResolution::Ready { .. }) => unreachable!(),
            };

            let tag = if refining {
                provider_tag(&config, true)
            } else {
                fast_tag
            };
            let agent = match agent_res {
                Ok(a) => a,
                Err(err) => {
                    let draft = state.draft.as_mut().unwrap();
                    draft.pending_auto_send = None;
                    draft.busy_since = None;
                    draft.status = Translation::Offline(err.to_string());
                    drop(state);
                    drop(config);
                    shared.notify_hud();
                    continue;
                }
            };
            let draft_mut = state.draft.as_mut().unwrap();
            draft_mut.busy_since = None;
            draft_mut.status = if refining {
                draft_mut.status.clone()
            } else if sleeping {
                Translation::Waking
            } else {
                Translation::Translating(String::new())
            };
            let (request, receive) = DraftRequest::new(agent);
            state.active_request = Some(Arc::clone(&request));
            let is_builtin = target.is_builtin();
            let is_cloud_target = target.is_cloud();
            let req_lang = language;
            let req_think = refining;
            drop(state);
            drop(config);
            shared.notify_hud();

            if is_builtin && let Some(prev) = prev_worker_done.take() {
                // Briefly wait for a cancelled local built-in stream to unwind so rapid typing
                // does not pile up queued generations on --parallel 1.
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
                    let result = translate_with_agent_draft_for_translation_target(
                        &request.agent,
                        &target,
                        req_lang,
                        req_think,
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
                Ok(_) if is_cloud_target => receive.recv().unwrap_or(Err(StreamError::Cancelled)),
                Ok(_) => {
                    // Wait up to 1s first so we can show "本机模型忙碌" if queue wait > 1s (RFC §5.2).
                    match receive.recv_timeout(BUSY_WAIT_HINT_THRESHOLD) {
                        Ok(res) => res,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if let Some(d) =
                                shared.state.lock().unwrap().draft.as_mut().filter(|d| {
                                    d.generation == generation
                                        && matches!(
                                            d.status,
                                            Translation::Translating(ref s) if s.is_empty()
                                        )
                                })
                            {
                                d.status = Translation::Busy;
                                shared.notify_hud();
                            }
                            receive.recv().unwrap_or(Err(StreamError::Cancelled))
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => Err(StreamError::Cancelled),
                    }
                }
                Err(error) => {
                    *done_signal.0.lock().unwrap() = true;
                    Err(StreamError::Failed(error.into()))
                }
            };
            if is_builtin && matches!(result, Err(StreamError::Cancelled)) {
                prev_worker_done = Some(done_signal);
            }
            config = shared.config.lock().unwrap();
            state = shared.state.lock().unwrap();
            if shared.is_compile_paused() {
                state.clear_draft_for_compile_pause(None, Some(COMPILE_PAUSE_HINT));
                drop(state);
                drop(config);
                shared.notify_hud();
                continue;
            }
            state.refresh(&config);
            if state.active_request.take().is_none() {
                continue;
            }
            match result {
                Ok(res) => {
                    if config.translate.enabled && !shared.is_compile_paused() {
                        state
                            .cache
                            .insert(language, tag, original, res.translated.clone());
                    }
                    Ok(res.translated)
                }
                Err(StreamError::Cancelled) => continue,
                Err(StreamError::Busy(_)) => {
                    if let Some(draft) = state
                        .draft
                        .as_mut()
                        .filter(|d| d.generation == generation && !d.closed)
                    {
                        draft.busy_since = Some(Instant::now());
                        draft.status = Translation::Busy;
                    }
                    drop(state);
                    drop(config);
                    shared.notify_hud();
                    continue;
                }
                Err(StreamError::Offline(error)) => {
                    if let Some(draft) = state
                        .draft
                        .as_mut()
                        .filter(|d| d.generation == generation && !d.closed)
                    {
                        draft.pending_auto_send = None;
                        draft.busy_since = None;
                        draft.status = Translation::Offline(error.to_string());
                    }
                    drop(state);
                    drop(config);
                    shared.notify_hud();
                    continue;
                }
                Err(StreamError::Failed(error)) => Err(error),
            }
        };

        let now = Instant::now();
        let composing = state.composing;
        if state
            .draft
            .as_ref()
            .is_none_or(|d| d.generation != generation || d.closed)
        {
            continue;
        }
        if shared.stopped.load(Ordering::Acquire) {
            return;
        }
        let valid = {
            let draft = state.draft.as_mut().unwrap();
            shared.draft_focus_valid(draft, now)
                && shared.adopt_late_peer(draft, now)
                && shared.draft_still_nonempty(draft, composing, now)
        };
        if !valid {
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
        || shared.is_compile_paused()
        || !draft.settings.same_base(settings)
        || draft.settings.think != settings.think
        || !shared.draft_focus_valid(draft, Instant::now())
    {
        if shared.is_compile_paused() {
            let target = draft.target;
            let hint = if kind == SendKind::Automatic {
                COMPILE_PAUSE_INTERCEPT_HINT
            } else {
                COMPILE_PAUSE_HINT
            };
            state.clear_draft_for_compile_pause(Some(target), Some(hint));
        } else {
            draft.sending = None;
        }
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
        ensure!(!shared.is_compile_paused(), "{COMPILE_PAUSE_HINT}");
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
                    if config_for_send.translate.is_cloud() && contains_outbound_secret(original) {
                        bail!("{CLOUD_SECRET_BLOCKED_MSG}");
                    }
                    let target =
                        match shared.resolve_target_for_translation(&config_for_send, generation) {
                            TranslationTargetResolution::Ready { target, .. } => target,
                            TranslationTargetResolution::Busy => {
                                bail!(if config_for_send.translate.is_cloud() {
                                    "云端服务繁忙"
                                } else {
                                    "本机模型忙碌"
                                })
                            }
                            TranslationTargetResolution::BuiltinOffline => {
                                bail!("内置本机模型未启动")
                            }
                            TranslationTargetResolution::ExternalOffline(msg)
                            | TranslationTargetResolution::CloudOffline(msg) => bail!("{msg}"),
                            TranslationTargetResolution::NotConfigured => {
                                bail!("未配置可用的翻译目标")
                            }
                            TranslationTargetResolution::Blocked(msg) => bail!("{msg}"),
                        };
                    let agent = translation_agent_for_translation_target(&target, settings.think)?;
                    *shared.action_agent.lock().unwrap() = Some(agent.clone());
                    let res = translate_with_agent_for_translation_target(
                        &agent,
                        &target,
                        settings.language,
                        settings.think,
                        original,
                        |_| {
                            if shared.stopped.load(Ordering::Acquire) || shared.is_compile_paused()
                            {
                                StreamControl::Cancel
                            } else {
                                StreamControl::Continue
                            }
                        },
                    );
                    *shared.action_agent.lock().unwrap() = None;
                    let stream = res.map_err(|err| anyhow!("{err}"))?;
                    let output = stream.translated;
                    still_current()?;
                    if !shared.is_compile_paused() {
                        shared.state.lock().unwrap().cache.insert(
                            settings.language,
                            provider_tag(&config_for_send, settings.think),
                            original.to_owned(),
                            output.clone(),
                        );
                    }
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
            Err(_) if shared.is_compile_paused() => {
                let target = draft.target;
                let hint = if kind == SendKind::Automatic {
                    COMPILE_PAUSE_INTERCEPT_HINT
                } else {
                    COMPILE_PAUSE_HINT
                };
                state.clear_draft_for_compile_pause(Some(target), Some(hint));
            }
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
        self.window == other.window
            && (self.control == 0 || other.control == 0 || self.control == other.control)
    }

    pub(super) fn has_focus(self) -> bool {
        foreground_window() == self.window
            && (self.window.0 == 0 || !unsafe { IsIconic(hwnd(self.window.0 as usize)) }.as_bool())
            && (self.control == 0 || {
                let live_control = Self::capture(self.window, None).control;
                live_control == self.control || live_control == 0
            })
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
    target: &VerifiedLocalTarget,
    language: TranslateTarget,
    think: bool,
    original: &str,
    store: impl FnOnce(&str) -> Result<()>,
) -> Result<String> {
    if let Some(cached) = cached {
        return Ok(cached);
    }
    let translated =
        crate::translate::translate_text_with_target(target, language, think, original)?;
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
    Waking,
    Thinking,
    Streaming,
    Busy,
    Offline,
    Paused,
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
    pub cloud_provider_label: Option<&'static str>,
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
            StatusKind::Waking if self.body.is_empty() => "正在唤醒本机模型…",
            StatusKind::Busy | StatusKind::Offline | StatusKind::Paused | StatusKind::Loading
                if self.body.is_empty() =>
            {
                if self.status_label.is_empty() {
                    "翻译中…"
                } else {
                    &self.status_label
                }
            }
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

    pub(super) fn from_notice(
        notice: &Notice,
        config: &GuiConfig,
        temporary_position: Option<(i32, i32)>,
    ) -> Self {
        Self {
            session: notice.session,
            pinned_position: config.translate.pinned_position,
            temporary_position,
            generation: notice.generation,
            target: notice.target,
            status_kind: StatusKind::Paused,
            status_label: notice.text.clone(),
            direction: String::new(),
            body: String::new(),
            original_cjk_chars: 0,
            original_other_chars: 0,
            original_has_newline: false,
            mode: config.translate.enter_mode,
            think_supported: translation_supports_think(config),
            think_enabled: false,
            send_enabled: false,
            main_button: Button::Copy,
            full_cached: false,
            sending: false,
            scope_label: "",
            selection: false,
            multiline: false,
            cloud_provider_label: config
                .translate
                .is_cloud()
                .then(|| config.translate.cloud.provider.display_name()),
        }
    }

    pub(super) fn from_draft(
        draft: &Draft,
        config: &GuiConfig,
        temporary_position: Option<(i32, i32)>,
    ) -> Self {
        let (_, direction) = resolve_target_language(&draft.original, draft.settings.language);
        let mode = config.translate.enter_mode;
        let cloud_provider_label = config
            .translate
            .is_cloud()
            .then(|| config.translate.cloud.provider.display_name());
        let think_supported = translation_supports_think(config);
        let (mut status_kind, mut status_label, mut body) = match &draft.status {
            Translation::Debouncing
                if cloud_provider_label.is_some() && draft.pending_auto_send.is_none() =>
            {
                (StatusKind::Loading, "停顿后翻译…", "")
            }
            Translation::Debouncing => (StatusKind::Loading, "翻译中…", ""),
            Translation::Waking => (StatusKind::Waking, "正在唤醒本机模型…", ""),
            Translation::Busy if cloud_provider_label.is_some() => {
                (StatusKind::Busy, "云端服务繁忙", "")
            }
            Translation::Busy => (StatusKind::Busy, "本机模型忙碌", ""),
            Translation::Offline(msg) if cloud_provider_label.is_some() => {
                (StatusKind::Offline, "云端服务不可达", msg.as_str())
            }
            Translation::Offline(msg) => (StatusKind::Offline, "本机服务离线", msg.as_str()),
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
            cloud_provider_label,
        }
    }
}

pub(super) fn tooltip_for(view: &View, target: HoverTarget) -> String {
    let original = view.mode == TranslateEnterMode::Original;
    match target {
        HoverTarget::Scrollbar => return String::new(),
        HoverTarget::Status => {
            let scope = if view.scope_label.is_empty() {
                String::new()
            } else {
                format!("{} · ", view.scope_label)
            };
            if let Some(cloud_name) = view.cloud_provider_label {
                return format!(
                    "{scope}{} · {} · 云端：{cloud_name}（按住空白处拖动位置）",
                    view.status_label, view.direction
                );
            }
            let think = if !view.think_supported {
                "需本机模型"
            } else if view.think_enabled {
                "开"
            } else {
                "关"
            };
            return format!(
                "{scope}{} · {} · 思考：{think}（按住空白处拖动位置）",
                view.status_label, view.direction
            );
        }
        HoverTarget::Button(Button::Think) if view.cloud_provider_label.is_some() => {
            "思考精翻仅本机模型支持（云端为单段直译）"
        }
        HoverTarget::Button(Button::Think) if !view.think_supported => {
            "思考模式：需先选择已验证的本机模型"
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
