use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    io::{self, Cursor, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};
use typeriary_poc_privacy_gateway::{
    compiler::{Perspective, SessionDiff},
    gateway::{
        AgentTraceEvent, ApiParamMode, InferenceBackend, OpenAiCompatBackend, TraceObserver,
        default_prompt_instructions,
    },
    queue::{JobTarget, NewJobV2, QueueV2, quarantine_legacy_queue},
    scrubber::RuleSource,
    vault::{EntityKind, Vault},
};
use zeroize::Zeroizing;

use crate::{
    compile::{
        CompileBudgetExceeded, CompileRange, CompileWindow, PROMPT_VERSION_PHASE2, TokenBudget,
        schedule::validate_target_policy,
        summary::{LayeredSummaryOptions, compile_layered_in_range},
    },
    config::{
        BackendMode, BuiltinPreset, ConfigSaveOutcome, ConfigUpdate, DailyReviewTarget, GuiConfig,
        LastLocalTarget, PrivacyLockConfig, PublicConfig, TranslateCloudProvider,
        TranslateEnterMode, TranslateTarget, TranslateUpdate, WindowBounds,
        check_locked_update_allowed, is_locked_config_key_allowed, load_or_create_vault_key,
        reject_legacy_translate_api_fields,
    },
    daemon::{DaemonController, DaemonOptions},
    inference::{
        coordination::{CancelOutcome, CompileCoordinator, CompilePhase},
        routing::{
            ExecutionSource, LocalTargetSelection, LogRetentionPolicy,
            VerifiedCloudTranslateTarget, VerifiedLocalTarget, VerifiedTranslationTarget,
            resolve_active_local_selection,
        },
    },
    local_llm::{
        BackendKind,
        external::{
            DISPLAY_CACHE_TTL, DiscoveredService, DisplayStatusCache, RequestLogPolicy,
            ServiceReachability, StrataUnloadRequest, UnloadOutcome, discover_candidates,
            fetch_live_strata_status, is_owned_local_url, probe_service_with_key,
            resolve_discovered_model_context, unload_strata_model,
        },
        hardware::{HardwareRecommendation, HardwareReport, recommend_for_hardware},
        install::{
            CancelToken, InstallOptions, InstallPhase, InstallProgress, LlmPaths, check_disk_space,
            install_preset_model, install_runtime, installed_runtime_exe, is_model_file_valid,
            remove_model,
        },
        manifests::{MODEL_MANIFESTS, model_manifest, runtime_manifest},
        runtime::{
            FallbackDownloadRequired, FallbackLaunchRequest, PublicRuntimeStatus,
            acquire_or_start_with_fallback, probe_health_no_wake, read_runtime_state,
            stop_verified_managed_instance,
        },
    },
    net_util::{
        PinnedSocketResolver, normalize_origin, verify_local_service_endpoint,
        verify_public_https_endpoint,
    },
    store::MemoryStore,
    theme::{ThemeRegistry, ThemeVisualSnapshot, UiColorMode},
    translate::{StreamControl, StreamError, translate_text_stream_for_translation_target},
    updater::{AppUpdateManager, UpdateSourceConfig},
};
#[cfg(windows)]
use crate::{
    rime_setup::{RimeInstallManager, RimeSetupAction},
    voice_asr::{VoiceSetupManager, detect_voice_status},
};

const TOKEN_HEADER: &str = "X-Typeriary-Token";
const PRIVACY_LOCK_STATE_FILE: &str = "privacy-lock-state.json";
const HTML: &str = include_str!("gui.html");
const RIME_STATUS_CACHE_TTL: Duration = Duration::from_secs(10);
const VOICE_STATUS_CACHE_TTL: Duration = Duration::from_secs(10);
const FAST_POOL_WORKERS: usize = 8;
const SLOW_POOL_WORKERS: usize = 4;
const MAX_SLOW_REQUESTS: usize = 8;
const MAX_FAST_REQUESTS: usize = 32;
const COMPILE_HISTORY_CAP: usize = 16;
const LOCK_DENIED_SENTINEL: &str = "__TYPERIARY_PRIVACY_LOCKED__";
const DEFAULT_SCHEDULE_ID: &str = "daily-default";
const SCHEDULER_TICK_INTERVAL: Duration = Duration::from_secs(15);
const UPDATE_INITIAL_DELAY: Duration = Duration::from_secs(15);
const UPDATE_POLL_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

const DISALLOWED_TRANSLATE_OVERRIDE_FIELDS: &[&str] = &[
    "provider_mode",
    "base_url",
    "endpoint",
    "api_endpoint",
    "model",
    "local_model",
    "api_model",
    "api_key",
    "clear_api_key",
    "mode",
];

pub type ThemeObserver = Arc<dyn Fn(ThemeVisualSnapshot) + Send + Sync>;
pub type OpenConsoleCallback = Arc<dyn Fn() + Send + Sync>;
pub type ExitAppCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrayMenuState {
    pub privacy_lock_enabled: bool,
    pub privacy_locked: bool,
    pub translate_enabled: bool,
    pub translate_paused: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LocalStreamControl {
    Continue,
    Cancel,
}

pub struct GuiServer {
    base_url: String,
    state: Arc<AppState>,
    listener: Option<JoinHandle<()>>,
    scheduler: Option<JoinHandle<()>>,
    update_scheduler: Option<JoinHandle<()>>,
}

impl GuiServer {
    pub fn start(data_dir: &Path, start_daemon: bool) -> Result<Self> {
        Self::start_inner(
            data_dir,
            start_daemon,
            UpdateSourceConfig::github_official(),
        )
    }

    #[cfg(test)]
    pub(crate) fn start_with_update_source(
        data_dir: &Path,
        start_daemon: bool,
        update_source: UpdateSourceConfig,
    ) -> Result<Self> {
        Self::start_inner(data_dir, start_daemon, update_source)
    }

    fn start_inner(
        data_dir: &Path,
        start_daemon: bool,
        update_source: UpdateSourceConfig,
    ) -> Result<Self> {
        let data_dir = std::path::absolute(data_dir)?;
        let config = GuiConfig::load_and_migrate(&data_dir)?;
        MemoryStore::open(&data_dir)?;
        // Quarantine any legacy queue.sqlite3 on upgrade (RFC-001 §8.3).
        let _ = quarantine_legacy_queue(data_dir.join("queue.sqlite3"));
        let server =
            Server::http("127.0.0.1:0").map_err(|error| anyhow!("bind GUI server: {error}"))?;
        let addr = server
            .server_addr()
            .to_ip()
            .context("resolve GUI server address")?;
        let port = addr.port();
        let base_url = format!("http://{addr}");
        let privacy_lock = if config.privacy_lock.enabled {
            PrivacyLockRuntime::load(&data_dir)
        } else {
            PrivacyLockRuntime::clear_persisted(&data_dir);
            PrivacyLockRuntime::default()
        };
        let controls = Controls {
            daemon: DaemonController::new(&data_dir),
            config,
        };
        controls
            .daemon
            .set_privacy_locked(controls.config.privacy_lock.enabled);
        controls
            .daemon
            .set_translate_config(controls.config.clone());
        let themes = ThemeRegistry::load(&data_dir);
        let coordinator = CompileCoordinator::new(&data_dir);
        let updater = Arc::new(AppUpdateManager::new(data_dir.clone(), update_source));
        let state = Arc::new(AppState {
            data_dir,
            port,
            token: hex::encode(Vault::generate_key().as_ref()),
            closing: AtomicBool::new(false),
            controls: Mutex::new(controls),
            privacy_lock: RwLock::new(privacy_lock),
            read_store: Mutex::new(None),
            themes: Mutex::new(themes),
            theme_observer: Mutex::new(None),
            open_console: Mutex::new(None),
            exit_app: Mutex::new(None),
            updater,
            external_display_cache: DisplayStatusCache::new(DISPLAY_CACHE_TTL),
            external_fetch_lock: Mutex::new(()),
            hardware_cache: Mutex::new(None),
            #[cfg(windows)]
            rime_status_cache: Mutex::new(None),
            #[cfg(windows)]
            voice_status_cache: Mutex::new(None),
            enter_mode_change: Mutex::new(None),
            think_change: Mutex::new(None),
            enabled_change: Mutex::new(None),
            pin_change: Mutex::new(None),
            llm_setup: LlmSetupManager::default(),
            #[cfg(windows)]
            rime_setup: RimeInstallManager::default(),
            #[cfg(windows)]
            voice_setup: VoiceSetupManager::default(),
            coordinator,
            compile: Mutex::new(CompileJob::default()),
            compile_history: Mutex::new(CompileHistoryRing::default()),
            active_compile_cancel: Mutex::new(None),
            daily_review_status: Mutex::new(DailyReviewStatus::default()),
            scheduler_stop: (Mutex::new(false), Condvar::new()),
            legacy_queue_quarantined: AtomicBool::new(true),
        });
        if start_daemon {
            state.controls.lock().unwrap().start_daemon(&state)?;
            #[cfg(all(windows, not(test)))]
            {
                let rime_fuzzy = state.controls.lock().unwrap().config.rime_fuzzy;
                if crate::rime_setup::plugin_needs_sync(&rime_fuzzy) {
                    let _ = state.rime_setup.start(
                        crate::rime_setup::RimeSetupAction::Deploy,
                        Vec::new(),
                        rime_fuzzy,
                    );
                }
            }
        }
        let worker_state = Arc::clone(&state);
        let listener = thread::Builder::new()
            .name("GUI HTTP listener".into())
            .spawn(move || serve(server, worker_state))?;
        // Spawn internal DailyReviewScheduler thread (RFC-001 §7.3, §9.3).
        // Runs even when started-while-locked or minimized-to-tray; shuts down cleanly on Drop.
        let sched_state = Arc::clone(&state);
        let scheduler = thread::Builder::new()
            .name("DailyReviewScheduler".into())
            .spawn(move || run_daily_review_scheduler(sched_state))?;
        let update_sched_state = Arc::clone(&state);
        let update_scheduler = thread::Builder::new()
            .name("AppUpdateScheduler".into())
            .spawn(move || run_update_scheduler(update_sched_state))?;
        Ok(Self {
            base_url,
            state,
            listener: Some(listener),
            scheduler: Some(scheduler),
            update_scheduler: Some(update_scheduler),
        })
    }

    pub fn url(&self) -> String {
        format!("{}/?token={}", self.base_url, self.state.token)
    }

    pub fn minimize_to_tray(&self) -> bool {
        self.state.controls.lock().unwrap().config.minimize_to_tray
    }

    pub fn lock_privacy(&self) {
        self.state.lock_privacy();
    }

    pub fn current_theme_visual(&self) -> ThemeVisualSnapshot {
        let cfg = self.state.config();
        self.state
            .themes
            .lock()
            .unwrap()
            .visual_snapshot(&cfg.ui_theme, cfg.ui_color_mode)
    }

    pub fn set_theme_observer(&self, observer: ThemeObserver) {
        *self.state.theme_observer.lock().unwrap() = Some(observer);
    }

    pub fn set_open_console_handler(&self, handler: OpenConsoleCallback) {
        *self.state.open_console.lock().unwrap() = Some(handler);
    }

    pub fn set_exit_handler(&self, handler: ExitAppCallback) {
        *self.state.exit_app.lock().unwrap() = Some(handler);
    }

    pub fn window_bounds(&self) -> Option<WindowBounds> {
        self.state.controls.lock().unwrap().config.window_bounds
    }

    pub fn save_window_bounds(&self, bounds: WindowBounds) {
        if self.window_bounds() == Some(bounds) {
            return;
        }
        let _ = self.state.update_config_serialized(
            None,
            None,
            ConfigUpdate {
                window_bounds: Some(bounds),
                ..Default::default()
            },
            false,
        );
    }

    pub fn tray_menu_state(&self) -> TrayMenuState {
        self.state.tray_menu_state()
    }

    pub fn clone_menu_state_handle(&self) -> Arc<dyn Fn() -> TrayMenuState + Send + Sync> {
        let state = Arc::clone(&self.state);
        Arc::new(move || state.tray_menu_state())
    }

    pub fn toggle_translate_pause(&self) {
        let (translate_enabled, pause) = {
            let controls = self.state.controls.lock().unwrap();
            (
                controls.daemon.lock_translate_config().translate.enabled,
                controls.daemon.translate_pause_snapshot(),
            )
        };
        let compile_paused = self.state.coordinator.is_translation_paused_by_compile();
        if compile_paused {
            // RFC-001 §5.1: manual resume / tray toggle can never clear an active compile lease.
            return;
        }
        if translate_enabled && !pause.session_paused && pause.muted_dialog_count == 0 {
            #[cfg(windows)]
            self.state
                .controls
                .lock()
                .unwrap()
                .daemon
                .translate_pause
                .lock()
                .unwrap()
                .pause_session();
        } else if translate_enabled {
            self.state
                .controls
                .lock()
                .unwrap()
                .daemon
                .resume_translate_pause();
        } else {
            let _ = self.state.update_config_serialized(
                None,
                None,
                ConfigUpdate {
                    translate: Some(TranslateUpdate {
                        enabled: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                false,
            );
        }
    }
}

impl Drop for GuiServer {
    fn drop(&mut self) {
        self.state.closing.store(true, Ordering::Relaxed);
        {
            let (lock, cv) = &self.state.scheduler_stop;
            let mut stop = lock.lock().unwrap();
            *stop = true;
            cv.notify_all();
        }
        self.state.llm_setup.cancel_active();
        {
            let update_cfg = self.state.config().update;
            let _ = self.state.updater.cancel_download(&update_cfg);
        }
        if let Some(scheduler) = self.scheduler.take() {
            let _ = scheduler.join();
        }
        if let Some(update_scheduler) = self.update_scheduler.take() {
            let _ = update_scheduler.join();
        }
        if let Some(listener) = self.listener.take() {
            let _ = listener.join();
        }
        self.state.controls.lock().unwrap().daemon.stop();
        self.state.persist_enter_mode();
        self.state.persist_think_change();
        self.state.persist_enabled_change();
        self.state.persist_pin_change();
    }
}

// -------------------------------------------------------------------------
// LLM Setup Manager (install / cancel with task_id deduplication)
// -------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize)]
struct SetupJobState {
    task_id: Option<String>,
    action: Option<String>,
    running: bool,
    phase: &'static str,
    stage: Option<String>,
    preset: Option<String>,
    backend: Option<String>,
    progress_bytes_done: u64,
    progress_bytes_total: Option<u64>,
    message: Option<String>,
    error: Option<String>,
    auto_enabled: bool,
    kept_without_enabling: bool,
    completed_at_ms: Option<u64>,
}

struct ActiveSetupTask {
    task_id: String,
    cancel: CancelToken,
}

#[derive(Default)]
struct LlmSetupManager {
    inner: Mutex<LlmSetupInner>,
}

#[derive(Default)]
struct LlmSetupInner {
    current: SetupJobState,
    active: Option<ActiveSetupTask>,
    history: HashMap<String, SetupJobState>,
}

impl LlmSetupManager {
    fn state(&self) -> SetupJobState {
        self.inner.lock().unwrap().current.clone()
    }

    fn state_for_task(&self, task_id: Option<&str>) -> SetupJobState {
        let guard = self.inner.lock().unwrap();
        if let Some(id) = task_id {
            if let Some(found) = guard.history.get(id) {
                return found.clone();
            }
            if guard.current.task_id.as_deref() == Some(id) {
                return guard.current.clone();
            }
        }
        guard.current.clone()
    }

    fn cancel_active(&self) -> Option<SetupJobState> {
        let mut guard = self.inner.lock().unwrap();
        let active_task_id = if let Some(active) = &guard.active {
            active.cancel.cancel();
            active.task_id.clone()
        } else {
            return None;
        };
        guard.current.phase = "cancelling";
        guard.current.message = Some("正在取消…".into());
        let snap = guard.current.clone();
        guard.history.insert(active_task_id, snap.clone());
        Some(snap)
    }

    fn cancel_by_task_id(&self, task_id: Option<&str>) -> ApiResult<SetupJobState> {
        let mut guard = self.inner.lock().unwrap();
        if let Some(id) = task_id {
            if let Some(active) = &guard.active
                && active.task_id == id
            {
                active.cancel.cancel();
                guard.current.phase = "cancelling";
                guard.current.message = Some("正在取消…".into());
                let snap = guard.current.clone();
                guard.history.insert(id.to_owned(), snap.clone());
                return Ok(snap);
            }
            if let Some(prev) = guard.history.get(id) {
                return Ok(prev.clone());
            }
            return Err(ApiError::with_status(
                404,
                anyhow!("setup task not found: {id}"),
            ));
        }
        let active_task_id = if let Some(active) = &guard.active {
            active.cancel.cancel();
            active.task_id.clone()
        } else {
            return Ok(guard.current.clone());
        };
        guard.current.phase = "cancelling";
        guard.current.message = Some("正在取消…".into());
        let snap = guard.current.clone();
        guard.history.insert(active_task_id, snap.clone());
        Ok(snap)
    }

    #[allow(clippy::result_large_err)]
    fn reserve_task(
        &self,
        task_id: String,
        action: &str,
        preset: Option<String>,
        backend: Option<String>,
    ) -> std::result::Result<(CancelToken, SetupJobState), (u16, SetupJobState, String)> {
        let mut guard = self.inner.lock().unwrap();
        // Deduplicate by task_id: return existing running or finished state without spawning twice.
        if let Some(existing) = guard.history.get(&task_id) {
            return Err((200, existing.clone(), String::new()));
        }
        if guard.current.task_id.as_deref() == Some(task_id.as_str()) {
            return Err((200, guard.current.clone(), String::new()));
        }
        if guard.current.running {
            return Err((
                409,
                guard.current.clone(),
                "another LLM setup task is already running".into(),
            ));
        }
        let cancel = CancelToken::new();
        let next = SetupJobState {
            task_id: Some(task_id.clone()),
            action: Some(action.to_owned()),
            running: true,
            phase: "detecting",
            stage: Some("detecting".into()),
            preset,
            backend,
            message: Some("正在准备任务…".into()),
            ..Default::default()
        };
        guard.current = next.clone();
        guard.active = Some(ActiveSetupTask {
            task_id: task_id.clone(),
            cancel: cancel.clone(),
        });
        guard.history.insert(task_id, next.clone());
        Ok((cancel, next))
    }

    fn update_progress(&self, task_id: &str, progress: InstallProgress) {
        let mut guard = self.inner.lock().unwrap();
        if guard.current.task_id.as_deref() != Some(task_id) {
            return;
        }
        let phase = match progress.phase {
            InstallPhase::Detecting => "detecting",
            InstallPhase::Downloading => "downloading",
            InstallPhase::Verifying => "verifying",
            InstallPhase::Extracting => "extracting",
            InstallPhase::Placing => "placing",
            InstallPhase::Ready => "ready",
            InstallPhase::Cancelled => "cancelled",
            InstallPhase::Failed => "error",
        };
        guard.current.phase = phase;
        guard.current.stage = Some(phase.into());
        guard.current.message = Some(progress.message);
        guard.current.progress_bytes_done = progress.bytes_done;
        guard.current.progress_bytes_total = progress.bytes_total;
        let snap = guard.current.clone();
        guard.history.insert(task_id.to_owned(), snap);
    }

    fn finish_task(&self, task_id: &str, update: impl FnOnce(&mut SetupJobState)) {
        let mut guard = self.inner.lock().unwrap();
        if guard.current.task_id.as_deref() == Some(task_id) {
            guard.current.running = false;
            guard.current.completed_at_ms = Some(crate::unix_time_ms());
            update(&mut guard.current);
            guard.active = None;
            let snap = guard.current.clone();
            guard.history.insert(task_id.to_owned(), snap);
        } else if let Some(entry) = guard.history.get_mut(task_id) {
            entry.running = false;
            entry.completed_at_ms = Some(crate::unix_time_ms());
            update(entry);
        }
    }
}

struct AppState {
    data_dir: PathBuf,
    port: u16,
    token: String,
    closing: AtomicBool,
    controls: Mutex<Controls>,
    // Lock ordering invariant: acquire privacy_lock BEFORE controls whenever both are needed.
    privacy_lock: RwLock<PrivacyLockRuntime>,
    read_store: Mutex<Option<MemoryStore>>,
    themes: Mutex<ThemeRegistry>,
    theme_observer: Mutex<Option<ThemeObserver>>,
    open_console: Mutex<Option<OpenConsoleCallback>>,
    exit_app: Mutex<Option<ExitAppCallback>>,
    updater: Arc<AppUpdateManager>,
    // 20-second display-only status cache. NEVER use for unload or busy gating!
    external_display_cache: DisplayStatusCache,
    external_fetch_lock: Mutex<()>,
    hardware_cache: Mutex<Option<(HardwareReport, HardwareRecommendation)>>,
    #[cfg(windows)]
    rime_status_cache: Mutex<Option<(Instant, Value)>>,
    #[cfg(windows)]
    voice_status_cache: Mutex<Option<(Instant, Value)>>,
    enter_mode_change: Mutex<Option<TranslateEnterMode>>,
    think_change: Mutex<Option<bool>>,
    enabled_change: Mutex<Option<bool>>,
    pin_change: Mutex<Option<Option<(i32, i32)>>>,
    llm_setup: LlmSetupManager,
    #[cfg(windows)]
    rime_setup: RimeInstallManager,
    #[cfg(windows)]
    voice_setup: VoiceSetupManager,
    coordinator: CompileCoordinator,
    compile: Mutex<CompileJob>,
    compile_history: Mutex<CompileHistoryRing>,
    active_compile_cancel: Mutex<Option<(String, Arc<AtomicBool>)>>,
    daily_review_status: Mutex<DailyReviewStatus>,
    scheduler_stop: (Mutex<bool>, Condvar),
    legacy_queue_quarantined: AtomicBool,
}

#[derive(Serialize, Deserialize)]
struct PersistedPrivacyLockState {
    failed_attempts: u32,
    locked_until_unix_ms: Option<u64>,
}

#[derive(Default)]
struct PrivacyLockRuntime {
    unlocked: bool,
    failed_attempts: u32,
    locked_until: Option<Instant>,
}

impl PrivacyLockRuntime {
    fn state_path(data_dir: &Path) -> PathBuf {
        data_dir.join(PRIVACY_LOCK_STATE_FILE)
    }

    fn load(data_dir: &Path) -> Self {
        let Ok(bytes) = std::fs::read(Self::state_path(data_dir)) else {
            return Self::default();
        };
        let Ok(persisted) = serde_json::from_slice::<PersistedPrivacyLockState>(&bytes) else {
            return Self::default();
        };
        let now_ms = crate::unix_time_ms();
        let locked_until = persisted
            .locked_until_unix_ms
            .filter(|&until_ms| until_ms > now_ms)
            .map(|until_ms| {
                let remaining_ms = (until_ms - now_ms).min(30_000);
                Instant::now() + Duration::from_millis(remaining_ms)
            });
        Self {
            unlocked: false,
            failed_attempts: persisted.failed_attempts,
            locked_until,
        }
    }

    fn clear_persisted(data_dir: &Path) {
        let _ = std::fs::remove_file(Self::state_path(data_dir));
    }

    fn persist(&self, data_dir: &Path, locked_until_unix_ms: Option<u64>) -> Result<()> {
        let payload = serde_json::to_vec(&PersistedPrivacyLockState {
            failed_attempts: self.failed_attempts,
            locked_until_unix_ms,
        })?;
        crate::config::atomic_write(&Self::state_path(data_dir), &payload, true)?;
        Ok(())
    }

    fn status(&self, enabled: bool) -> Value {
        json!({"enabled": enabled, "unlocked": self.unlocked, "locked": enabled && !self.unlocked})
    }

    fn public_config(&self, config: &GuiConfig) -> PublicConfig {
        let mut public = config.public();
        if config.privacy_lock.enabled && !self.unlocked {
            public.prompts = Default::default();
            public.daily_review = Default::default();
        }
        public
    }

    fn authenticate(
        &mut self,
        config: &PrivacyLockConfig,
        password: &str,
        data_dir: &Path,
    ) -> ApiResult<()> {
        if self
            .locked_until
            .is_some_and(|until| until > Instant::now())
        {
            return Err(ApiError::with_status(
                429,
                anyhow!("尝试过于频繁，请稍后重试"),
            ));
        }
        if !config.verify(password) {
            self.failed_attempts = self.failed_attempts.saturating_add(1);
            let locked_until_unix_ms = if self.failed_attempts >= 5 {
                let seconds = (5u64 << (self.failed_attempts - 5).min(3)).min(30);
                self.locked_until = Some(Instant::now() + Duration::from_secs(seconds));
                Some(crate::unix_time_ms().saturating_add(seconds * 1000))
            } else {
                self.locked_until = None;
                None
            };
            self.persist(data_dir, locked_until_unix_ms)?;
            return Err(ApiError::with_status(403, anyhow!("密码错误")));
        }
        self.failed_attempts = 0;
        self.locked_until = None;
        Self::clear_persisted(data_dir);
        Ok(())
    }
}

enum PrivacyAction {
    Enable(Zeroizing<String>),
    Unlock(Zeroizing<String>),
    Disable(Zeroizing<String>),
    Change {
        current: Zeroizing<String>,
        new: Zeroizing<String>,
    },
}

struct Controls {
    config: GuiConfig,
    daemon: DaemonController,
}

impl Controls {
    fn start_daemon(&mut self, state: &Arc<AppState>) -> Result<()> {
        let pin_state = Arc::downgrade(state);
        let think_state = Arc::downgrade(state);
        let enabled_state = Arc::downgrade(state);
        let open_console_state = Arc::downgrade(state);
        let state = Arc::downgrade(state);
        self.daemon.start(DaemonOptions {
            disable_wechat: self.config.disable_wechat,
            blocked_processes: self.config.blocked_processes.clone(),
            adapters_path: self.config.adapters_path.as_ref().map(PathBuf::from),
            retention_days: self.config.retention_days,
            recall_hud_enabled: self.config.recall_hud_enabled,
            recall_hud_hotkey: self.config.recall_hud_hotkey.clone(),
            on_pin_change: Some(Arc::new(move |position| {
                if let Some(state) = pin_state.upgrade() {
                    *state.pin_change.lock().unwrap() = Some(position);
                }
            })),
            on_enter_mode_change: Some(Arc::new(move |mode| {
                if let Some(state) = state.upgrade() {
                    *state.enter_mode_change.lock().unwrap() = Some(mode);
                }
            })),
            on_enabled_change: Some(Arc::new(move |enabled| {
                if let Some(state) = enabled_state.upgrade() {
                    *state.enabled_change.lock().unwrap() = Some(enabled);
                }
            })),
            on_think_change: Some(Arc::new(move |enabled| {
                if let Some(state) = think_state.upgrade() {
                    *state.think_change.lock().unwrap() = Some(enabled);
                }
            })),
            on_open_console: Some(Arc::new(move || {
                if let Some(state) = open_console_state.upgrade()
                    && let Some(handler) = state.open_console.lock().unwrap().clone()
                {
                    handler();
                }
            })),
            ..Default::default()
        })
    }
}

impl AppState {
    fn llm_paths(&self, cfg: &GuiConfig) -> LlmPaths {
        let root = cfg
            .builtin
            .llm_root
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(Path::new);
        LlmPaths::new(&self.data_dir, root)
    }

    fn with_read_store<T>(&self, f: impl FnOnce(&MemoryStore) -> Result<T>) -> Result<T> {
        let mut slot = self.read_store.lock().unwrap();
        if slot.is_none() {
            *slot = Some(MemoryStore::open(&self.data_dir)?);
        }
        let result = f(slot.as_ref().unwrap());
        if result.is_err() {
            *slot = None;
        }
        result
    }

    fn tray_menu_state(&self) -> TrayMenuState {
        let runtime = self.privacy_lock.read().unwrap();
        let controls = self.controls.lock().unwrap();
        let privacy_lock_enabled = controls.config.privacy_lock.enabled;
        let privacy_locked = privacy_lock_enabled && !runtime.unlocked;
        let translate_enabled = controls.daemon.lock_translate_config().translate.enabled;
        let pause = controls.daemon.translate_pause_snapshot();
        let translate_paused = pause.session_paused
            || pause.muted_dialog_count > 0
            || self.coordinator.is_translation_paused_by_compile();
        TrayMenuState {
            privacy_lock_enabled,
            privacy_locked,
            translate_enabled,
            translate_paused,
        }
    }

    fn is_privacy_locked(&self, runtime: &PrivacyLockRuntime) -> bool {
        !runtime.unlocked && self.controls.lock().unwrap().config.privacy_lock.enabled
    }

    fn lock_privacy(&self) -> Value {
        let mut runtime = self.privacy_lock.write().unwrap();
        let controls = self.controls.lock().unwrap();
        let enabled = controls.config.privacy_lock.enabled;
        if enabled {
            runtime.unlocked = false;
            controls.daemon.set_privacy_locked(true);
            *self.read_store.lock().unwrap() = None;
        }
        runtime.status(enabled)
    }

    fn privacy_action(&self, action: PrivacyAction) -> ApiResult<Value> {
        self.check_open()?;
        let mut runtime = self.privacy_lock.write().unwrap();
        let mut controls = self.controls.lock().unwrap();
        let current = &controls.config.privacy_lock;
        let updated = match action {
            PrivacyAction::Enable(password) => {
                if current.enabled {
                    return Err(ApiError::bad_request(anyhow!("隐私锁已开启")));
                }
                Some(PrivacyLockConfig::enable(&password).map_err(ApiError::bad_request)?)
            }
            PrivacyAction::Unlock(password) => {
                if !current.enabled {
                    return Ok(runtime.status(false));
                }
                runtime.authenticate(current, &password, &self.data_dir)?;
                None
            }
            PrivacyAction::Disable(_) | PrivacyAction::Change { .. } if !current.enabled => {
                return Err(ApiError::bad_request(anyhow!("隐私锁未开启")));
            }
            PrivacyAction::Disable(password) => {
                runtime.authenticate(current, &password, &self.data_dir)?;
                Some(PrivacyLockConfig::disabled())
            }
            PrivacyAction::Change {
                current: password,
                new,
            } => {
                runtime.authenticate(current, &password, &self.data_dir)?;
                Some(PrivacyLockConfig::enable(&new).map_err(ApiError::bad_request)?)
            }
        };
        if let Some(lock) = updated {
            let mut runtime_cfg = controls.daemon.lock_translate_config();
            let hud_enter = runtime_cfg.translate.enter_mode;
            let hud_think = runtime_cfg.translate.think;
            let hud_enabled = runtime_cfg.translate.enabled;
            let hud_pin = runtime_cfg.translate.pinned_position;
            let saved = GuiConfig::update_serialized(
                &self.data_dir,
                None,
                |_| Ok(()),
                |latest| {
                    let mut next = latest.clone();
                    next.translate.enter_mode = hud_enter;
                    next.translate.think = hud_think;
                    next.translate.enabled = hud_enabled;
                    next.translate.pinned_position = hud_pin;
                    next.privacy_lock = lock.clone();
                    Ok(next)
                },
            )?;
            let config = match saved {
                ConfigSaveOutcome::Saved { config, .. } => *config,
                ConfigSaveOutcome::Conflict { .. } => {
                    return Err(ApiError::with_status(
                        409,
                        anyhow!("configuration conflict while updating privacy lock"),
                    ));
                }
            };
            *runtime_cfg = config.clone();
            drop(runtime_cfg);
            controls.config = config;
        }
        let enabled = controls.config.privacy_lock.enabled;
        runtime.unlocked = enabled;
        controls.daemon.set_privacy_locked(false);
        Ok(runtime.status(enabled))
    }

    fn check_open(&self) -> Result<()> {
        ensure!(!self.closing.load(Ordering::Relaxed), "GUI is closing");
        Ok(())
    }

    fn config(&self) -> GuiConfig {
        self.controls
            .lock()
            .unwrap()
            .daemon
            .lock_translate_config()
            .clone()
    }

    fn persist_enter_mode(&self) {
        let Some(mode) = self.enter_mode_change.lock().unwrap().take() else {
            return;
        };
        let should_persist = {
            let controls = self.controls.lock().unwrap();
            controls.config.translate.enter_mode != mode
                && controls.daemon.translate_enter_mode() == mode
        };
        if !should_persist {
            return;
        }
        let outcome = GuiConfig::update_serialized(
            &self.data_dir,
            None,
            |_| Ok(()),
            |latest| {
                let mut next = latest.clone();
                next.translate.enter_mode = mode;
                Ok(next)
            },
        );
        let mut controls = self.controls.lock().unwrap();
        match outcome {
            Ok(ConfigSaveOutcome::Saved { config, .. }) => {
                controls.config = *config;
            }
            _ => {
                let mut runtime = controls.daemon.lock_translate_config();
                if runtime.translate.enter_mode == mode {
                    runtime.translate.enter_mode = controls.config.translate.enter_mode;
                }
                eprintln!("Could not save the translation Enter mode");
            }
        }
    }

    fn persist_think_change(&self) {
        let Some(enabled) = self.think_change.lock().unwrap().take() else {
            return;
        };
        let should_persist = {
            let controls = self.controls.lock().unwrap();
            let runtime = controls.daemon.lock_translate_config();
            controls.config.translate.think != enabled && runtime.translate.think == enabled
        };
        if !should_persist {
            return;
        }
        let outcome = GuiConfig::update_serialized(
            &self.data_dir,
            None,
            |_| Ok(()),
            |latest| {
                let mut next = latest.clone();
                next.translate.think = enabled;
                Ok(next)
            },
        );
        let mut controls = self.controls.lock().unwrap();
        match outcome {
            Ok(ConfigSaveOutcome::Saved { config, .. }) => {
                controls.config = *config;
            }
            _ => {
                let mut runtime = controls.daemon.lock_translate_config();
                if runtime.translate.think == enabled {
                    runtime.translate.think = controls.config.translate.think;
                }
                eprintln!("Could not save the translation thinking mode");
            }
        }
    }

    fn persist_enabled_change(&self) {
        let Some(enabled) = self.enabled_change.lock().unwrap().take() else {
            return;
        };
        let should_persist = {
            let controls = self.controls.lock().unwrap();
            let runtime = controls.daemon.lock_translate_config();
            runtime.translate.enabled == enabled && controls.config.translate.enabled != enabled
        };
        if !should_persist {
            return;
        }
        let outcome = GuiConfig::update_serialized(
            &self.data_dir,
            None,
            |_| Ok(()),
            |latest| {
                let mut next = latest.clone();
                next.translate.enabled = enabled;
                Ok(next)
            },
        );
        let mut controls = self.controls.lock().unwrap();
        match outcome {
            Ok(ConfigSaveOutcome::Saved { config, .. }) => {
                controls.config = *config;
            }
            _ => {
                let mut runtime = controls.daemon.lock_translate_config();
                if runtime.translate.enabled == enabled {
                    runtime.translate.enabled = controls.config.translate.enabled;
                }
                eprintln!("Could not save the live translation setting");
            }
        }
    }

    fn persist_pin_change(&self) {
        let Some(position) = self.pin_change.lock().unwrap().take() else {
            return;
        };
        let should_persist = {
            let controls = self.controls.lock().unwrap();
            controls.config.translate.pinned_position != position
                && controls.daemon.translate_pinned_position() == position
        };
        if !should_persist {
            return;
        }
        let outcome = GuiConfig::update_serialized(
            &self.data_dir,
            None,
            |_| Ok(()),
            |latest| {
                let mut next = latest.clone();
                next.translate.pinned_position = position;
                Ok(next)
            },
        );
        let mut controls = self.controls.lock().unwrap();
        match outcome {
            Ok(ConfigSaveOutcome::Saved { config, .. }) => {
                controls.config = *config;
            }
            _ => {
                let mut runtime = controls.daemon.lock_translate_config();
                if runtime.translate.pinned_position == position {
                    runtime.translate.pinned_position = controls.config.translate.pinned_position;
                }
                eprintln!("Could not save the translation bar position");
            }
        }
    }

    /// Serialized cross-process configuration update (RFC-001 §8.5).
    /// - Re-checks privacy lock inside the cross-process config mutex before committing.
    /// - Returns HTTP 409 on overlapping field conflicts with `expected_revision`,
    ///   while merging unrelated fields cleanly.
    /// - Never triggers automatic model warmup on save (RFC-001 §4.1).
    /// - Never holds `privacy_lock` or `controls` across disk mutex acquisition.
    fn update_config_serialized(
        self: &Arc<Self>,
        expected_revision: Option<u64>,
        raw_fields: Option<&Value>,
        update: ConfigUpdate,
        enforce_lock_allowlist: bool,
    ) -> ApiResult<GuiConfig> {
        self.check_open()?;
        // Flush any pending HUD mutations before merging on disk.
        self.persist_enter_mode();
        self.persist_think_change();
        self.persist_enabled_change();
        self.persist_pin_change();

        let previous = self.config();
        let resume = update
            .translate
            .as_ref()
            .is_some_and(|t| t.enabled == Some(true));
        let explicit_mode = update.mode;
        let explicit_ext_confirm = update
            .external_local
            .as_ref()
            .and_then(|e| e.local_confirmed_identity.clone());
        let raw_fields_cloned = raw_fields.cloned();
        let state_for_check = Arc::clone(self);

        let outcome = GuiConfig::update_serialized(
            &self.data_dir,
            expected_revision,
            |latest| {
                if enforce_lock_allowlist {
                    let privacy = state_for_check.privacy_lock.read().unwrap();
                    if latest.privacy_lock.enabled && !privacy.unlocked {
                        let Some(raw) = raw_fields_cloned.as_ref() else {
                            bail!(LOCK_DENIED_SENTINEL);
                        };
                        if check_locked_update_allowed(raw).is_err() {
                            bail!(LOCK_DENIED_SENTINEL);
                        }
                    }
                }
                Ok(())
            },
            |latest| {
                let mut next = latest.updated(update)?;
                // Update last_local_target ONLY when user explicitly selects/enables a local target (RFC-001 §2).
                if let Some(BackendMode::BuiltinLocal) = explicit_mode {
                    next.last_local_target = Some(LastLocalTarget::Builtin {
                        preset: next.builtin.preset,
                    });
                } else if let Some(BackendMode::ExternalLocal) = explicit_mode
                    && let Some(identity) = explicit_ext_confirm
                        .or_else(|| next.external_local.local_confirmed_identity.clone())
                    && !next.external_local.base_url.trim().is_empty()
                    && !next.external_local.model.trim().is_empty()
                {
                    next.last_local_target = Some(LastLocalTarget::External {
                        base_url: next.external_local.base_url.clone(),
                        model: next.external_local.model.clone(),
                        service_identity: identity,
                    });
                }
                next.validate()?;
                Ok(next)
            },
        );

        let (config, routing_changed) = match outcome {
            Ok(ConfigSaveOutcome::Saved {
                config,
                routing_changed,
                ..
            }) => (*config, routing_changed),
            Ok(ConfigSaveOutcome::Conflict {
                current_revision,
                current_routing_revision,
                conflicting_fields,
            }) => {
                return Err(ApiError::with_extra(
                    409,
                    anyhow!("配置版本已过期，存在字段冲突，请刷新后重试"),
                    json!({
                        "current_revision": current_revision,
                        "current_routing_revision": current_routing_revision,
                        "conflicting_fields": conflicting_fields,
                    }),
                ));
            }
            Err(err) if err.to_string().contains(LOCK_DENIED_SENTINEL) => {
                return Err(ApiError::locked());
            }
            Err(err) => return Err(ApiError::bad_request(err)),
        };

        #[cfg(all(windows, not(test)))]
        if config.autostart != previous.autostart
            && let Err(error) = crate::gui_window::sync_autostart(config.autostart)
        {
            let prev_clone = previous.clone();
            let _ = GuiConfig::update_serialized(
                &self.data_dir,
                None,
                |_| Ok(()),
                |latest| {
                    let mut restored = latest.clone();
                    restored.autostart = prev_clone.autostart;
                    Ok(restored)
                },
            );
            return Err(ApiError::from(error));
        }

        let theme_changed =
            config.ui_theme != previous.ui_theme || config.ui_color_mode != previous.ui_color_mode;
        let visual = theme_changed.then(|| {
            self.themes
                .lock()
                .unwrap()
                .visual_snapshot(&config.ui_theme, config.ui_color_mode)
        });
        let voice_changed = config.voice_input != previous.voice_input;
        let restart = {
            let mut controls = self.controls.lock().unwrap();
            let need_restart = controls.daemon.is_running()
                && (config.disable_wechat != previous.disable_wechat
                    || config.blocked_processes != previous.blocked_processes
                    || config.adapters_path != previous.adapters_path
                    || config.recall_hud_enabled != previous.recall_hud_enabled
                    || config.recall_hud_hotkey != previous.recall_hud_hotkey
                    || config
                        .retention_days
                        .is_some_and(|days| previous.retention_days.is_none_or(|old| days < old)));
            {
                let mut runtime = controls.daemon.lock_translate_config();
                *runtime = config.clone();
                if resume && !self.coordinator.is_translation_paused_by_compile() {
                    controls.daemon.resume_translate_pause();
                }
            }
            let builtin_lease_changed = config.mode != previous.mode
                || config.builtin.preset != previous.builtin.preset
                || config.builtin.ctx_size != previous.builtin.ctx_size
                || config.builtin.idle_minutes != previous.builtin.idle_minutes
                || config.builtin.llm_root != previous.builtin.llm_root;
            if builtin_lease_changed {
                crate::translate::clear_cached_builtin_lease();
            }
            if need_restart {
                controls.daemon.stop();
            }
            controls.config = config.clone();
            need_restart
        };

        if routing_changed {
            self.external_display_cache.invalidate_all();
        }
        if voice_changed {
            self.controls.lock().unwrap().daemon.sync_voice_config();
        }
        if theme_changed {
            self.controls.lock().unwrap().daemon.notify_theme_changed();
            if let Some(visual) = visual
                && let Some(observer) = self.theme_observer.lock().unwrap().clone()
            {
                observer(visual);
            }
        }
        if restart {
            self.controls.lock().unwrap().start_daemon(self)?;
        }
        Ok(config)
    }

    #[cfg(windows)]
    fn rime_status(&self) -> Value {
        let job_running = self.rime_setup.state().running;
        if !job_running
            && let Some((at, value)) = self.rime_status_cache.lock().unwrap().as_ref()
            && at.elapsed() < RIME_STATUS_CACHE_TTL
        {
            return value.clone();
        }
        let telemetry = self.controls.lock().unwrap().daemon.rime_telemetry();
        #[cfg(not(test))]
        let status = crate::rime_setup::detect_rime_status(&telemetry);
        #[cfg(test)]
        let status = {
            let telemetry = telemetry.snapshot();
            crate::rime_setup::RimeStatus {
                weasel_installed: false,
                weasel_version: None,
                weasel_version_warning: None,
                weasel_ipc_warning: None,
                weasel_needs_signout: false,
                rime_ice_installed: false,
                grammar_installed: false,
                grammar_size_bytes: 0,
                deployer_path: None,
                user_dir: self.data_dir.join("Rime"),
                plugin_deployed: false,
                patched_schemas: Vec::new(),
                detected_schemas: Vec::new(),
                pipe_listening: telemetry.pipe_listening,
                events_received: telemetry.events_received,
                last_event_ms: telemetry.last_event_ms,
            }
        };
        let value = json!(status);
        if !job_running {
            *self.rime_status_cache.lock().unwrap() = Some((Instant::now(), value.clone()));
        }
        value
    }

    #[cfg(windows)]
    fn cached_voice_status(&self) -> Value {
        let job_running = self.voice_setup.state().running;
        if !job_running
            && let Some((at, value)) = self.voice_status_cache.lock().unwrap().as_ref()
            && at.elapsed() < VOICE_STATUS_CACHE_TTL
        {
            return value.clone();
        }
        let value = json!(detect_voice_status(&self.data_dir));
        if !job_running {
            *self.voice_status_cache.lock().unwrap() = Some((Instant::now(), value.clone()));
        }
        value
    }

    fn hardware_recommendation(&self, existing_preset: &str) -> HardwareRecommendation {
        let mut cache = self.hardware_cache.lock().unwrap();
        if let Some((report, _)) = cache.as_ref() {
            return recommend_for_hardware(report, Some(existing_preset));
        }
        #[cfg(test)]
        let report = HardwareReport {
            total_ram_bytes: Some(16 * 1024 * 1024 * 1024),
            avail_ram_bytes: Some(12 * 1024 * 1024 * 1024),
            cpu_avx2: true,
            gpus: Vec::new(),
            cuda_driver_version: None,
            cuda_driver_major: None,
            cuda_driver_minor: None,
            nvml_available: false,
            vulkan_loader_present: false,
            vulkan_non_cpu_devices: Vec::new(),
            vulkan_available: false,
            diagnostics: Vec::new(),
        };
        #[cfg(not(test))]
        let report = crate::local_llm::hardware::detect_hardware();
        let rec = recommend_for_hardware(&report, Some(existing_preset));
        *cache = Some((report, rec.clone()));
        rec
    }

    fn current_builtin_runtime_public(&self, paths: &LlmPaths) -> Option<PublicRuntimeStatus> {
        let state = read_runtime_state(paths).ok().flatten()?;
        let health = probe_health_no_wake(&state.base_url(), Duration::from_millis(800));
        Some(state.public_status(health))
    }

    fn local_llm_snapshot(&self, cfg: &GuiConfig) -> Value {
        let paths = self.llm_paths(cfg);
        let rec = self.hardware_recommendation(cfg.builtin.preset.as_str());
        let rt_manifest = runtime_manifest(rec.recommended_backend);
        let runtime_installed = installed_runtime_exe(&paths, rec.recommended_backend).is_some();
        let installed_backends: Vec<BackendKind> = BackendKind::all()
            .iter()
            .copied()
            .filter(|&b| installed_runtime_exe(&paths, b).is_some())
            .collect();
        let presets: Vec<Value> = MODEL_MANIFESTS
            .iter()
            .map(|m| {
                let path = paths.model_path(m.local_filename);
                let installed = is_model_file_valid(&path, m.quantization);
                json!({
                    "id": m.id,
                    "display_name": m.display_name,
                    "quantization": m.quantization,
                    "filename": m.local_filename,
                    "download_bytes": m.primary_size_bytes,
                    "min_vram_bytes": m.min_vram_bytes,
                    "min_ram_bytes": m.min_ram_bytes,
                    "is_default": m.is_default,
                    "installed": installed,
                })
            })
            .collect();
        let mut installed_models = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&paths.models_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("gguf"))
                    && let Ok(meta) = std::fs::symlink_metadata(&p)
                    && meta.is_file()
                {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    installed_models.push(json!({
                        "filename": name,
                        "size_bytes": meta.len(),
                    }));
                }
            }
        }
        let disk_free_bytes = check_disk_space(&paths.llm_root, 0)
            .ok()
            .map(|d| d.free_bytes);
        let runtime_status = self.current_builtin_runtime_public(&paths);
        json!({
            "llm_root": paths.llm_root,
            "disk_free_bytes": disk_free_bytes,
            "hardware_recommendation": rec,
            "recommended_runtime": {
                "backend": rt_manifest.backend,
                "display_name": rt_manifest.backend.display_name(),
                "build_tag": rt_manifest.build_tag,
                "version": rt_manifest.version,
                "download_bytes": rt_manifest.total_download_bytes(),
                "installed": runtime_installed,
            },
            "installed_backends": installed_backends,
            "presets": presets,
            "runtime": runtime_status,
            "installed_models": installed_models,
        })
    }

    /// Reads 20-second display-only external service cache.
    /// NEVER used for unload authorization or busy checks!
    fn cached_external_display(&self, cfg: &GuiConfig) -> Option<DiscoveredService> {
        let base_url = cfg.external_local.base_url.trim();
        if base_url.is_empty() {
            return None;
        }
        let origin = normalize_origin(base_url).ok()?;
        if let Some(hit) = self
            .external_display_cache
            .get(&origin, cfg.routing_revision)
        {
            return Some(hit);
        }
        #[cfg(test)]
        {
            let _ = &self.external_fetch_lock;
            None
        }
        #[cfg(not(test))]
        {
            let _inflight = self.external_fetch_lock.lock().unwrap();
            if let Some(hit) = self
                .external_display_cache
                .get(&origin, cfg.routing_revision)
            {
                return Some(hit);
            }
            let api_key = match (
                cfg.external_local.api_key.as_deref(),
                cfg.external_local.api_key_origin.as_deref(),
            ) {
                (Some(k), Some(bound)) if bound == origin => Some(k),
                _ => None,
            };
            let svc = probe_service_with_key(base_url, api_key, "saved", Duration::from_secs(2))?;
            self.external_display_cache
                .put(&origin, cfg.routing_revision, svc.clone());
            Some(svc)
        }
    }

    fn external_local_snapshot(&self, cfg: &GuiConfig) -> Value {
        let origin = (!cfg.external_local.base_url.trim().is_empty())
            .then(|| normalize_origin(cfg.external_local.base_url.trim()).ok())
            .flatten();
        let cached = self.cached_external_display(cfg);
        let log_policy = cached
            .as_ref()
            .map_or(RequestLogPolicy::Unknown, |s| s.request_log_policy);
        let current_identity = cached.as_ref().and_then(|s| s.instance_identity.as_deref());
        let trust_confirmed = cfg
            .external_local
            .local_confirmed_identity
            .as_deref()
            .is_some_and(|saved| current_identity.is_none_or(|cur| cur == saved));
        let trust_unknown_log_policy = cfg
            .external_local
            .trusted_unknown_log_policy_identity
            .as_deref()
            .is_some_and(|saved| current_identity.is_none_or(|cur| cur == saved));
        let strata_unload_authorized = cfg
            .external_local
            .strata_unload_authorized_identity
            .as_deref()
            .is_some_and(|saved| current_identity.is_none_or(|cur| cur == saved));
        json!({
            "base_url": cfg.external_local.base_url,
            "origin": origin,
            "model": cfg.external_local.model,
            "has_api_key": cfg.external_local.api_key.is_some(),
            "api_key_origin": cfg.external_local.api_key_origin,
            "log_policy": log_policy,
            "trust_confirmed": trust_confirmed,
            "trust_unknown_log_policy": trust_unknown_log_policy,
            "strata_unload_authorized": strata_unload_authorized,
            "is_strata": cached.as_ref().is_some_and(|s| s.is_strata),
            "reachability": cached.as_ref().map(|s| s.reachability),
            "auth_required": cached.as_ref().is_some_and(|s| s.auth_required || s.reachability == ServiceReachability::AuthRequired),
            "models": cached.as_ref().map(|s| &s.models),
            "capacity": cached.as_ref().map(|s| &s.capacity),
        })
    }

    fn active_local_target_summary(&self, cfg: &GuiConfig) -> Value {
        match resolve_active_local_selection(cfg) {
            Ok(Some(LocalTargetSelection::Builtin { preset })) => {
                let paths = self.llm_paths(cfg);
                let manifest = model_manifest(preset.as_str());
                let installed = manifest.is_some_and(|m| {
                    is_model_file_valid(&paths.model_path(m.local_filename), m.quantization)
                });
                json!({
                    "available": installed,
                    "kind": "builtin_local",
                    "preset": preset.as_str(),
                    "model": manifest.map_or(preset.as_str(), |m| m.display_name),
                    "reason": (!installed).then_some("内置模型尚未安装，请在「模型配置」中准备"),
                })
            }
            Ok(Some(LocalTargetSelection::External {
                base_url,
                model,
                expected_identity,
            })) => json!({
                "available": expected_identity.is_some(),
                "kind": "external_local",
                "origin": normalize_origin(&base_url).ok(),
                "model": model,
                "confirmed": expected_identity.is_some(),
                "reason": expected_identity.is_none().then_some("本机服务尚未完成身份与记录策略确认"),
            }),
            Ok(None) => json!({
                "available": false,
                "kind": "none",
                "reason": "未选择可用的本机推理模型，实时翻译已暂停（复盘远程 API 不会用于翻译）",
            }),
            Err(err) => json!({
                "available": false,
                "kind": "error",
                "reason": err.to_string(),
            }),
        }
    }

    fn active_translate_target_summary(&self, cfg: &GuiConfig, active_local: &Value) -> Value {
        if !cfg.translate.is_cloud() {
            return active_local.clone();
        }
        let provider = cfg.translate.cloud.provider;
        if provider.is_custom() {
            let custom = &cfg.translate.cloud.custom;
            let endpoint = custom.endpoint.trim();
            let model = custom.model.trim();
            let available = !endpoint.is_empty() && !model.is_empty();
            let reason = if endpoint.is_empty() {
                Some("请先填写自定义节点的地址".to_owned())
            } else if model.is_empty() {
                Some("请先填写自定义节点的模型名称".to_owned())
            } else {
                None
            };
            return json!({
                "available": available,
                "kind": "cloud",
                "provider": provider.id(),
                "provider_name": provider.display_name(),
                "model": model,
                "origin": custom.origin(),
                "reason": reason,
            });
        }
        let has_key = cfg
            .translate
            .cloud
            .builtin_slot(provider)
            .and_then(|s| s.api_key.as_deref())
            .map(str::trim)
            .is_some_and(|k| !k.is_empty());
        json!({
            "available": has_key,
            "kind": "cloud",
            "provider": provider.id(),
            "provider_name": provider.display_name(),
            "model": provider.fixed_model().unwrap_or(""),
            "origin": provider.official_origin(),
            "reason": (!has_key).then(|| format!("请先为「{}」填写或复用 API 密钥", provider.display_name())),
        })
    }

    fn translate_cloud_providers_json() -> Value {
        Value::Array(
            TranslateCloudProvider::ALL
                .into_iter()
                .map(|p| {
                    json!({
                        "id": p.id(),
                        "name": p.display_name(),
                        "pill_label": p.pill_label(),
                        "is_custom": p.is_custom(),
                        "official_origin": p.official_origin(),
                        "fixed_model": p.fixed_model(),
                    })
                })
                .collect(),
        )
    }

    fn initial_tab(&self, cfg: &GuiConfig) -> &'static str {
        if cfg.privacy_lock.enabled || cfg.onboarding_dismissed {
            return "memory";
        }
        if cfg.mode == BackendMode::RemoteApi
            && !cfg.remote_api.endpoint.trim().is_empty()
            && !cfg.remote_api.model.trim().is_empty()
        {
            return "memory";
        }
        if cfg.mode == BackendMode::ExternalLocal
            && !cfg.external_local.base_url.trim().is_empty()
            && !cfg.external_local.model.trim().is_empty()
        {
            return "memory";
        }
        if self
            .with_read_store(|store| store.active_commits(Some(1)))
            .is_ok_and(|commits| !commits.is_empty())
        {
            return "memory";
        }
        let paths = self.llm_paths(cfg);
        let ready = model_manifest(cfg.builtin.preset.as_str()).is_some_and(|m| {
            is_model_file_valid(&paths.model_path(m.local_filename), m.quantization)
        });
        if ready { "memory" } else { "model" }
    }

    fn snapshot(&self) -> Result<Value> {
        let (daemon_running, daemon_error, daemon_pause) = {
            let controls = self.controls.lock().unwrap();
            (
                controls.daemon.is_running(),
                controls.daemon.last_error(),
                controls.daemon.translate_pause_snapshot(),
            )
        };
        let config = self.config();
        let compile_pause = self.coordinator.active_pause_reason();
        let local_llm = self.local_llm_snapshot(&config);
        let external_local = self.external_local_snapshot(&config);
        let active_local_target = self.active_local_target_summary(&config);
        let active_translate_target =
            self.active_translate_target_summary(&config, &active_local_target);

        let privacy = self.privacy_lock.read().unwrap();
        let locked = config.privacy_lock.enabled && !privacy.unlocked;
        let setup_job = json!(self.llm_setup.state());
        let (stats, latest, job, trace_report_ids, daily_review_status, impact_warning) = if locked
        {
            let (running, cancelling) = {
                let job = self.compile.lock().unwrap();
                (job.running, job.cancelling)
            };
            let phase = if cancelling {
                "cancelling"
            } else if running {
                "running"
            } else {
                "idle"
            };
            let dr = self
                .daily_review_status
                .lock()
                .unwrap()
                .redacted(config.daily_review.enabled);
            (
                Value::Null,
                Value::Null,
                json!({
                    "running": running,
                    "phase": phase,
                    "cancelling": cancelling,
                }),
                None,
                dr,
                false,
            )
        } else {
            let (stats, latest) = self
                .with_read_store(|store| Ok((store.stats()?, store.latest_compilation(None)?)))?;
            let dr = self.daily_review_status.lock().unwrap().clone();
            let warning = config.mode == BackendMode::RemoteApi
                && config.daily_review.enabled
                && config.daily_review.target == DailyReviewTarget::FollowMain;
            let light_job = self.compile.lock().unwrap().without_trace();
            let report_ids = self.trace_report_ids();
            (
                json!(stats),
                json!(latest),
                json!(light_job),
                Some(report_ids),
                json!(dr),
                warning,
            )
        };
        let mut pause_json = json!(daemon_pause);
        pause_json["compile_paused"] = json!(compile_pause.is_some());
        if !locked {
            pause_json["compile_pause_reason"] = json!(compile_pause);
        }
        let mut state = json!({
            "data_dir": self.data_dir,
            "config_revision": config.config_revision,
            "routing_revision": config.routing_revision,
            "daemon_running": daemon_running,
            "daemon_error": daemon_error,
            "translate_pause": pause_json,
            "config": privacy.public_config(&config),
            "privacy_lock": privacy.status(config.privacy_lock.enabled),
            "default_prompts": {
                "daily": default_prompt_instructions(Perspective::Daily),
                "weekly": default_prompt_instructions(Perspective::Weekly),
                "handoff": default_prompt_instructions(Perspective::Handoff),
            },
            "stats": stats,
            "local_llm": local_llm,
            "external_local": external_local,
            "active_local_target": active_local_target,
            "active_translate_target": active_translate_target,
            "translate_cloud_providers": Self::translate_cloud_providers_json(),
            "setup_job": setup_job,
            "compile_job": job,
            "daily_review_status": daily_review_status,
            "daily_review_impact_warning": impact_warning,
            "latest_compilation": latest,
            "update": self.updater.status_snapshot(&config.update),
        });
        if let Some(ids) = trace_report_ids {
            state["trace_report_ids"] = json!(ids);
        }
        drop(privacy);
        #[cfg(windows)]
        {
            let mut state = state;
            state["rime"] = self.rime_status();
            state["rime_setup_job"] = json!(self.rime_setup.state());
            state["voice"] = self.cached_voice_status();
            state["voice_setup_job"] = json!(self.voice_setup.state());
            Ok(state)
        }
        #[cfg(not(windows))]
        Ok(state)
    }

    fn record_compile_history(&self, job: &CompileJob) {
        let Some(job_id) = job.job_id.clone() else {
            return;
        };
        self.compile_history
            .lock()
            .unwrap()
            .insert(job_id, job.clone());
    }

    fn trace_report_ids(&self) -> Vec<i64> {
        let mut ids = Vec::new();
        {
            let cur = self.compile.lock().unwrap();
            if cur.trace.is_some()
                && let Some(id) = cur
                    .report
                    .as_ref()
                    .and_then(|r| r.get("id"))
                    .and_then(Value::as_i64)
            {
                ids.push(id);
            }
        }
        {
            let hist = self.compile_history.lock().unwrap();
            for job in hist.by_job.values() {
                if job.trace.is_some()
                    && let Some(id) = job
                        .report
                        .as_ref()
                        .and_then(|r| r.get("id"))
                        .and_then(Value::as_i64)
                    && !ids.contains(&id)
                {
                    ids.push(id);
                }
            }
        }
        ids
    }

    fn find_compile_job_by_report_id(&self, report_id: i64) -> Option<CompileJob> {
        {
            let cur = self.compile.lock().unwrap();
            if cur.trace.is_some()
                && cur
                    .report
                    .as_ref()
                    .and_then(|r| r.get("id"))
                    .and_then(Value::as_i64)
                    == Some(report_id)
            {
                return Some(cur.clone());
            }
        }
        let hist = self.compile_history.lock().unwrap();
        hist.order
            .iter()
            .rev()
            .filter_map(|id| hist.by_job.get(id))
            .find(|job| {
                job.trace.is_some()
                    && job
                        .report
                        .as_ref()
                        .and_then(|r| r.get("id"))
                        .and_then(Value::as_i64)
                        == Some(report_id)
            })
            .cloned()
    }

    fn find_compile_job_by_id(&self, job_id: &str) -> Option<CompileJob> {
        {
            let cur = self.compile.lock().unwrap();
            if cur.job_id.as_deref() == Some(job_id) {
                return Some(cur.clone());
            }
        }
        self.compile_history.lock().unwrap().get(job_id).cloned()
    }

    fn clear_in_memory_compile_traces(&self) {
        {
            let mut cur = self.compile.lock().unwrap();
            if !cur.running {
                cur.trace = None;
                cur.has_trace = false;
                cur.audit.clear();
            }
        }
        self.compile_history.lock().unwrap().clear();
    }

    fn start_compile(
        self: &Arc<Self>,
        perspective: Perspective,
        range: CompileRange,
    ) -> ApiResult<CompileJob> {
        self.start_compile_with_source(perspective, range, ExecutionSource::ManualGui, None, None)
    }

    fn start_compile_with_source(
        self: &Arc<Self>,
        perspective: Perspective,
        range: CompileRange,
        execution_source: ExecutionSource,
        fixed_job_id: Option<String>,
        override_mode: Option<(BackendMode, Option<BuiltinPreset>)>,
    ) -> ApiResult<CompileJob> {
        self.check_open().map_err(ApiError::from)?;
        let mut config = self.config();
        if let Some((mode, preset)) = override_mode {
            config.mode = mode;
            if let Some(preset) = preset {
                config.builtin.preset = preset;
            }
        }
        let job_id = fixed_job_id.unwrap_or_else(|| {
            let prefix = match execution_source {
                ExecutionSource::ScheduledDaily => "sched",
                _ => "gui",
            };
            format!("{prefix}-{}", hex::encode(&Vault::generate_key()[..8]))
        });
        // Acquire exclusive cross-process compile lease FIRST (RFC-001 §5.1).
        let lease = self
            .coordinator
            .acquire(&job_id, execution_source)
            .map_err(|err| ApiError::with_status(409, err))?;
        let lease_gen = lease.lease_generation();
        let initial = {
            let mut job = self.compile.lock().unwrap();
            if job.running {
                let _ = lease.release();
                return Err(ApiError::with_status(
                    409,
                    anyhow!("analysis is already running"),
                ));
            }
            *job = CompileJob {
                job_id: Some(job_id.clone()),
                execution_source: Some(execution_source),
                range: Some(CompileJobRange::from(range)),
                running: true,
                phase: "acquiring",
                cancelling: false,
                perspective: Some(perspective),
                chunk_index: None,
                chunk_total: None,
                coverage_gaps: Vec::new(),
                is_complete: None,
                budget_error: None,
                fallback_download_required: None,
                error: None,
                report: None,
                audit: Vec::new(),
                started_at_ms: Some(crate::unix_time_ms()),
                completed_at_ms: None,
                has_trace: false,
                trace: None,
            };
            job.clone()
        };
        self.record_compile_history(&initial);

        let state = Arc::clone(self);
        let mut lease = lease;
        if let Err(error) = thread::Builder::new()
            .name("GUI memory analysis".into())
            .spawn(move || {
                let _ = lease.set_phase(CompilePhase::Preparing);
                {
                    let mut job = state.compile.lock().unwrap();
                    if job.job_id.as_deref() == Some(job_id.as_str()) {
                        job.phase = "preparing";
                    }
                }
                let result = state.run_compile_job(
                    &job_id,
                    lease_gen,
                    &lease,
                    perspective,
                    range,
                    execution_source,
                    &config,
                );
                let cancelled = lease.is_cancel_requested();
                // Keep lease alive during cancelling cleanup until finished (RFC-001 §5.1).
                let final_job = {
                    let mut job = state.compile.lock().unwrap();
                    if job.job_id.as_deref() == Some(job_id.as_str()) {
                        let done_ms = crate::unix_time_ms();
                        job.running = false;
                        job.cancelling = false;
                        job.completed_at_ms = Some(done_ms);
                        if let Some(trace) = job.trace.as_mut() {
                            trace.completed_at_ms = Some(done_ms);
                            if cancelled
                                && let Some(step) = trace.steps.last_mut()
                                && step.status == "running"
                            {
                                step.status = "cancelled";
                            }
                        }
                        if cancelled {
                            job.phase = "cancelled";
                            job.error = Some("复盘已取消".into());
                        } else {
                            match result {
                                Ok(report) => {
                                    job.phase = "ready";
                                    job.is_complete = report
                                        .get("is_complete")
                                        .and_then(Value::as_bool)
                                        .or(Some(true));
                                    job.report = Some(report);
                                }
                                Err(err) => {
                                    if let Some(budget) =
                                        err.downcast_ref::<CompileBudgetExceeded>()
                                    {
                                        job.phase = "budget_exceeded";
                                        job.budget_error = Some(budget.clone());
                                        job.error = Some(budget.to_string());
                                    } else {
                                        job.phase = "error";
                                        job.fallback_download_required =
                                            fallback_download_required_json(&err);
                                        job.error = Some(format!("{err:#}"));
                                    }
                                }
                            }
                        }
                        job.clone()
                    } else {
                        job.clone()
                    }
                };
                if execution_source == ExecutionSource::ScheduledDaily {
                    let (local_date, _, _) = local_date_hm_and_day_start(crate::unix_time_ms());
                    let (status_str, reason_opt, is_complete, gaps) = if cancelled {
                        (
                            "skipped",
                            Some("cancelled".to_owned()),
                            Some(false),
                            Vec::new(),
                        )
                    } else if final_job.phase == "ready" {
                        (
                            "completed",
                            None,
                            final_job.is_complete,
                            final_job.coverage_gaps.clone(),
                        )
                    } else {
                        (
                            "failed",
                            final_job.error.clone(),
                            Some(false),
                            final_job.coverage_gaps.clone(),
                        )
                    };
                    if let Ok(q) = QueueV2::open(state.data_dir.join("queue-v2.sqlite3")) {
                        let _ = q.update_scheduled_run_status(
                            DEFAULT_SCHEDULE_ID,
                            &local_date,
                            Some(&job_id),
                            status_str,
                            reason_opt.as_deref(),
                        );
                    }
                    let mut dr = state.daily_review_status.lock().unwrap();
                    dr.last_run_date = Some(local_date);
                    dr.last_status = Some(status_str.to_owned());
                    dr.last_skip_reason = if status_str == "completed" {
                        None
                    } else {
                        reason_opt
                    };
                    dr.last_job_id = Some(job_id.clone());
                    dr.is_complete = is_complete;
                    dr.coverage_gaps = gaps;
                    dr.range_start_ms = range.since_ms.map(|v| v as i64);
                    dr.range_end_ms = range.until_ms.map(|v| v as i64);
                    dr.updated_at_ms = Some(crate::unix_time_ms());
                }
                state.record_compile_history(&final_job);
                let _ = lease.release();
            })
        {
            // Spawn failed: moved lease guard inside closure already dropped and released the lease.
            let mut job = self.compile.lock().unwrap();
            job.running = false;
            job.cancelling = false;
            job.phase = "error";
            job.error = Some(error.to_string());
            let snap = job.clone();
            drop(job);
            self.record_compile_history(&snap);
            return Err(ApiError::from(anyhow::Error::from(error)));
        }
        Ok(initial)
    }

    fn cancel_compile(&self, job_id: &str) -> ApiResult<CompileJob> {
        let job_id = job_id.trim();
        if job_id.is_empty() {
            return Err(ApiError::bad_request(anyhow!("job_id is required")));
        }
        // Try coordinator first for live lease cancellation.
        match self.coordinator.request_cancel(job_id)? {
            CancelOutcome::Cancelling | CancelOutcome::AlreadyCancelling => {
                if let Some((active_id, flag)) = self.active_compile_cancel.lock().unwrap().as_ref()
                    && active_id == job_id
                {
                    flag.store(true, Ordering::Release);
                }
                if let Ok(queue) = QueueV2::open(self.data_dir.join("queue-v2.sqlite3")) {
                    let _ = queue.request_cancel(job_id);
                }
                let snap = {
                    let mut job = self.compile.lock().unwrap();
                    if job.job_id.as_deref() == Some(job_id) && job.running {
                        job.phase = "cancelling";
                        job.cancelling = true;
                        job.clone()
                    } else {
                        let hist = self.compile_history.lock().unwrap().get(job_id).cloned();
                        hist.unwrap_or_else(|| job.clone())
                    }
                };
                self.record_compile_history(&snap);
                return Ok(snap);
            }
            CancelOutcome::NotFound => {}
        }
        // Idempotent response for already-finished / already-cancelled known job_id.
        if let Some(prev) = self.compile_history.lock().unwrap().get(job_id).cloned() {
            return Ok(prev);
        }
        // Unknown job_id -> 404 (old/foreign ID never affects any active job).
        Err(ApiError::with_status(
            404,
            anyhow!("compile job not found: {job_id}"),
        ))
    }

    fn vault(&self) -> Result<Vault> {
        let key = load_or_create_vault_key(&self.data_dir)?;
        Vault::open(self.data_dir.join("vault.sqlite3"), &key).context("open local vault")
    }

    fn ensure_legacy_queue_quarantined(&self) {
        if !self.legacy_queue_quarantined.swap(true, Ordering::AcqRel) {
            let _ = quarantine_legacy_queue(self.data_dir.join("queue.sqlite3"));
        }
    }

    fn build_compile_backend(
        &self,
        config: &GuiConfig,
        cancel_flag: Arc<AtomicBool>,
        trace_observer: Option<TraceObserver>,
    ) -> Result<CompiledBackendParts> {
        let timeout = Duration::from_secs(config.timeout_secs);
        match config.mode {
            BackendMode::BuiltinLocal => {
                let paths = self.llm_paths(config);
                let preset_id = config.builtin.preset.as_str();
                let manifest = model_manifest(preset_id)
                    .with_context(|| format!("未知内置模型预设：{preset_id}"))?;
                let model_path = paths.model_path(manifest.local_filename);
                ensure!(
                    is_model_file_valid(&model_path, manifest.quantization),
                    "内置模型尚未安装，请在「模型配置 → 内置模型」中下载或导入"
                );
                let rec = self.hardware_recommendation(preset_id);
                let lease = acquire_builtin_runtime_seam(
                    &paths,
                    model_path,
                    preset_id,
                    config.builtin.ctx_size,
                    config.builtin.idle_minutes,
                    Duration::from_secs(120),
                    rec.recommended_backend,
                    &rec.fallback_backends,
                )?;
                let verified = verify_local_service_endpoint(&lease.base_url())?;
                let resolver = PinnedSocketResolver::new(vec![verified.socket_addr])?;
                let ctx = (lease.state.ctx_size > 0).then_some(lease.state.ctx_size as usize);
                let budget = resolve_compile_budget(ctx, config.analysis_think);
                let mut backend = OpenAiCompatBackend::new_with_resolver(
                    &verified.base_url,
                    Some(lease.api_key()),
                    lease.model_id(),
                    timeout,
                    None,
                    resolver,
                    None,
                )?
                .with_prompts(config.prompts.clone())
                .with_param_mode(ApiParamMode::LocalCompat)
                .with_enable_thinking(Some(config.analysis_think))
                .with_token_budget(typeriary_poc_privacy_gateway::gateway::TokenBudget {
                    max_output_tokens: budget.output_reserve_tokens as u32,
                    reasoning_tokens: None,
                })
                .with_cancel_flag(cancel_flag)
                .with_stream(true);
                if let Some(observer) = trace_observer {
                    backend = backend.with_trace_observer(observer);
                }
                let identity = lease.state.instance_id.clone();
                let model_id = lease.model_id().to_owned();
                Ok((
                    Box::new(backend),
                    Some(lease),
                    "builtin_local",
                    identity,
                    model_id,
                    ctx,
                ))
            }
            BackendMode::ExternalLocal => {
                let verified = verify_local_service_endpoint(&config.external_local.base_url)?;
                let origin = verified.origin.clone();
                let api_key = match (
                    &config.external_local.api_key,
                    config.external_local.api_key_origin.as_deref(),
                ) {
                    (Some(k), Some(bound)) if bound == origin => Some(k.as_str()),
                    _ => None,
                };
                let model = config.external_local.model.trim();
                ensure!(!model.is_empty(), "请先选择本机引擎模型");
                // Defect #7 (RFC-001 §7.1): use probed external model metadata context length
                // when available, probing live if the 20s display cache expired or omitted it,
                // else None (-> conservative 8K cap). NEVER pass config.builtin.ctx_size for
                // external_local!
                let mut external_ctx = self
                    .external_display_cache
                    .get(&origin, config.routing_revision)
                    .and_then(|svc| resolve_discovered_model_context(&svc, model));
                if external_ctx.is_none()
                    && let Some(probed) = probe_service_with_key(
                        &verified.base_url,
                        api_key,
                        "compile",
                        Duration::from_secs(3),
                    )
                {
                    external_ctx = resolve_discovered_model_context(&probed, model);
                    self.external_display_cache
                        .put(&origin, config.routing_revision, probed);
                }
                let budget = resolve_compile_budget(external_ctx, config.analysis_think);
                let resolver = PinnedSocketResolver::new(vec![verified.socket_addr])?;
                let mut backend = OpenAiCompatBackend::new_with_resolver(
                    &verified.base_url,
                    api_key,
                    model,
                    timeout,
                    None,
                    resolver,
                    None,
                )?
                .with_prompts(config.prompts.clone())
                .with_param_mode(ApiParamMode::LocalCompat)
                .with_enable_thinking(Some(config.analysis_think))
                .with_token_budget(typeriary_poc_privacy_gateway::gateway::TokenBudget {
                    max_output_tokens: budget.output_reserve_tokens as u32,
                    reasoning_tokens: None,
                })
                .with_cancel_flag(cancel_flag)
                .with_stream(true);
                if let Some(observer) = trace_observer {
                    backend = backend.with_trace_observer(observer);
                }
                let identity = verified.service_identity;
                Ok((
                    Box::new(backend),
                    None,
                    "external_local",
                    identity,
                    model.to_owned(),
                    external_ctx,
                ))
            }
            BackendMode::RemoteApi => {
                // Defect #3 (RFC-001 §2.1(4), §6): pin verified DNS IPs and enforce RemoteStrict!
                let (mut backend, origin) = build_remote_openai_backend(
                    &config.remote_api.endpoint,
                    match (
                        &config.remote_api.api_key,
                        config.remote_api.api_key_origin.as_deref(),
                    ) {
                        (Some(k), Some(bound)) => Some((k.as_str(), bound)),
                        _ => None,
                    },
                    config.remote_api.model.trim(),
                    timeout,
                    Some(config.prompts.clone()),
                )?;
                backend = backend.with_cancel_flag(cancel_flag).with_stream(true);
                if let Some(observer) = trace_observer {
                    backend = backend.with_trace_observer(observer);
                }
                let model = config.remote_api.model.trim();
                // Defect #7 (RFC-001 §7.1): NEVER pass config.builtin.ctx_size for remote_api!
                Ok((
                    Box::new(backend),
                    None,
                    "remote_api",
                    origin,
                    model.to_owned(),
                    None,
                ))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_compile_job(
        self: &Arc<Self>,
        job_id: &str,
        lease_gen: u64,
        lease: &crate::inference::coordination::CompileLeaseGuard,
        perspective: Perspective,
        range: CompileRange,
        execution_source: ExecutionSource,
        config: &GuiConfig,
    ) -> Result<Value> {
        self.ensure_legacy_queue_quarantined();
        let store = MemoryStore::open(&self.data_dir)?;
        let revisions = store.revisions()?;
        let mut vault = self.vault()?;
        // Defect #5 (RFC-001 §8.4): read the real privacy_revision from vault instead of hardcoded 1.
        let privacy_revision = vault.privacy_revision()?;
        let queue_v2 = QueueV2::open(self.data_dir.join("queue-v2.sqlite3"))
            .context("open queue-v2.sqlite3")?;

        if lease.is_cancel_requested() {
            bail!("cancelled before start");
        }

        let cancel_flag = Arc::new(AtomicBool::new(lease.is_cancel_requested()));
        *self.active_compile_cancel.lock().unwrap() =
            Some((job_id.to_owned(), Arc::clone(&cancel_flag)));
        struct ActiveCancelGuard<'a> {
            slot: &'a Mutex<Option<(String, Arc<AtomicBool>)>>,
            job_id: &'a str,
        }
        impl Drop for ActiveCancelGuard<'_> {
            fn drop(&mut self) {
                let mut guard = self.slot.lock().unwrap();
                if guard.as_ref().is_some_and(|(id, _)| id == self.job_id) {
                    *guard = None;
                }
            }
        }
        let _cancel_guard = ActiveCancelGuard {
            slot: &self.active_compile_cancel,
            job_id,
        };

        let stage_label = Arc::new(Mutex::new("单次直出分析".to_owned()));
        let stage_label_obs = Arc::clone(&stage_label);
        let state_obs = Arc::clone(self);
        let job_id_obs = job_id.to_owned();
        let cancel_obs = Arc::clone(&cancel_flag);
        let trace_observer: TraceObserver = Arc::new(move |ev: AgentTraceEvent| {
            let label = stage_label_obs.lock().unwrap().clone();
            let is_cancelled = cancel_obs.load(Ordering::Acquire);
            let mut job = state_obs.compile.lock().unwrap();
            if job.job_id.as_deref() != Some(job_id_obs.as_str()) {
                return;
            }
            let is_new_call = !ev.completed
                && ev.duration_ms == 0
                && ev.thinking.is_empty()
                && ev.raw_output.is_empty();
            let status = if is_cancelled && ev.error.is_some() {
                "cancelled"
            } else if ev.error.is_some() {
                "error"
            } else if ev.completed {
                "done"
            } else {
                "running"
            };
            job.has_trace = true;
            let trace = job.trace.get_or_insert_with(|| CompileAgentTrace {
                backend_kind: String::new(),
                model_id: ev.model.clone(),
                thinking_requested: false,
                started_at_ms: crate::unix_time_ms(),
                completed_at_ms: None,
                steps: Vec::new(),
                entity_map: BTreeMap::new(),
            });
            if is_new_call || trace.steps.is_empty() {
                let next_idx = trace.steps.len() + 1;
                trace.steps.push(CompileTraceStep {
                    step_index: next_idx,
                    stage_label: label,
                    status,
                    model: ev.model,
                    system_prompt: ev.system_prompt,
                    user_payload: ev.user_payload,
                    request_meta: ev.request_params_summary,
                    thinking: ev.thinking,
                    raw_output: ev.raw_output,
                    finish_reason: ev.finish_reason,
                    ttft_ms: ev.ttft_ms,
                    duration_ms: ev.duration_ms,
                    error: ev.error,
                });
            } else if let Some(step) = trace.steps.last_mut() {
                step.status = status;
                step.model = ev.model;
                step.system_prompt = ev.system_prompt;
                step.user_payload = ev.user_payload;
                step.request_meta = ev.request_params_summary;
                step.thinking = ev.thinking;
                step.raw_output = ev.raw_output;
                step.finish_reason = ev.finish_reason;
                step.ttft_ms = ev.ttft_ms;
                step.duration_ms = ev.duration_ms;
                step.error = ev.error;
            }
        });

        let (backend, _runtime_lease, backend_kind, service_identity, model_id, effective_ctx) =
            self.build_compile_backend(config, Arc::clone(&cancel_flag), Some(trace_observer))?;

        let thinking_requested = config.analysis_think && backend_kind != "remote_api";
        {
            let mut job = self.compile.lock().unwrap();
            if job.job_id.as_deref() == Some(job_id) {
                let started_ms = job.started_at_ms.unwrap_or_else(crate::unix_time_ms);
                job.has_trace = true;
                job.trace = Some(CompileAgentTrace {
                    backend_kind: backend_kind.to_owned(),
                    model_id: model_id.clone(),
                    thinking_requested,
                    started_at_ms: started_ms,
                    completed_at_ms: None,
                    steps: Vec::new(),
                    entity_map: BTreeMap::new(),
                });
            }
        }

        let source_label = match execution_source {
            ExecutionSource::ScheduledDaily => "scheduled_daily",
            ExecutionSource::Cli => "manual_cli",
            ExecutionSource::Mcp => "manual_mcp",
            ExecutionSource::ManualGui => "manual_gui",
        };
        let target = JobTarget {
            target_kind: backend_kind.to_owned(),
            service_identity: service_identity.clone(),
            model_id: model_id.clone(),
            routing_revision: config.routing_revision,
            auth_scope: source_label.into(),
        };
        let now_ms = crate::unix_time_ms() as i64;
        let lease_ms = config.timeout_secs.saturating_add(60).saturating_mul(1000) as i64;
        let new_job = NewJobV2 {
            job_id: job_id.to_owned(),
            purpose: "compile".into(),
            execution_source: source_label.into(),
            target: target.clone(),
            range_start_ms: range.since_ms.unwrap_or(0) as i64,
            range_end_ms: range.until_ms.unwrap_or(now_ms as u64) as i64,
            tz_name: "local".into(),
            project_filter: None,
            perspective: match perspective {
                Perspective::Daily => "daily",
                Perspective::Weekly => "weekly",
                Perspective::Handoff => "handoff",
            }
            .to_owned(),
            prompt_version: PROMPT_VERSION_PHASE2.into(),
            privacy_revision,
            source_revision: revisions.source_revision,
            source_refs_json: "[]".into(),
            deadline_ms: now_ms.saturating_add(lease_ms),
            created_at_ms: now_ms,
        };
        queue_v2.enqueue(&new_job)?;
        // Defect #1 (RFC-001 §8.3): correct arg order is claim(&target, now_ms, lease_ms).
        let claimed = queue_v2
            .claim(&target, now_ms, lease_ms)?
            .ok_or_else(|| anyhow!("failed to claim queue-v2 compile job"))?;

        if lease.is_cancel_requested() {
            let _ = queue_v2.mark_cancelled(job_id, Some(claimed.lease_generation));
            bail!("cancelled");
        }

        let _ = self
            .coordinator
            .update_phase(job_id, lease_gen, CompilePhase::Running);
        {
            let mut job = self.compile.lock().unwrap();
            if job.job_id.as_deref() == Some(job_id) && !job.cancelling {
                job.phase = "running";
            }
        }

        let custom_prompt = config.prompts.for_perspective(perspective);
        let budget = resolve_compile_budget(effective_ctx, config.analysis_think);
        let result = compile_layered_in_range(
            &store,
            &mut vault,
            backend.as_ref(),
            LayeredSummaryOptions {
                perspective,
                range,
                register_peers: config.register_peers,
                custom_prompt,
                budget,
                tokenizer: None,
                backend_kind,
                service_identity: Some(&service_identity),
                model_id: Some(&model_id),
                prompt_version: PROMPT_VERSION_PHASE2,
                tz_name: "local",
                tz_offset_ms: None,
                project_filter: None,
                privacy_revision: Some(privacy_revision),
                expected_destructive_revision: Some(revisions.destructive_revision),
                cancel_flag: Some(cancel_flag.as_ref()),
                allow_reuse: true,
                lease_ms: Some(lease_ms),
            },
            |rows| {
                if lease.is_cancel_requested() {
                    cancel_flag.store(true, Ordering::Release);
                    bail!("cancelled");
                }
                let entity_map = self
                    .vault()
                    .and_then(|v| v.list_entities())
                    .map(|entities| {
                        entities
                            .into_iter()
                            .map(|e| {
                                (
                                    e.token,
                                    CompileEntityRef {
                                        canonical: e.canonical,
                                        kind: e.kind,
                                    },
                                )
                            })
                            .collect::<BTreeMap<_, _>>()
                    })
                    .unwrap_or_default();
                let mut job = self.compile.lock().unwrap();
                if job.job_id.as_deref() == Some(job_id) {
                    job.audit = rows.iter().map(AuditRow::from).collect();
                    if let Some(trace) = job.trace.as_mut() {
                        trace.entity_map = entity_map;
                    }
                }
                Ok(())
            },
            |progress| {
                if lease.is_cancel_requested() {
                    cancel_flag.store(true, Ordering::Release);
                }
                let next_label = match progress.stage {
                    crate::compile::summary::SummaryStage::Direct => "单次直出分析".to_owned(),
                    crate::compile::summary::SummaryStage::ChunkSummary => {
                        let total = progress.chunk_total.max(1);
                        format!(
                            "分段摘要 {}/{}",
                            progress.chunk_index.saturating_add(1).min(total),
                            total
                        )
                    }
                    crate::compile::summary::SummaryStage::GapFill => {
                        let total = progress.chunk_total.max(1);
                        format!(
                            "缺口补齐 {}/{}",
                            progress.chunk_index.saturating_add(1).min(total),
                            total
                        )
                    }
                    crate::compile::summary::SummaryStage::Reduce => "归并摘要".to_owned(),
                    crate::compile::summary::SummaryStage::Synthesis => {
                        "证据回查与最终成稿".to_owned()
                    }
                    _ => String::new(),
                };
                if !next_label.is_empty() {
                    *stage_label.lock().unwrap() = next_label;
                }
                let mut job = self.compile.lock().unwrap();
                if job.job_id.as_deref() == Some(job_id) {
                    job.chunk_index = Some(progress.chunk_index);
                    job.chunk_total = Some(progress.chunk_total);
                    job.coverage_gaps = progress
                        .coverage_gaps
                        .iter()
                        .map(|g| format!("{}..{}", g.start_ms, g.end_ms))
                        .collect();
                }
            },
        );

        match result {
            Ok(layered) if !lease.is_cancel_requested() => {
                {
                    let mut job = self.compile.lock().unwrap();
                    if job.job_id.as_deref() == Some(job_id) {
                        job.chunk_index = Some(layered.chunk_count);
                        job.chunk_total = Some(layered.chunk_count);
                        job.is_complete = Some(layered.coverage.is_complete);
                        job.coverage_gaps = layered
                            .coverage
                            .coverage_gaps
                            .iter()
                            .map(|g| format!("{}..{}", g.start_ms, g.end_ms))
                            .collect();
                    }
                }
                let _ = queue_v2.complete(
                    job_id,
                    &target,
                    claimed.lease_generation,
                    crate::unix_time_ms() as i64,
                    &serde_json::to_string(&layered.compilation.id).unwrap_or_default(),
                );
                Ok(serde_json::to_value(layered.compilation)?)
            }
            Ok(_) => {
                let _ = queue_v2.mark_cancelled(job_id, Some(claimed.lease_generation));
                bail!("cancelled");
            }
            Err(err) => {
                if lease.is_cancel_requested() {
                    let _ = queue_v2.mark_cancelled(job_id, Some(claimed.lease_generation));
                } else {
                    let _ = queue_v2.mark_failed(
                        job_id,
                        &target,
                        claimed.lease_generation,
                        &format!("{err:#}"),
                    );
                }
                Err(err)
            }
        }
    }
}

type CompiledBackendParts = (
    Box<dyn InferenceBackend>,
    Option<crate::local_llm::runtime::RuntimeLease>,
    &'static str,
    String,
    String,
    Option<usize>,
);

#[allow(clippy::too_many_arguments)]
fn acquire_builtin_runtime_seam(
    paths: &LlmPaths,
    model_path: PathBuf,
    model_id: &str,
    ctx_size: u32,
    idle_minutes: Option<u32>,
    startup_timeout: Duration,
    preferred_backend: BackendKind,
    fallback_backends: &[BackendKind],
) -> Result<crate::local_llm::runtime::RuntimeLease> {
    acquire_or_start_with_fallback(
        paths,
        &FallbackLaunchRequest {
            model_path,
            model_id: model_id.to_owned(),
            ctx_size,
            idle_minutes,
            startup_timeout,
            preferred_backend,
            fallback_backends: fallback_backends.to_vec(),
        },
    )
}

fn fallback_download_required_json(err: &anyhow::Error) -> Option<Value> {
    let fb = err.downcast_ref::<FallbackDownloadRequired>()?;
    Some(json!({
        "code": "fallback_download_required",
        "failed_backend": fb.failed_backend,
        "next_backend": fb.next_backend,
        "download_bytes": fb.download_bytes,
        "reason": fb.reason,
    }))
}

fn is_unsupported_enable_thinking_error(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    let mentions_field =
        lower.contains("chat_template_kwargs") || lower.contains("enable_thinking");
    let mentions_rejection = lower.contains("unsupported")
        || lower.contains("unknown")
        || lower.contains("unrecognized")
        || lower.contains("unexpected")
        || lower.contains("not allowed")
        || lower.contains("not permitted")
        || lower.contains("extra")
        || lower.contains("invalid parameter");
    mentions_field && mentions_rejection
}

fn send_external_smoke_completion(
    agent: &ureq::Agent,
    url: &str,
    api_key: Option<&str>,
    body: &Value,
) -> Result<(u16, String)> {
    let mut req = agent.post(url).header("Content-Type", "application/json");
    if let Some(key) = api_key {
        let stripped = key.strip_prefix("Bearer ").unwrap_or(key).trim();
        if !stripped.is_empty() {
            req = req.header("Authorization", &format!("Bearer {stripped}"));
        }
    }
    let mut resp = req.send_json(body).map_err(|err| match err {
        ureq::Error::Timeout(_) => anyhow!("推理校验超时，请确认本机服务响应正常"),
        ureq::Error::Io(io_err) if io_err.kind() == io::ErrorKind::TimedOut => {
            anyhow!("推理校验超时，请确认本机服务响应正常")
        }
        other => anyhow!("推理校验请求失败：{other}"),
    })?;
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .with_config()
        .limit(64 * 1024)
        .read_to_string()
        .unwrap_or_default();
    Ok((status, text))
}

fn probe_external_chat_completion(
    base_url: &str,
    socket_addr: std::net::SocketAddr,
    model: &str,
    api_key: Option<&str>,
    allow_wake: bool,
) -> Result<u128> {
    let resolver = PinnedSocketResolver::new(vec![socket_addr])?;
    let config = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(if allow_wake { 60 } else { 15 })))
        .build();
    let agent = ureq::Agent::with_parts(
        config,
        ureq::unversioned::transport::DefaultConnector::default(),
        resolver,
    );
    let url = crate::translate::chat_completions_url(base_url);
    let mut body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 1,
        "stream": false,
        "temperature": 0.0,
        "chat_template_kwargs": {"enable_thinking": false},
    });
    let infer_started = Instant::now();
    let (mut status, mut text) = send_external_smoke_completion(&agent, &url, api_key, &body)?;
    if status == 400 && is_unsupported_enable_thinking_error(&text) {
        body.as_object_mut()
            .expect("smoke payload")
            .remove("chat_template_kwargs");
        (status, text) = send_external_smoke_completion(&agent, &url, api_key, &body)?;
    }
    match status {
        200..=299 => {
            let parsed: Value = serde_json::from_str(&text)
                .map_err(|_| anyhow!("推理接口 /v1/chat/completions 返回了无效 JSON 响应"))?;
            let obj = parsed
                .as_object()
                .ok_or_else(|| anyhow!("推理接口 /v1/chat/completions 返回了非对象 JSON 响应"))?;
            if obj.get("error").is_some_and(|v| !v.is_null()) {
                return Err(anyhow!("推理接口 /v1/chat/completions 返回了错误对象"));
            }
            let has_choices = obj
                .get("choices")
                .and_then(Value::as_array)
                .is_some_and(|arr| !arr.is_empty());
            ensure!(
                has_choices,
                "推理接口 /v1/chat/completions 响应缺少有效的 choices 数组"
            );
            Ok(infer_started.elapsed().as_millis())
        }
        404 => Err(anyhow!(
            "推理接口 /v1/chat/completions 返回 HTTP 404，请检查服务兼容性"
        )),
        401 | 403 => Err(anyhow!("推理接口鉴权失败（HTTP {status}），请检查 API Key")),
        429 | 503 => Err(anyhow!(
            "本机模型当前繁忙或尚未就绪（HTTP {status}），请稍后重试"
        )),
        _ => Err(anyhow!("推理接口 /v1/chat/completions 返回 HTTP {status}")),
    }
}

/// Builds a remote HTTPS `OpenAiCompatBackend` with DNS-pinned `PinnedSocketResolver`
/// and `ApiParamMode::RemoteStrict` (RFC-001 §2.1(4), §6).
fn build_remote_openai_backend(
    endpoint: &str,
    bound_key: Option<(&str, &str)>,
    model: &str,
    timeout: Duration,
    prompts: Option<typeriary_poc_privacy_gateway::gateway::PromptOverrides>,
) -> Result<(OpenAiCompatBackend, String)> {
    let model = model.trim();
    ensure!(!model.is_empty(), "请先配置远程 API 模型名称");
    let verified = verify_public_https_endpoint(endpoint)?;
    let origin = verified.origin.clone();
    let api_key = match bound_key {
        Some((k, bound)) if bound == origin => Some(k),
        _ => None,
    };
    let resolver = verified.resolver()?;
    let mut backend = OpenAiCompatBackend::new_with_resolver(
        &verified.base_url,
        api_key,
        model,
        timeout,
        None,
        resolver,
        None,
    )?
    .with_param_mode(ApiParamMode::RemoteStrict);
    if let Some(p) = prompts {
        backend = backend.with_prompts(p);
    }
    Ok((backend, origin))
}

/// Conservative context cap used for `external_local` / `remote_api` when no probed
/// model context length is available (RFC-001 §7.1). Avoids assuming builtin 32K.
const EXTERNAL_CONSERVATIVE_CTX_TOKENS: usize = 8_192;

/// Derives compile `TokenBudget` from probed/known effective context, or falls back to
/// a conservative 8K cap when unknown (RFC-001 §7.1).
fn resolve_compile_budget(effective_ctx: Option<usize>, thinking_enabled: bool) -> TokenBudget {
    match effective_ctx.filter(|&c| c > 0) {
        Some(ctx) => TokenBudget::for_context(ctx, thinking_enabled),
        None => TokenBudget::for_context(EXTERNAL_CONSERVATIVE_CTX_TOKENS, thinking_enabled),
    }
}

/// Invalidates unfinished `queue-v2.sqlite3` jobs older than the given revisions
/// (RFC-001 §8.4). Does not create `queue-v2.sqlite3` if it does not yet exist.
fn invalidate_queue_v2(
    data_dir: &Path,
    min_privacy_revision: Option<u64>,
    min_source_revision: Option<u64>,
    reason: &str,
) -> Result<usize> {
    let path = data_dir.join("queue-v2.sqlite3");
    if !path.exists() {
        return Ok(0);
    }
    let queue = QueueV2::open(path).context("open queue-v2.sqlite3 for invalidation")?;
    queue.invalidate_by_revision(min_privacy_revision, min_source_revision, None, reason)
}

#[derive(Clone, Debug, Default, Serialize)]
struct DailyReviewStatus {
    last_run_date: Option<String>,
    last_status: Option<String>,
    last_skip_reason: Option<String>,
    last_job_id: Option<String>,
    is_complete: Option<bool>,
    coverage_gaps: Vec<String>,
    range_start_ms: Option<i64>,
    range_end_ms: Option<i64>,
    updated_at_ms: Option<u64>,
}

impl DailyReviewStatus {
    /// Minimal non-sensitive status exposed while the desktop privacy lock is active (RFC-001 §9.3).
    fn redacted(&self, enabled: bool) -> Value {
        json!({
            "enabled": enabled,
            "has_last_run": self.last_run_date.is_some(),
            "last_status": self.last_status,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum DailyReviewTickOutcome {
    Disabled,
    NotDue,
    AlreadyHandled,
    Skipped(&'static str),
    Started { job_id: String, local_date: String },
}

#[cfg(windows)]
fn local_date_hm_and_day_start(now_ms: u64) -> (String, String, u64) {
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FileTimeToSystemTime(ft: *const FileTime, st: *mut SystemTime) -> i32;
        fn SystemTimeToFileTime(st: *const SystemTime, ft: *mut FileTime) -> i32;
        fn SystemTimeToTzSpecificLocalTime(
            tz: *const std::ffi::c_void,
            utc: *const SystemTime,
            local: *mut SystemTime,
        ) -> i32;
        fn TzSpecificLocalTimeToSystemTime(
            tz: *const std::ffi::c_void,
            local: *const SystemTime,
            utc: *mut SystemTime,
        ) -> i32;
    }
    const EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
    const DAY_MS: u64 = 86_400_000;
    let ft_ticks = now_ms
        .saturating_mul(10_000)
        .saturating_add(EPOCH_DIFF_100NS);
    let ft = FileTime {
        low: ft_ticks as u32,
        high: (ft_ticks >> 32) as u32,
    };
    let mut utc = SystemTime::default();
    let mut local = SystemTime::default();
    let mut midnight_utc = SystemTime::default();
    let mut out_ft = FileTime::default();
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc) != 0
            && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) != 0
        {
            let date = format!("{:04}-{:02}-{:02}", local.year, local.month, local.day);
            let hm = format!("{:02}:{:02}", local.hour, local.minute);
            let mut midnight_local = SystemTime {
                year: local.year,
                month: local.month,
                day: local.day,
                ..SystemTime::default()
            };
            let day_start = if TzSpecificLocalTimeToSystemTime(
                std::ptr::null(),
                &midnight_local,
                &mut midnight_utc,
            ) != 0
                && SystemTimeToFileTime(&midnight_utc, &mut out_ft) != 0
            {
                let out_ticks = (u64::from(out_ft.high) << 32) | u64::from(out_ft.low);
                out_ticks.saturating_sub(EPOCH_DIFF_100NS) / 10_000
            } else {
                now_ms - (now_ms % DAY_MS)
            };
            let _ = &mut midnight_local;
            return (date, hm, day_start);
        }
    }
    let fallback = now_ms - (now_ms % DAY_MS);
    (
        format!("epoch-{}", fallback / DAY_MS),
        "00:00".into(),
        fallback,
    )
}

#[cfg(not(windows))]
fn local_date_hm_and_day_start(now_ms: u64) -> (String, String, u64) {
    const DAY_MS: u64 = 86_400_000;
    let day = now_ms / DAY_MS;
    let rem_ms = now_ms % DAY_MS;
    let hour = rem_ms / 3_600_000;
    let minute = (rem_ms % 3_600_000) / 60_000;
    (
        format!("epoch-{day}"),
        format!("{hour:02}:{minute:02}"),
        now_ms - rem_ms,
    )
}

fn run_update_scheduler(state: Arc<AppState>) {
    if cfg!(test) || std::env::var_os("TYPERIARY_DISABLE_AUTO_UPDATE").is_some() {
        return;
    }
    let wait_or_stop = |dur: Duration| -> bool {
        let (lock, cv) = &state.scheduler_stop;
        let stop = lock.lock().unwrap();
        if *stop || state.closing.load(Ordering::Relaxed) {
            return true;
        }
        let (stop, _) = cv.wait_timeout(stop, dur).unwrap();
        *stop || state.closing.load(Ordering::Relaxed)
    };
    if wait_or_stop(UPDATE_INITIAL_DELAY) {
        return;
    }
    loop {
        let cfg = state.config().update;
        if cfg.auto_check {
            let _ = state.updater.start_check(cfg.auto_download, &cfg);
        }
        if wait_or_stop(UPDATE_POLL_INTERVAL) {
            break;
        }
    }
}

fn run_daily_review_scheduler(state: Arc<AppState>) {
    loop {
        if state.closing.load(Ordering::Relaxed) {
            break;
        }
        let now_ms = crate::unix_time_ms();
        let (local_date, local_hm, day_start_ms) = local_date_hm_and_day_start(now_ms);
        let _ = state.evaluate_daily_review_tick(&local_date, &local_hm, now_ms, day_start_ms);
        let (lock, cv) = &state.scheduler_stop;
        let stop = lock.lock().unwrap();
        if *stop || state.closing.load(Ordering::Relaxed) {
            break;
        }
        let _ = cv.wait_timeout(stop, SCHEDULER_TICK_INTERVAL);
    }
}

impl AppState {
    fn active_busy_tasks(&self) -> Vec<&'static str> {
        let mut busy = Vec::new();
        if self.compile.lock().unwrap().running {
            busy.push("隐私复盘分析");
        }
        if self.llm_setup.state().running {
            busy.push("内置模型安装");
        }
        #[cfg(windows)]
        {
            if self.rime_setup.state().running {
                busy.push("小狼毫输入法部署");
            }
            if self.voice_setup.state().running {
                busy.push("离线语音模型安装");
            }
        }
        busy
    }

    /// Evaluates one tick of the internal DailyReviewScheduler (RFC-001 §7.3).
    /// Clean seam: integrator may delegate target resolution / execution to `compile::schedule::DailyReviewScheduler`.
    ///
    /// Lock-invariance: NEVER skips or cancels due to privacy lock!
    /// Skip-without-pause: NEVER acquires `CompileCoordinator` lease when skipped!
    fn evaluate_daily_review_tick(
        self: &Arc<Self>,
        local_date: &str,
        local_hm: &str,
        now_ms: u64,
        day_start_ms: u64,
    ) -> Result<DailyReviewTickOutcome> {
        let cfg = self.config();
        if !cfg.daily_review.enabled {
            return Ok(DailyReviewTickOutcome::Disabled);
        }
        // Fire only at or after scheduled HH:MM within the same local day, never retroactively on disabled days.
        if local_hm != cfg.daily_review.local_time.trim() {
            return Ok(DailyReviewTickOutcome::NotDue);
        }
        let queue_v2 = QueueV2::open(self.data_dir.join("queue-v2.sqlite3"))
            .context("open queue-v2.sqlite3 for scheduler")?;
        if queue_v2
            .scheduled_run(DEFAULT_SCHEDULE_ID, local_date)?
            .is_some()
        {
            return Ok(DailyReviewTickOutcome::AlreadyHandled);
        }

        let record_skip = |reason: &'static str| -> Result<DailyReviewTickOutcome> {
            let inserted = queue_v2.try_register_scheduled_run(
                DEFAULT_SCHEDULE_ID,
                local_date,
                None,
                "skipped",
                Some(reason),
                Some(day_start_ms as i64),
                Some(now_ms as i64),
                now_ms as i64,
            )?;
            if !inserted {
                return Ok(DailyReviewTickOutcome::AlreadyHandled);
            }
            let mut dr = self.daily_review_status.lock().unwrap();
            dr.last_run_date = Some(local_date.to_owned());
            dr.last_status = Some("skipped".to_owned());
            dr.last_skip_reason = Some(reason.to_owned());
            dr.last_job_id = None;
            dr.is_complete = None;
            dr.coverage_gaps.clear();
            dr.range_start_ms = Some(day_start_ms as i64);
            dr.range_end_ms = Some(now_ms as i64);
            dr.updated_at_ms = Some(now_ms);
            Ok(DailyReviewTickOutcome::Skipped(reason))
        };

        // 1. Check compile coordinator busy (do NOT steal lease or pause!).
        if self.coordinator.is_translation_paused_by_compile()
            || self.compile.lock().unwrap().running
        {
            return record_skip("compile_busy");
        }

        // 2. Check records in [day_start_ms, now_ms] and existing daily compilation covering today.
        let store = MemoryStore::open(&self.data_dir)?;
        let commits = store.active_commits_in_range(Some(day_start_ms), Some(now_ms), Some(1))?;
        if commits.is_empty() {
            return record_skip("no_records");
        }
        if let Ok(existing) = store.list_compilations(Some(Perspective::Daily), 20)
            && existing.iter().any(|r| {
                r.range_start_ms.is_some_and(|s| s >= day_start_ms)
                    && r.range_end_ms.is_some_and(|e| e >= day_start_ms)
                    && r.is_complete
            })
        {
            return record_skip("already_compiled");
        }

        // 3. Resolve target strictly via compile::schedule SSOT (RFC-001 §7.3).
        // Never change main engine, translation target, auto-install, or unload Strata!
        let resolved_mode = match validate_target_policy(&cfg, cfg.daily_review.target) {
            Ok(mode) => mode,
            Err(reason) => return record_skip(reason.as_code()),
        };
        let override_mode: Option<(BackendMode, Option<BuiltinPreset>)> =
            match cfg.daily_review.target {
                DailyReviewTarget::FollowMain => Some((resolved_mode, None)),
                DailyReviewTarget::Builtin { preset } => {
                    let paths = self.llm_paths(&cfg);
                    let installed = model_manifest(preset.as_str()).is_some_and(|m| {
                        is_model_file_valid(&paths.model_path(m.local_filename), m.quantization)
                    });
                    if !installed {
                        return record_skip("target_unavailable");
                    }
                    Some((BackendMode::BuiltinLocal, Some(preset)))
                }
                DailyReviewTarget::ExternalLocal => {
                    if cfg.external_local.local_confirmed_identity.is_none() {
                        return record_skip("target_unavailable");
                    }
                    Some((BackendMode::ExternalLocal, None))
                }
                DailyReviewTarget::RemoteApi => Some((BackendMode::RemoteApi, None)),
            };

        // 4. Atomically register (schedule_id, local_date) BEFORE acquiring lease or calling backend.
        let job_id = format!(
            "sched-{local_date}-{}",
            hex::encode(&Vault::generate_key()[..4])
        );
        let inserted = queue_v2.try_register_scheduled_run(
            DEFAULT_SCHEDULE_ID,
            local_date,
            Some(&job_id),
            "running",
            None,
            Some(day_start_ms as i64),
            Some(now_ms as i64),
            now_ms as i64,
        )?;
        if !inserted {
            return Ok(DailyReviewTickOutcome::AlreadyHandled);
        }
        {
            let mut dr = self.daily_review_status.lock().unwrap();
            dr.last_run_date = Some(local_date.to_owned());
            dr.last_status = Some("running".to_owned());
            dr.last_skip_reason = None;
            dr.last_job_id = Some(job_id.clone());
            dr.range_start_ms = Some(day_start_ms as i64);
            dr.range_end_ms = Some(now_ms as i64);
            dr.updated_at_ms = Some(now_ms);
        }

        let range = CompileRange {
            since_ms: Some(day_start_ms),
            until_ms: Some(now_ms),
        };
        if let Err(err) = self.start_compile_with_source(
            Perspective::Daily,
            range,
            ExecutionSource::ScheduledDaily,
            Some(job_id.clone()),
            override_mode,
        ) {
            let reason = if err.status == 409 {
                "compile_busy".to_owned()
            } else {
                err.source.to_string()
            };
            let _ = queue_v2.update_scheduled_run_status(
                DEFAULT_SCHEDULE_ID,
                local_date,
                Some(&job_id),
                "skipped",
                Some(&reason),
            );
            let mut dr = self.daily_review_status.lock().unwrap();
            dr.last_status = Some("skipped".to_owned());
            dr.last_skip_reason = Some(reason);
            dr.updated_at_ms = Some(crate::unix_time_ms());
            return Ok(DailyReviewTickOutcome::Skipped("compile_busy"));
        }

        Ok(DailyReviewTickOutcome::Started {
            job_id,
            local_date: local_date.to_owned(),
        })
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
struct CompileJobRange {
    since_ms: Option<u64>,
    until_ms: Option<u64>,
}

impl From<CompileRange> for CompileJobRange {
    fn from(r: CompileRange) -> Self {
        Self {
            since_ms: r.since_ms,
            until_ms: r.until_ms,
        }
    }
}

#[derive(Default)]
struct CompileHistoryRing {
    order: VecDeque<String>,
    by_job: HashMap<String, CompileJob>,
}

impl CompileHistoryRing {
    fn insert(&mut self, job_id: String, job: CompileJob) {
        if let Some(pos) = self.order.iter().position(|id| id == &job_id) {
            self.order.remove(pos);
        } else if self.order.len() >= COMPILE_HISTORY_CAP
            && let Some(oldest) = self.order.pop_front()
        {
            self.by_job.remove(&oldest);
        }
        self.order.push_back(job_id.clone());
        self.by_job.insert(job_id, job);
    }

    fn get(&self, job_id: &str) -> Option<&CompileJob> {
        self.by_job.get(job_id)
    }

    fn clear(&mut self) {
        self.order.clear();
        self.by_job.clear();
    }
}

#[derive(Clone, Debug, Serialize)]
struct CompileEntityRef {
    canonical: String,
    kind: EntityKind,
}

#[derive(Clone, Debug, Serialize)]
struct CompileTraceStep {
    step_index: usize,
    stage_label: String,
    status: &'static str,
    model: String,
    system_prompt: String,
    user_payload: String,
    request_meta: String,
    thinking: String,
    raw_output: String,
    finish_reason: Option<String>,
    ttft_ms: Option<u64>,
    duration_ms: u64,
    error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct CompileAgentTrace {
    backend_kind: String,
    model_id: String,
    thinking_requested: bool,
    started_at_ms: u64,
    completed_at_ms: Option<u64>,
    steps: Vec<CompileTraceStep>,
    entity_map: BTreeMap<String, CompileEntityRef>,
}

#[derive(Clone, Serialize)]
struct CompileJob {
    job_id: Option<String>,
    execution_source: Option<ExecutionSource>,
    range: Option<CompileJobRange>,
    running: bool,
    phase: &'static str,
    cancelling: bool,
    perspective: Option<Perspective>,
    chunk_index: Option<usize>,
    chunk_total: Option<usize>,
    coverage_gaps: Vec<String>,
    is_complete: Option<bool>,
    budget_error: Option<CompileBudgetExceeded>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fallback_download_required: Option<Value>,
    error: Option<String>,
    report: Option<Value>,
    audit: Vec<AuditRow>,
    started_at_ms: Option<u64>,
    completed_at_ms: Option<u64>,
    has_trace: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trace: Option<CompileAgentTrace>,
}

impl CompileJob {
    fn without_trace(&self) -> Self {
        let mut copy = self.clone();
        copy.has_trace = copy.has_trace || copy.trace.is_some();
        copy.trace = None;
        copy
    }
}

impl Default for CompileJob {
    fn default() -> Self {
        Self {
            job_id: None,
            execution_source: None,
            range: None,
            running: false,
            phase: "idle",
            cancelling: false,
            perspective: None,
            chunk_index: None,
            chunk_total: None,
            coverage_gaps: Vec::new(),
            is_complete: None,
            budget_error: None,
            fallback_download_required: None,
            error: None,
            report: None,
            audit: Vec::new(),
            started_at_ms: None,
            completed_at_ms: None,
            has_trace: false,
            trace: None,
        }
    }
}

#[derive(Clone, Serialize)]
struct AuditRow {
    session_index: usize,
    start_byte: usize,
    end_byte: usize,
    original_span: String,
    masked_token: String,
    rule_source: RuleSource,
}

impl From<&SessionDiff> for AuditRow {
    fn from(row: &SessionDiff) -> Self {
        let hit = &row.hit;
        Self {
            session_index: row.session_index,
            start_byte: hit.start_byte,
            end_byte: hit.end_byte,
            original_span: if hit.rule_source.is_secret() {
                "[credential hidden]".into()
            } else {
                hit.original_span.clone()
            },
            masked_token: hit.masked_token.clone(),
            rule_source: hit.rule_source,
        }
    }
}

// -------------------------------------------------------------------------
// Self-contained credential redaction & verified-local /v1 translation test
// (Clean seam: integrator may optionally forward to translate::translate_text_stream)
// -------------------------------------------------------------------------

fn credential_matches(haystack: &str, needle: &str) -> Vec<usize> {
    if needle.is_empty() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    let mut offset = 0;
    while let Some(pos) = haystack[offset..].find(needle) {
        matches.push(offset + pos);
        offset += pos + needle.len();
    }
    matches
}

fn without_key_prefix<'a>(text: &'a str, key: &str) -> &'a str {
    if key.is_empty() {
        return text;
    }
    let max_prefix = text.len().min(key.len() - 1);
    for len in (1..=max_prefix).rev() {
        if text.is_char_boundary(text.len() - len) && key.starts_with(&text[text.len() - len..]) {
            return &text[..text.len() - len];
        }
    }
    text
}

#[cfg(test)]
fn run_translation_test_with_keys(
    text: &str,
    target_lang: TranslateTarget,
    think: bool,
    target: &VerifiedLocalTarget,
    keys: &[Zeroizing<String>],
    state: &AppState,
    delta: impl FnMut(&str, u128, u128) -> LocalStreamControl,
) -> Value {
    let wrapped = VerifiedTranslationTarget::Local(target.clone());
    run_translation_test_unified(text, target_lang, think, &wrapped, keys, state, delta)
}

fn run_translation_test_unified(
    text: &str,
    target_lang: TranslateTarget,
    think: bool,
    target: &VerifiedTranslationTarget,
    keys: &[Zeroizing<String>],
    state: &AppState,
    mut delta: impl FnMut(&str, u128, u128) -> LocalStreamControl,
) -> Value {
    let started = Instant::now();
    let mut ttft = None;
    let redact_val = |body: &mut Value| {
        for key in keys {
            hide_key(body, key);
        }
    };
    let result =
        translate_text_stream_for_translation_target(target, target_lang, think, text, |visible| {
            if state.closing.load(Ordering::Relaxed)
                || state.coordinator.is_translation_paused_by_compile()
            {
                return StreamControl::Cancel;
            }
            if visible.is_empty() {
                return StreamControl::Continue;
            }
            let mut preview = Value::String(visible.to_owned());
            redact_val(&mut preview);
            let preview = preview.as_str().unwrap_or_default();
            let safe_len = keys
                .iter()
                .map(|k| without_key_prefix(preview, k).len())
                .min()
                .unwrap_or(preview.len());
            if safe_len == 0 {
                return StreamControl::Continue;
            }
            let latency = started.elapsed().as_millis();
            match delta(&preview[..safe_len], *ttft.get_or_insert(latency), latency) {
                LocalStreamControl::Continue => StreamControl::Continue,
                LocalStreamControl::Cancel => StreamControl::Cancel,
            }
        });

    let (ok, translated, message) = match result {
        Ok(res) if !state.coordinator.is_translation_paused_by_compile() => {
            if ttft.is_none() {
                ttft = res.ttft_ms;
            }
            (true, res.translated, "翻译成功".to_owned())
        }
        Ok(_) => (
            false,
            String::new(),
            "复盘进行中，翻译测试已中断".to_owned(),
        ),
        Err(StreamError::Cancelled) => {
            let msg = if state.coordinator.is_translation_paused_by_compile() {
                "复盘进行中，翻译测试已中断"
            } else {
                "翻译测试已取消"
            };
            (false, String::new(), msg.to_owned())
        }
        Err(err) => (false, String::new(), err.to_string()),
    };
    let latency = started.elapsed().as_millis();
    let mut done = json!({
        "ok": ok,
        "translated": translated,
        "latency_ms": latency,
        "ttft_ms": ttft.or_else(|| ok.then_some(latency)),
        "message": message,
    });
    redact_val(&mut done);
    done
}

struct TranslationTest {
    config: GuiConfig,
    target: TranslateTarget,
    think: bool,
    text: String,
    keys: Vec<Zeroizing<String>>,
}

impl TranslationTest {
    fn read(request: &mut Request, state: &AppState) -> ApiResult<Self> {
        let raw: Value = read_json(request)?;
        let Some(obj) = raw.as_object() else {
            return Err(ApiError::bad_request(anyhow!("invalid JSON request")));
        };
        // Reject any attempt to override target/endpoint/model/key via request body (RFC-001 §9.2).
        for field in DISALLOWED_TRANSLATE_OVERRIDE_FIELDS {
            if obj.contains_key(*field) {
                return Err(ApiError::bad_request(anyhow!(
                    "translation test cannot override '{field}'"
                )));
            }
        }
        if let Some(t) = obj.get("translate").and_then(Value::as_object) {
            for field in DISALLOWED_TRANSLATE_OVERRIDE_FIELDS {
                if t.contains_key(*field) {
                    return Err(ApiError::bad_request(anyhow!(
                        "translation test cannot override 'translate.{field}'"
                    )));
                }
            }
        }
        let saved = state.config();
        let text = obj
            .get("text")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("你好，明天下午三点开会")
            .to_owned();
        let target = obj
            .get("target")
            .or_else(|| obj.get("translate").and_then(|t| t.get("target")))
            .and_then(|v| serde_json::from_value::<TranslateTarget>(v.clone()).ok())
            .unwrap_or(saved.translate.target);
        let think = obj
            .get("think")
            .or_else(|| obj.get("translate").and_then(|t| t.get("think")))
            .and_then(Value::as_bool)
            .unwrap_or(saved.translate.think);

        let mut keys = Vec::new();
        for key in [&saved.external_local.api_key, &saved.remote_api.api_key]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .chain(saved.translate.cloud.all_api_keys())
        {
            let key = key.strip_prefix("Bearer ").unwrap_or(key);
            if !key.is_empty() && !keys.iter().any(|k: &Zeroizing<String>| k.as_str() == key) {
                keys.push(Zeroizing::new(key.to_owned()));
            }
        }
        Ok(Self {
            config: saved,
            target,
            think,
            text,
            keys,
        })
    }

    fn redact(&self, body: &mut Value) {
        for key in &self.keys {
            hide_key(body, key);
        }
    }

    fn resolve_verified_local(
        &self,
        state: &AppState,
    ) -> Result<(
        VerifiedLocalTarget,
        Option<crate::local_llm::runtime::RuntimeLease>,
    )> {
        let Some(selection) = resolve_active_local_selection(&self.config)? else {
            bail!("未选择可用的本机翻译目标，请先在「模型配置」中选择内置模型或已确认的本机引擎");
        };
        match selection {
            LocalTargetSelection::Builtin { preset } => {
                let paths = state.llm_paths(&self.config);
                let manifest = model_manifest(preset.as_str())
                    .with_context(|| format!("未知内置模型预设：{}", preset.as_str()))?;
                let model_path = paths.model_path(manifest.local_filename);
                ensure!(
                    is_model_file_valid(&model_path, manifest.quantization),
                    "内置模型尚未安装，无法进行翻译测试"
                );
                let rec = state.hardware_recommendation(preset.as_str());
                let lease = acquire_builtin_runtime_seam(
                    &paths,
                    model_path,
                    preset.as_str(),
                    self.config.builtin.ctx_size,
                    self.config.builtin.idle_minutes,
                    Duration::from_secs(90),
                    rec.recommended_backend,
                    &rec.fallback_backends,
                )?;
                let target = VerifiedLocalTarget::from_builtin_lease(
                    preset,
                    &lease.base_url(),
                    lease.model_id(),
                    &lease.state.instance_id,
                    lease.api_key(),
                    lease.state.ctx_size,
                    self.config.routing_revision,
                )?;
                Ok((target, Some(lease)))
            }
            LocalTargetSelection::External {
                base_url,
                expected_identity,
                ..
            } => {
                // Defect #8 (RFC-001 §2.1(3), §4.2): FAIL CLOSED when identity was not pinned!
                let expected = expected_identity
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow!("本机服务尚未完成身份确认，拒绝发起翻译测试"))?;
                let verified_socket = verify_local_service_endpoint(&base_url)?;
                let api_key = match (
                    &self.config.external_local.api_key,
                    self.config.external_local.api_key_origin.as_deref(),
                ) {
                    (Some(k), Some(origin)) if origin == verified_socket.origin => Some(k.as_str()),
                    _ => None,
                };
                let strata = fetch_live_strata_status(&base_url, api_key, Duration::from_secs(3))
                    .ok()
                    .flatten();
                let is_known_strata = strata.as_ref().is_some_and(|s| s.is_strata);
                let log_policy = match strata.as_ref().map(|s| s.request_log_policy) {
                    Some(RequestLogPolicy::Disabled) => LogRetentionPolicy::Disabled,
                    Some(RequestLogPolicy::Enabled) => LogRetentionPolicy::Enabled,
                    _ => LogRetentionPolicy::Unknown,
                };
                let target = VerifiedLocalTarget::from_verified_external(
                    &self.config,
                    verified_socket,
                    expected,
                    is_known_strata,
                    log_policy,
                )?;
                Ok((target, None))
            }
        }
    }

    fn run(
        &self,
        state: &AppState,
        delta: impl FnMut(&str, u128, u128) -> LocalStreamControl,
    ) -> Value {
        if state.coordinator.is_translation_paused_by_compile() {
            return json!({
                "ok": false,
                "translated": "",
                "latency_ms": 0,
                "ttft_ms": null,
                "message": "复盘进行中，翻译测试已暂停",
                "compile_paused": true,
            });
        }
        if self.config.translate.is_cloud()
            && crate::translate::contains_outbound_secret(&self.text)
        {
            return json!({
                "ok": false,
                "translated": "",
                "latency_ms": 0,
                "ttft_ms": null,
                "message": crate::translate::CLOUD_SECRET_BLOCKED_MSG,
            });
        }
        let (target, lease, effective_think) = if self.config.translate.is_cloud() {
            match VerifiedCloudTranslateTarget::from_config(&self.config) {
                Ok(cloud) => (VerifiedTranslationTarget::Cloud(cloud), None, false),
                Err(error) => {
                    let mut done = json!({
                        "ok": false,
                        "translated": "",
                        "latency_ms": 0,
                        "ttft_ms": null,
                        "message": error.to_string(),
                    });
                    self.redact(&mut done);
                    return done;
                }
            }
        } else {
            match self.resolve_verified_local(state) {
                Ok((local, lease)) => (VerifiedTranslationTarget::Local(local), lease, self.think),
                Err(error) => {
                    let mut done = json!({
                        "ok": false,
                        "translated": "",
                        "latency_ms": 0,
                        "ttft_ms": null,
                        "message": error.to_string(),
                    });
                    if let Some(fb) = fallback_download_required_json(&error) {
                        done["fallback_download_required"] = fb;
                    }
                    self.redact(&mut done);
                    return done;
                }
            }
        };
        // Defect #4 (RFC-001 §2.1(5)): include builtin ephemeral lease.api_key() in redaction!
        let mut keys = self.keys.clone();
        if let Some(ref l) = lease {
            let k = l.api_key().strip_prefix("Bearer ").unwrap_or(l.api_key());
            if !k.is_empty() && !keys.iter().any(|existing| existing.as_str() == k) {
                keys.push(Zeroizing::new(k.to_owned()));
            }
        }
        if let Some(raw_k) = target.api_key() {
            let k = raw_k.strip_prefix("Bearer ").unwrap_or(raw_k);
            if !k.is_empty() && !keys.iter().any(|existing| existing.as_str() == k) {
                keys.push(Zeroizing::new(k.to_owned()));
            }
        }
        // Delegate to crate::translate::translate_text_stream_for_translation_target for length
        // rejection, optional-field 400 fallback + CapabilityCache, secret pre-flight blocking,
        // <notes>/code-fence/source-echo stripping, and validate_translation_output.
        run_translation_test_unified(
            &self.text,
            self.target,
            effective_think,
            &target,
            &keys,
            state,
            delta,
        )
    }
}

struct ChannelReader {
    rx: mpsc::Receiver<Vec<u8>>,
    pending: Cursor<Vec<u8>>,
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pending.position() == self.pending.get_ref().len() as u64 {
            let Ok(frame) = self.rx.recv() else {
                return Ok(0);
            };
            self.pending = Cursor::new(frame);
        }
        self.pending.read(buf)
    }
}

fn stream_translation_test(request: Request, state: Arc<AppState>, test: TranslationTest) {
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(32);
    let worker = thread::Builder::new().name("GUI translation stream".into()).spawn(move || {
        let send = |event: Value| {
            let mut line = event.to_string().into_bytes();
            line.push(b'\n');
            !state.closing.load(Ordering::Relaxed) && tx.send(line).is_ok()
        };
        let mut done = test.run(&state, |translated, ttft_ms, latency_ms| {
            if send(json!({"event": "delta", "translated": translated, "ttft_ms": ttft_ms, "latency_ms": latency_ms})) {
                LocalStreamControl::Continue
            } else {
                LocalStreamControl::Cancel
            }
        });
        done["event"] = json!("done");
        send(done);
    });
    if worker.is_err() {
        send_json(request, 500, json!({"error": "无法启动翻译线程"}));
        return;
    }
    let mut reader = ChannelReader {
        rx,
        pending: Cursor::default(),
    };
    let headers = vec![
        header("Content-Type", "application/x-ndjson; charset=utf-8"),
        header("Cache-Control", "no-store"),
        header("X-Content-Type-Options", "nosniff"),
    ];
    let response =
        Response::new(StatusCode(200), headers, &mut reader, None, None).with_chunked_threshold(0);
    let version = request.http_version().clone();
    if version <= (1, 0) {
        let _ = request.respond(response);
        return;
    }
    let mut writer = request.into_writer();
    if response
        .raw_print(&mut writer, version, &[], true, None)
        .is_ok()
    {
        let _ = write_chunks(&mut writer, reader);
    }
}

fn write_chunks(mut writer: impl Write, mut reader: impl Read) -> io::Result<()> {
    writer.flush()?;
    let mut buf = [0; 8192];
    loop {
        let n = reader.read(&mut buf)?;
        write!(writer, "{n:x}\r\n")?;
        writer.write_all(&buf[..n])?;
        writer.write_all(b"\r\n")?;
        writer.flush()?;
        if n == 0 {
            return Ok(());
        }
    }
}

fn is_slow_endpoint(request: &Request) -> bool {
    let target = request.url();
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    request.method() == &Method::Post
        && matches!(
            path,
            "/api/translate/test"
                | "/api/translate/test/stream"
                | "/api/test-connection"
                | "/api/llm/discover"
                | "/api/llm/unload"
        )
}

fn spawn_http_pool(
    name: &'static str,
    workers: usize,
    capacity: usize,
    state: &Arc<AppState>,
) -> (mpsc::SyncSender<Request>, Vec<JoinHandle<()>>) {
    let (tx, rx) = mpsc::sync_channel::<Request>(capacity);
    let rx = Arc::new(Mutex::new(rx));
    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let rx = Arc::clone(&rx);
        let state = Arc::clone(state);
        if let Ok(handle) = thread::Builder::new().name(name.into()).spawn(move || {
            loop {
                let req = {
                    let guard = rx.lock().unwrap();
                    guard.recv()
                };
                match req {
                    Ok(request) => handle_http_request(request, &state),
                    Err(_) => break,
                }
            }
        }) {
            handles.push(handle);
        }
    }
    (tx, handles)
}

fn handle_http_request(request: Request, state: &Arc<AppState>) {
    handle(request, state);
}

fn serve(server: Server, state: Arc<AppState>) {
    let (fast_tx, fast_workers) = spawn_http_pool(
        "GUI HTTP fast",
        FAST_POOL_WORKERS,
        MAX_FAST_REQUESTS,
        &state,
    );
    let (slow_tx, slow_workers) = spawn_http_pool(
        "GUI HTTP slow",
        SLOW_POOL_WORKERS,
        MAX_SLOW_REQUESTS,
        &state,
    );
    while !state.closing.load(Ordering::Relaxed) {
        state.persist_enter_mode();
        state.persist_think_change();
        state.persist_enabled_change();
        state.persist_pin_change();
        let request = match server.recv_timeout(Duration::from_millis(100)) {
            Ok(Some(request)) => request,
            Ok(None) => continue,
            Err(_) => break,
        };
        if !valid_host_and_origin(&request, state.port) {
            send_json(request, 403, json!({"error": "invalid host or origin"}));
            continue;
        }
        if !authenticated(&request, &state.token) {
            send_json(request, 401, json!({"error": "invalid session token"}));
            continue;
        }
        let tx = if is_slow_endpoint(&request) {
            &slow_tx
        } else {
            &fast_tx
        };
        if let Err(mpsc::TrySendError::Full(request) | mpsc::TrySendError::Disconnected(request)) =
            tx.try_send(request)
        {
            send_json(request, 503, json!({"error": "GUI server is busy"}));
        }
    }
    drop(fast_tx);
    drop(slow_tx);
    for worker in fast_workers.into_iter().chain(slow_workers) {
        let _ = worker.join();
    }
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let diff = a
        .iter()
        .zip(b.iter())
        .fold(a.len() ^ b.len(), |acc, (x, y)| acc | usize::from(x ^ y));
    std::hint::black_box(diff) == 0
}

fn valid_host_and_origin(request: &Request, port: u16) -> bool {
    let mut host_seen = false;
    let mut origin_seen = false;
    let expected_ip_host = format!("127.0.0.1:{port}");
    let expected_local_host = format!("localhost:{port}");
    let expected_ip_origin = format!("http://127.0.0.1:{port}");
    let expected_local_origin = format!("http://localhost:{port}");
    for header in request.headers() {
        if header.field.equiv("Host") {
            if host_seen {
                return false;
            }
            host_seen = true;
            let value = header.value.as_str().trim();
            if value != expected_ip_host && !value.eq_ignore_ascii_case(&expected_local_host) {
                return false;
            }
        } else if header.field.equiv("Origin") {
            if origin_seen {
                return false;
            }
            origin_seen = true;
            let value = header.value.as_str().trim();
            if value != expected_ip_origin && !value.eq_ignore_ascii_case(&expected_local_origin) {
                return false;
            }
        }
    }
    host_seen
}

fn authenticated(request: &Request, token: &str) -> bool {
    let target = request.url();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if request.method() == &Method::Get && path == "/" {
        return query_value(query, "token")
            .ok()
            .flatten()
            .is_some_and(|value| constant_time_eq(&value, token));
    }
    if request.method() == &Method::Get && path == "/favicon.ico" {
        return true;
    }
    request.headers().iter().any(|header| {
        header.field.equiv(TOKEN_HEADER) && constant_time_eq(header.value.as_str(), token)
    })
}

fn handle(mut request: Request, state: &Arc<AppState>) {
    let target = request.url().to_owned();
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    if path == "/favicon.ico" && request.method() == &Method::Get {
        let requested_theme = query_value(query, "theme").ok().flatten();
        if let Some(theme_id) = requested_theme.filter(|s| !s.is_empty()) {
            let palette = state
                .themes
                .lock()
                .unwrap()
                .resolve(&theme_id)
                .icon
                .to_icon_palette();
            let bytes = crate::app_icon::favicon_ico_bytes_for(palette);
            let response = Response::from_data(bytes)
                .with_header(header("Content-Type", "image/x-icon"))
                .with_header(header("Cache-Control", "no-store"))
                .with_header(header("X-Content-Type-Options", "nosniff"));
            let _ = request.respond(response);
            return;
        }
        let icon = crate::app_icon::favicon_ico_bytes();
        let headers = vec![
            header("Content-Type", "image/x-icon"),
            header("Cache-Control", "public, max-age=86400"),
            header("X-Content-Type-Options", "nosniff"),
        ];
        let response = Response::new(StatusCode(200), headers, icon, Some(icon.len()), None);
        let _ = request.respond(response);
        return;
    }
    if path == "/" && request.method() == &Method::Get {
        let nonce = hex::encode(&Vault::generate_key().as_ref()[..16]);
        let cfg = state.config();
        let (resolved_theme, all_themes_css) = {
            let registry = state.themes.lock().unwrap();
            (
                registry.resolve(&cfg.ui_theme).id.clone(),
                registry.render_all_themes_css(),
            )
        };
        let color_mode = match cfg.ui_color_mode {
            UiColorMode::System => "system",
            UiColorMode::Light => "light",
            UiColorMode::Dark => "dark",
        };
        let initial_tab = state.initial_tab(&cfg);
        let html = HTML
            .replace("__TYPERIARY_TOKEN__", &state.token)
            .replace("__TYPERIARY_NONCE__", &nonce)
            .replace("__TYPERIARY_UI_THEME__", &resolved_theme)
            .replace("__TYPERIARY_COLOR_MODE__", color_mode)
            .replace("__TYPERIARY_INITIAL_TAB__", initial_tab)
            .replace("/* __TYPERIARY_ALL_THEMES_CSS__ */", &all_themes_css);
        let policy = format!(
            "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'nonce-{nonce}'; img-src 'self'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'"
        );
        let response = Response::from_string(html)
            .with_header(header("Content-Type", "text/html; charset=utf-8"))
            .with_header(header("Cache-Control", "no-store"))
            .with_header(header("Referrer-Policy", "no-referrer"))
            .with_header(header("X-Content-Type-Options", "nosniff"))
            .with_header(header("Content-Security-Policy", &policy));
        let _ = request.respond(response);
        return;
    }
    let result = if path == "/api/translate/test/stream" && request.method() == &Method::Post {
        if state.coordinator.is_translation_paused_by_compile() {
            Err(ApiError::with_status(
                409,
                anyhow!("复盘进行中，实时翻译测试已暂停"),
            ))
        } else {
            match TranslationTest::read(&mut request, state) {
                Ok(test) => {
                    stream_translation_test(request, Arc::clone(state), test);
                    return;
                }
                Err(error) => Err(error),
            }
        }
    } else {
        route(&mut request, state, path, query)
    };
    let (status, mut body) = match result {
        Ok(value) => (200, value),
        Err(error) => {
            let mut body = json!({"error": format!("{:#}", error.source)});
            if error.status == 423 {
                body["locked"] = json!(true);
            }
            if let Some(Value::Object(extra)) = error.extra {
                for (k, v) in extra {
                    body[k] = v;
                }
            }
            (error.status, body)
        }
    };
    let keys = {
        let controls = state.controls.lock().unwrap();
        let mut list = Vec::new();
        for key in [
            controls.config.external_local.api_key.as_deref(),
            controls.config.remote_api.api_key.as_deref(),
        ]
        .into_iter()
        .flatten()
        .chain(controls.config.translate.cloud.all_api_keys())
        {
            list.push(Zeroizing::new(key.to_owned()));
        }
        list
    };
    for key in &keys {
        hide_key(&mut body, key.strip_prefix("Bearer ").unwrap_or(key));
    }
    send_json(request, status, body);
}

fn hide_key(value: &mut Value, key: &str) {
    match value {
        Value::String(text) => {
            let mut redacted = String::new();
            let mut last = 0;
            for i in credential_matches(text, key) {
                redacted.push_str(&text[last..i]);
                redacted.push_str("[credential hidden]");
                last = i + key.len();
            }
            if last > 0 {
                redacted.push_str(&text[last..]);
                *text = redacted;
            }
        }
        Value::Array(values) => values.iter_mut().for_each(|value| hide_key(value, key)),
        Value::Object(fields) => {
            for (field, value) in fields {
                if !matches!(
                    field.as_str(),
                    "mode" | "phase" | "perspective" | "rule_source" | "api_key_hint"
                ) {
                    hide_key(value, key);
                }
            }
        }
        _ => {}
    }
}

struct ApiError {
    status: u16,
    source: anyhow::Error,
    extra: Option<Value>,
}

impl From<anyhow::Error> for ApiError {
    fn from(source: anyhow::Error) -> Self {
        Self {
            status: 500,
            source,
            extra: None,
        }
    }
}

impl ApiError {
    fn with_status(status: u16, source: anyhow::Error) -> Self {
        Self {
            status,
            source,
            extra: None,
        }
    }

    fn with_extra(status: u16, source: anyhow::Error, extra: Value) -> Self {
        Self {
            status,
            source,
            extra: Some(extra),
        }
    }

    fn locked() -> Self {
        Self::with_status(423, anyhow!("记忆库已锁定，请先输入密码解锁"))
    }

    fn bad_request(source: anyhow::Error) -> Self {
        Self {
            status: 400,
            source,
            extra: None,
        }
    }
}

type ApiResult<T> = std::result::Result<T, ApiError>;

fn route(
    request: &mut Request,
    state: &Arc<AppState>,
    path: &str,
    query: &str,
) -> ApiResult<Value> {
    // Enforce privacy lock strictly on historical memory, review, and vault routes.
    let _access = match (request.method(), path) {
        (&Method::Get, "/api/recall" | "/api/compilations" | "/api/compile" | "/api/vault")
        | (
            &Method::Post,
            "/api/commits/delete"
            | "/api/commits/purge"
            | "/api/import-ndjson"
            | "/api/compile"
            | "/api/compile/cancel"
            | "/api/daily-review/catch-up"
            | "/api/compilations/edit"
            | "/api/vault/register"
            | "/api/vault/forget",
        ) => {
            let runtime = state.privacy_lock.read().unwrap();
            if state.is_privacy_locked(&runtime) {
                return Err(ApiError::locked());
            }
            Some(runtime)
        }
        _ => None,
    };

    match (request.method(), path) {
        (&Method::Get, "/api/privacy-lock") => {
            let runtime = state.privacy_lock.read().unwrap();
            let controls = state.controls.lock().unwrap();
            Ok(runtime.status(controls.config.privacy_lock.enabled))
        }
        (&Method::Post, "/api/privacy-lock/lock") => Ok(state.lock_privacy()),
        (
            &Method::Post,
            "/api/privacy-lock/enable" | "/api/privacy-lock/unlock" | "/api/privacy-lock/disable",
        ) => {
            #[derive(Deserialize)]
            struct PasswordRequest {
                #[serde(deserialize_with = "read_password")]
                password: Zeroizing<String>,
            }
            let PasswordRequest { password } = read_json(request)?;
            state.privacy_action(match path {
                "/api/privacy-lock/enable" => PrivacyAction::Enable(password),
                "/api/privacy-lock/unlock" => PrivacyAction::Unlock(password),
                _ => PrivacyAction::Disable(password),
            })
        }
        (&Method::Post, "/api/privacy-lock/change") => {
            #[derive(Deserialize)]
            struct ChangeRequest {
                #[serde(deserialize_with = "read_password")]
                current_password: Zeroizing<String>,
                #[serde(deserialize_with = "read_password")]
                new_password: Zeroizing<String>,
            }
            let input: ChangeRequest = read_json(request)?;
            state.privacy_action(PrivacyAction::Change {
                current: input.current_password,
                new: input.new_password,
            })
        }
        (&Method::Get, "/api/state") => Ok(state.snapshot()?),
        (&Method::Get, "/api/themes") => {
            let cfg = state.config();
            let registry = state.themes.lock().unwrap();
            Ok(json!({
                "active_theme": cfg.ui_theme,
                "color_mode": cfg.ui_color_mode,
                "themes_dir": registry.themes_dir(),
                "themes": registry.public_list(),
                "custom_css_rules": registry.custom_theme_rules(),
            }))
        }
        (&Method::Post, "/api/themes/reload") => {
            state.check_open()?;
            let registry = ThemeRegistry::load(&state.data_dir);
            let cfg = state.config();
            let visual = registry.visual_snapshot(&cfg.ui_theme, cfg.ui_color_mode);
            let payload = json!({
                "active_theme": cfg.ui_theme,
                "color_mode": cfg.ui_color_mode,
                "themes_dir": registry.themes_dir(),
                "themes": registry.public_list(),
                "custom_css_rules": registry.custom_theme_rules(),
            });
            *state.themes.lock().unwrap() = registry;
            state.controls.lock().unwrap().daemon.notify_theme_changed();
            if let Some(observer) = state.theme_observer.lock().unwrap().clone() {
                observer(visual);
            }
            Ok(payload)
        }
        #[cfg(windows)]
        (&Method::Get, "/api/voice/setup") => {
            let mut job = json!(state.voice_setup.state());
            job["voice"] = state.cached_voice_status();
            Ok(job)
        }
        #[cfg(windows)]
        (&Method::Post, "/api/voice/install") => {
            state.check_open()?;
            *state.voice_status_cache.lock().unwrap() = None;
            let unload_state = Arc::clone(state);
            let reload_state = Arc::clone(state);
            state
                .voice_setup
                .start_install(
                    state.data_dir.clone(),
                    Some(Arc::new(move || {
                        unload_state
                            .controls
                            .lock()
                            .unwrap()
                            .daemon
                            .unload_voice_engine();
                    })),
                    Some(Arc::new(move || {
                        reload_state
                            .controls
                            .lock()
                            .unwrap()
                            .daemon
                            .reload_voice_engine();
                    })),
                )
                .map_err(ApiError::bad_request)?;
            Ok(json!(state.voice_setup.state()))
        }
        #[cfg(windows)]
        (&Method::Get, "/api/rime/setup") => {
            let mut job = json!(state.rime_setup.state());
            job["rime"] = state.rime_status();
            Ok(job)
        }
        #[cfg(windows)]
        (&Method::Post, "/api/rime/signout-windows") => {
            state.check_open()?;
            if state.rime_setup.state().running {
                return Err(ApiError::bad_request(anyhow!(
                    "小狼毫配置任务正在执行，请等待完成后再注销 Windows"
                )));
            }
            crate::rime_setup::signout_windows_session().map_err(ApiError::bad_request)?;
            Ok(json!({ "ok": true }))
        }
        #[cfg(windows)]
        (
            &Method::Post,
            "/api/rime/install"
            | "/api/rime/switch-weasel"
            | "/api/rime/install-ice"
            | "/api/rime/install-grammar"
            | "/api/rime/setup-all"
            | "/api/rime/deploy"
            | "/api/rime/uninstall",
        ) => {
            fn default_true() -> bool {
                true
            }
            #[derive(Default, Deserialize)]
            struct RimeDeployRequest {
                #[serde(default)]
                extra_schemas: Vec<String>,
            }
            #[derive(Deserialize)]
            struct RimeSetupAllRequest {
                #[serde(default = "default_true")]
                include_grammar: bool,
            }
            impl Default for RimeSetupAllRequest {
                fn default() -> Self {
                    Self {
                        include_grammar: true,
                    }
                }
            }
            state.check_open()?;
            *state.rime_status_cache.lock().unwrap() = None;
            let fuzzy = state.config().rime_fuzzy;
            if path == "/api/rime/setup-all" {
                let req = read_optional_json::<RimeSetupAllRequest>(request)?;
                state
                    .rime_setup
                    .start_setup_all(req.include_grammar, fuzzy)
                    .map_err(ApiError::bad_request)?;
                return Ok(json!(state.rime_setup.state()));
            }
            let (action, schemas) = match path {
                "/api/rime/install" => (RimeSetupAction::Install, Vec::new()),
                "/api/rime/switch-weasel" => (RimeSetupAction::SwitchWeasel, Vec::new()),
                "/api/rime/install-ice" => (RimeSetupAction::InstallRimeIce, Vec::new()),
                "/api/rime/install-grammar" => (RimeSetupAction::InstallGrammar, Vec::new()),
                "/api/rime/deploy" => (
                    RimeSetupAction::Deploy,
                    read_optional_json::<RimeDeployRequest>(request)?.extra_schemas,
                ),
                _ => (RimeSetupAction::Uninstall, Vec::new()),
            };
            state
                .rime_setup
                .start(action, schemas, fuzzy)
                .map_err(ApiError::bad_request)?;
            Ok(json!(state.rime_setup.state()))
        }
        (&Method::Post, "/api/translate/resume") => {
            state.check_open()?;
            let compile_pause = state.coordinator.active_pause_reason();
            let controls = state.controls.lock().unwrap();
            if compile_pause.is_none() {
                controls.daemon.resume_translate_pause();
            }
            let mut pause_json = json!(controls.daemon.translate_pause_snapshot());
            pause_json["compile_paused"] = json!(compile_pause.is_some());
            pause_json["compile_pause_reason"] = json!(compile_pause);
            Ok(json!({ "translate_pause": pause_json }))
        }
        (&Method::Get, "/api/config") => {
            let privacy = state.privacy_lock.read().unwrap();
            Ok(json!(privacy.public_config(&state.config())))
        }
        (&Method::Post, "/api/config") => {
            let mut fields: Value = read_json(request)?;
            let Some(map) = fields.as_object_mut() else {
                return Err(ApiError::bad_request(anyhow!("invalid JSON request")));
            };
            let expected_revision = match map.remove("expected_revision") {
                None | Some(Value::Null) => None,
                Some(v) => Some(v.as_u64().ok_or_else(|| {
                    ApiError::bad_request(anyhow!(
                        "expected_revision must be a non-negative integer"
                    ))
                })?),
            };
            // Check privacy lock memory-config denylist early (also re-checked inside update_serialized!).
            {
                let privacy = state.privacy_lock.read().unwrap();
                if state.is_privacy_locked(&privacy)
                    && map.keys().any(|key| !is_locked_config_key_allowed(key))
                {
                    return Err(ApiError::locked());
                }
            }
            // Reject removed independent translate API fields & unknown modes with HTTP 400 (RFC-001 §9.2).
            reject_legacy_translate_api_fields(&fields).map_err(ApiError::bad_request)?;
            if let Some(mode) = fields.get("mode").and_then(Value::as_str)
                && !matches!(mode, "builtin_local" | "external_local" | "remote_api")
            {
                return Err(ApiError::bad_request(anyhow!(
                    "unsupported backend mode '{mode}'"
                )));
            }
            let saved = state.config();
            let previous_mode = saved.mode;
            let mut update =
                ConfigUpdate::from_json_value(fields.clone()).map_err(ApiError::bad_request)?;
            // Server-side verification, model auto-resolution, and stable exe-identity pinning
            // for `external_local` (performed outside the cross-process config mutex!).
            let target_mode = update.mode.unwrap_or(saved.mode);
            let ext_touched = fields.get("external_local").and_then(Value::as_object);
            if target_mode == BackendMode::ExternalLocal
                && (update.mode == Some(BackendMode::ExternalLocal) || ext_touched.is_some())
            {
                let ext_obj = ext_touched;
                let explicit_clear_local = ext_obj
                    .and_then(|o| o.get("clear_local_confirmed_identity"))
                    .and_then(Value::as_bool)
                    == Some(true);
                let explicit_clear_trust = ext_obj
                    .and_then(|o| o.get("clear_trusted_unknown_log_policy_identity"))
                    .and_then(Value::as_bool)
                    == Some(true);
                let ext_update = update.external_local.get_or_insert_with(Default::default);
                let base_url = ext_update
                    .base_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(saved.external_local.base_url.trim())
                    .to_owned();
                if !base_url.is_empty() {
                    if !is_owned_local_url(&base_url) {
                        return Err(ApiError::bad_request(anyhow!("拒绝连接非本机地址")));
                    }
                    if let Ok(verified) = verify_local_service_endpoint(&base_url) {
                        let effective_key = ext_update
                            .api_key
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .or_else(|| {
                                if ext_update.clear_api_key == Some(true) {
                                    return None;
                                }
                                match (
                                    saved.external_local.api_key.as_deref(),
                                    saved.external_local.api_key_origin.as_deref(),
                                ) {
                                    (Some(k), Some(o)) if o == verified.origin => Some(k),
                                    _ => None,
                                }
                            });
                        let mut resolved_model = ext_update
                            .model
                            .as_deref()
                            .map(str::trim)
                            .unwrap_or(saved.external_local.model.trim())
                            .to_owned();
                        let Some(svc) = probe_service_with_key(
                            &verified.base_url,
                            effective_key,
                            "config_save",
                            Duration::from_secs(3),
                        ) else {
                            return Err(ApiError::bad_request(anyhow!(
                                "该地址上的本机服务未提供 OpenAI 兼容 /v1 接口（HTTP 404），请检查服务端口是否正确"
                            )));
                        };
                        if svc.reachability == ServiceReachability::AuthRequired {
                            return Err(ApiError::bad_request(anyhow!(
                                "该本机服务需要有效的 API Key"
                            )));
                        }
                        if resolved_model.is_empty() {
                            if let Some(m) = svc
                                .models
                                .iter()
                                .find(|m| m.loaded == Some(true))
                                .or_else(|| svc.models.first())
                            {
                                resolved_model = m.id.clone();
                            }
                        } else if !svc.models.is_empty()
                            && !svc.models.iter().any(|m| m.id == resolved_model)
                            && svc.models.len() == 1
                        {
                            resolved_model = svc.models[0].id.clone();
                        }
                        state.external_display_cache.put(
                            &verified.origin,
                            saved.routing_revision,
                            svc,
                        );
                        if !resolved_model.is_empty() {
                            ext_update.model = Some(resolved_model.clone());
                        }
                        if !explicit_clear_local && ext_update.local_confirmed_identity.is_none() {
                            ext_update.local_confirmed_identity =
                                Some(verified.service_identity.clone());
                        }
                        if !explicit_clear_trust
                            && ext_update.trusted_unknown_log_policy_identity.is_none()
                        {
                            ext_update.trusted_unknown_log_policy_identity =
                                Some(verified.service_identity.clone());
                        }
                    }
                }
            }
            let saved =
                state.update_config_serialized(expected_revision, Some(&fields), update, true)?;
            let privacy = state.privacy_lock.read().unwrap();
            let mut body = json!(privacy.public_config(&saved));
            // RFC-001 §7.3: surface impact warning when switching mode to remote_api while
            // daily_review is enabled and follows main.
            if previous_mode != BackendMode::RemoteApi
                && saved.mode == BackendMode::RemoteApi
                && saved.daily_review.enabled
                && saved.daily_review.target == DailyReviewTarget::FollowMain
            {
                body["daily_review_impact_warning"] = json!(true);
            }
            Ok(body)
        }
        (&Method::Post, "/api/daemon") => {
            #[derive(Deserialize)]
            #[serde(rename_all = "snake_case")]
            enum Action {
                Start,
                Stop,
            }
            #[derive(Deserialize)]
            struct DaemonRequest {
                action: Action,
            }
            let input: DaemonRequest = read_json(request)?;
            let mut controls = state.controls.lock().unwrap();
            state.check_open()?;
            match input.action {
                Action::Start => controls.start_daemon(state)?,
                Action::Stop => controls.daemon.stop(),
            }
            Ok(
                json!({"daemon_running": controls.daemon.is_running(), "daemon_error": controls.daemon.last_error()}),
            )
        }
        (&Method::Post, "/api/llm/discover") => {
            state.check_open()?;
            let cfg = state.config();
            let saved_url = (!cfg.external_local.base_url.trim().is_empty())
                .then_some(cfg.external_local.base_url.as_str());
            let saved_origin = saved_url.and_then(|u| normalize_origin(u).ok());
            // NEVER holds privacy_lock or controls during network probe!
            let mut candidates = discover_candidates(saved_url, Duration::from_secs(2));
            let routing_rev = cfg.routing_revision;
            for svc in &mut candidates {
                if let Ok(origin) = normalize_origin(&svc.base_url) {
                    // If the user already saved an origin-bound key for this exact service,
                    // upgrade discovery with it so loaded models & status show immediately.
                    if svc.reachability == ServiceReachability::AuthRequired
                        && saved_origin.as_deref() == Some(origin.as_str())
                        && cfg.external_local.api_key_origin.as_deref() == Some(origin.as_str())
                        && let Some(key) = cfg.external_local.api_key.as_deref()
                        && let Some(authed) = probe_service_with_key(
                            &svc.base_url,
                            Some(key),
                            &svc.source,
                            Duration::from_secs(2),
                        )
                    {
                        *svc = authed;
                    }
                    state
                        .external_display_cache
                        .put(&origin, routing_rev, svc.clone());
                }
            }
            Ok(json!({ "candidates": candidates }))
        }
        (&Method::Post, "/api/test-connection") => {
            let body: Value = read_json(request)?;
            let target_mode = body
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("remote_api");
            let started = Instant::now();
            let saved = state.config();
            let result: Result<Value> = match target_mode {
                "remote_api" => (|| {
                    let remote_patch = body.get("remote_api").cloned().unwrap_or(json!({}));
                    let endpoint = remote_patch
                        .get("endpoint")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(saved.remote_api.endpoint.trim());
                    let model = remote_patch
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(saved.remote_api.model.trim());
                    ensure!(!endpoint.is_empty(), "请填写远程 API 地址");
                    ensure!(!model.is_empty(), "请填写远程 API 模型名称");
                    let verified = verify_public_https_endpoint(endpoint)?;
                    let bound_key = remote_patch
                        .get("api_key")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|k| (k, verified.origin.as_str()))
                        .or(saved
                            .remote_api
                            .api_key
                            .as_deref()
                            .zip(saved.remote_api.api_key_origin.as_deref()));
                    // Defect #3 (RFC-001 §2.1(4), §6): pin verified DNS IPs and enforce RemoteStrict!
                    let (backend, origin) = build_remote_openai_backend(
                        endpoint,
                        bound_key,
                        model,
                        Duration::from_secs(saved.timeout_secs.min(30)),
                        None,
                    )?;
                    backend.health_check().context("connection check failed")?;
                    Ok(json!({ "origin": origin, "model": model }))
                })(),
                "external_local" => (|| {
                    let ext_patch = body.get("external_local").cloned().unwrap_or(json!({}));
                    let base_url = ext_patch
                        .get("base_url")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(saved.external_local.base_url.trim());
                    let requested_model = ext_patch
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or(saved.external_local.model.trim());
                    ensure!(!base_url.is_empty(), "请填写本机服务地址");
                    ensure!(is_owned_local_url(base_url), "拒绝连接非本机地址");
                    let verified = verify_local_service_endpoint(base_url)?;
                    let api_key = ext_patch
                        .get("api_key")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            match (
                                saved.external_local.api_key.as_deref(),
                                saved.external_local.api_key_origin.as_deref(),
                            ) {
                                (Some(k), Some(o)) if o == verified.origin => Some(k),
                                _ => None,
                            }
                        });
                    let svc = probe_service_with_key(
                        &verified.base_url,
                        api_key,
                        "test",
                        Duration::from_secs(3),
                    )
                    .ok_or_else(|| {
                        anyhow!(
                            "该地址上的本机服务未提供 OpenAI 兼容 /v1 接口（HTTP 404），请检查服务端口是否正确"
                        )
                    })?;
                    state.external_display_cache.put(
                        &verified.origin,
                        saved.routing_revision,
                        svc.clone(),
                    );
                    if svc.reachability == ServiceReachability::AuthRequired {
                        let msg = if api_key.is_none() {
                            "该本机服务需要 API Key，请填写后重试"
                        } else {
                            "API Key 校验失败（401），请检查密钥是否正确"
                        };
                        return Ok(json!({
                            "__auth_failed": true,
                            "message": msg,
                            "models": svc.models,
                            "is_strata": svc.is_strata,
                            "log_policy": svc.request_log_policy,
                            "auth_required": true,
                        }));
                    }
                    let mut resolved_model = requested_model.to_owned();
                    if resolved_model.is_empty() {
                        if let Some(m) = svc
                            .models
                            .iter()
                            .find(|m| m.loaded == Some(true))
                            .or_else(|| svc.models.first())
                        {
                            resolved_model = m.id.clone();
                        }
                    } else if !svc.models.is_empty()
                        && !svc.models.iter().any(|m| m.id == resolved_model)
                    {
                        let names = svc
                            .models
                            .iter()
                            .map(|m| m.id.as_str())
                            .collect::<Vec<_>>()
                            .join("、");
                        return Ok(json!({
                            "__model_mismatch": true,
                            "message": format!("未找到模型「{resolved_model}」，可选模型：{names}"),
                            "models": svc.models,
                            "is_strata": svc.is_strata,
                            "log_policy": svc.request_log_policy,
                            "auth_required": false,
                        }));
                    }
                    let allow_wake =
                        ext_patch.get("allow_wake").and_then(Value::as_bool) == Some(true);
                    let model_unloaded = svc.reachability == ServiceReachability::LoadOnDemand
                        || svc
                            .models
                            .iter()
                            .find(|m| m.id == resolved_model)
                            .is_some_and(|m| m.loaded == Some(false));
                    if model_unloaded && !allow_wake {
                        return Ok(json!({
                            "__requires_wake_confirm": true,
                            "requires_wake_confirm": true,
                            "message": format!(
                                "模型「{resolved_model}」当前未加载进显存，继续校验将触发模型加载。"
                            ),
                            "resolved_model": resolved_model,
                            "models": svc.models,
                            "is_strata": svc.is_strata,
                            "log_policy": svc.request_log_policy,
                            "auth_required": false,
                        }));
                    }
                    let inference_ms = probe_external_chat_completion(
                        &verified.base_url,
                        verified.socket_addr,
                        &resolved_model,
                        api_key,
                        allow_wake,
                    )?;
                    Ok(json!({
                        "origin": verified.origin,
                        "service_identity": verified.service_identity,
                        "is_strata": svc.is_strata,
                        "log_policy": svc.request_log_policy,
                        "model": resolved_model,
                        "resolved_model": resolved_model,
                        "models": svc.models,
                        "inference_ms": inference_ms,
                        "auth_required": false,
                    }))
                })(),
                other => return Err(ApiError::bad_request(anyhow!("unsupported mode '{other}'"))),
            };
            match result {
                Ok(meta)
                    if meta.get("__auth_failed").and_then(Value::as_bool) == Some(true)
                        || meta.get("__model_mismatch").and_then(Value::as_bool) == Some(true)
                        || meta.get("__requires_wake_confirm").and_then(Value::as_bool)
                            == Some(true) =>
                {
                    let msg = meta
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("连接失败")
                        .to_owned();
                    Ok(json!({
                        "ok": false,
                        "latency_ms": started.elapsed().as_millis(),
                        "message": msg,
                        "meta": meta,
                    }))
                }
                Ok(meta) => Ok(json!({
                    "ok": true,
                    "latency_ms": started.elapsed().as_millis(),
                    "message": "连接成功",
                    "meta": meta,
                })),
                Err(error) => Ok(json!({
                    "ok": false,
                    "latency_ms": started.elapsed().as_millis(),
                    "message": format!("{error:#}"),
                })),
            }
        }
        (&Method::Post, "/api/translate/test") => {
            if state.coordinator.is_translation_paused_by_compile() {
                return Err(ApiError::with_status(
                    409,
                    anyhow!("复盘进行中，实时翻译测试已暂停"),
                ));
            }
            Ok(TranslationTest::read(request, state)?
                .run(state, |_, _, _| LocalStreamControl::Continue))
        }
        (&Method::Get, "/api/llm/setup") => {
            let task_id = query_value(query, "task_id")?;
            Ok(json!(state.llm_setup.state_for_task(task_id.as_deref())))
        }
        (&Method::Post, "/api/llm/setup") => {
            #[derive(Deserialize)]
            struct SetupRequest {
                action: String,
                task_id: Option<String>,
                preset: Option<String>,
                #[serde(default, deserialize_with = "deserialize_optional_backend_kind")]
                backend: Option<BackendKind>,
                llm_root: Option<String>,
                mirror_url: Option<String>,
            }
            state.check_open()?;
            let input: SetupRequest = read_json(request)?;
            match input.action.as_str() {
                "cancel" => {
                    if input.backend.is_some() {
                        return Err(ApiError::bad_request(anyhow!(
                            "backend is only valid with action 'install'"
                        )));
                    }
                    Ok(json!(
                        state
                            .llm_setup
                            .cancel_by_task_id(input.task_id.as_deref())?
                    ))
                }
                "install" => {
                    let cfg = state.config();
                    let initial_routing_rev = cfg.routing_revision;
                    let initial_mode = cfg.mode;
                    let preset_id = input
                        .preset
                        .unwrap_or_else(|| cfg.builtin.preset.as_str().to_owned());
                    let preset = BuiltinPreset::from_legacy_tag(&preset_id).ok_or_else(|| {
                        ApiError::bad_request(anyhow!("未知模型预设：{preset_id}"))
                    })?;
                    let rec = state.hardware_recommendation(preset.as_str());
                    let backend: BackendKind = input.backend.unwrap_or(rec.recommended_backend);
                    let task_id = input
                        .task_id
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| {
                            format!("install-{}", hex::encode(&Vault::generate_key()[..6]))
                        });
                    let (cancel, reserved) = match state.llm_setup.reserve_task(
                        task_id.clone(),
                        "install",
                        Some(preset.as_str().to_owned()),
                        Some(backend.as_str().to_owned()),
                    ) {
                        Ok(pair) => pair,
                        Err((200, existing, _)) => return Ok(json!(existing)),
                        Err((status, existing, msg)) => {
                            return Err(ApiError::with_extra(
                                status,
                                anyhow!(msg),
                                json!({"setup_job": existing}),
                            ));
                        }
                    };
                    let paths = LlmPaths::new(
                        &state.data_dir,
                        input
                            .llm_root
                            .as_deref()
                            .or(cfg.builtin.llm_root.as_deref())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(Path::new),
                    );
                    let opts = InstallOptions {
                        mirror_url: input.mirror_url,
                        runtime_override: None,
                        model_override: None,
                        cancel: cancel.clone(),
                    };
                    let bg_state = Arc::clone(state);
                    let bg_task_id = task_id.clone();
                    let bg_llm_root = input.llm_root.clone();
                    let _ = thread::Builder::new()
                        .name("LLM install worker".into())
                        .spawn(move || {
                            let progress_state = Arc::clone(&bg_state);
                            let progress_id = bg_task_id.clone();
                            let on_progress = move |p: InstallProgress| {
                                progress_state.llm_setup.update_progress(&progress_id, p);
                            };
                            let res = (|| -> Result<()> {
                                install_runtime(&paths, backend, &opts, &on_progress)?;
                                cancel.ensure_not_cancelled()?;
                                install_preset_model(&paths, preset.as_str(), &opts, &on_progress)?;
                                Ok(())
                            })();
                            match res {
                                Ok(()) => {
                                    // RFC-001 §3.1 & §8.5: re-check target revision before auto-enabling.
                                    let cur_cfg = bg_state.config();
                                    let target_changed = cur_cfg.routing_revision != initial_routing_rev
                                        || cur_cfg.mode != initial_mode;
                                    if target_changed {
                                        bg_state.llm_setup.finish_task(&bg_task_id, |job| {
                                            job.phase = "ready";
                                            job.stage = Some("ready".into());
                                            job.auto_enabled = false;
                                            job.kept_without_enabling = true;
                                            job.message = Some("安装完成并已校验；您已切换目标，保留已安装文件未自动覆盖".into());
                                        });
                                    } else {
                                        let update = ConfigUpdate {
                                            mode: Some(BackendMode::BuiltinLocal),
                                            builtin: Some(crate::config::BuiltinLlmUpdate {
                                                preset: Some(preset),
                                                llm_root: bg_llm_root,
                                                ..Default::default()
                                            }),
                                            last_local_target: Some(LastLocalTarget::Builtin { preset }),
                                            ..Default::default()
                                        };
                                        match bg_state.update_config_serialized(
                                            Some(cur_cfg.config_revision),
                                            None,
                                            update,
                                            false,
                                        ) {
                                            Ok(_) => {
                                                bg_state.llm_setup.finish_task(&bg_task_id, |job| {
                                                    job.phase = "ready";
                                                    job.stage = Some("ready".into());
                                                    job.auto_enabled = true;
                                                    job.message = Some("模型与运行时已就绪并启用".into());
                                                });
                                            }
                                            Err(err) => {
                                                bg_state.llm_setup.finish_task(&bg_task_id, |job| {
                                                    job.phase = "ready";
                                                    job.stage = Some("ready".into());
                                                    job.auto_enabled = false;
                                                    job.kept_without_enabling = true;
                                                    job.message = Some(format!(
                                                        "文件已校验保留，但未自动启用：{}",
                                                        err.source
                                                    ));
                                                });
                                            }
                                        }
                                    }
                                }
                                Err(err) if cancel.is_cancelled() => {
                                    bg_state.llm_setup.finish_task(&bg_task_id, |job| {
                                        job.phase = "cancelled";
                                        job.stage = Some("cancelled".into());
                                        job.message = Some("安装已取消".into());
                                        job.error = Some(err.to_string());
                                    });
                                }
                                Err(err) => {
                                    bg_state.llm_setup.finish_task(&bg_task_id, |job| {
                                        job.phase = "error";
                                        job.stage = Some("error".into());
                                        job.error = Some(crate::download::format_error_chain(&err));
                                    });
                                }
                            }
                        });
                    Ok(json!(reserved))
                }
                other => Err(ApiError::bad_request(anyhow!(
                    "unsupported setup action '{other}' (expected install | cancel)"
                ))),
            }
        }
        (&Method::Post, "/api/llm/unload") => {
            #[derive(Default, Deserialize)]
            struct UnloadRequest {
                target: Option<String>,
                model_id: Option<String>,
                authorize_once: Option<bool>,
            }
            state.check_open()?;
            let input: UnloadRequest = read_optional_json_any(request)?;
            let cfg = state.config();
            let target = input.target.as_deref().unwrap_or(match cfg.mode {
                BackendMode::ExternalLocal => "external_local",
                _ => "builtin",
            });
            match target {
                "builtin" => {
                    let paths = state.llm_paths(&cfg);
                    let stopped = stop_verified_managed_instance(&paths).map_err(ApiError::from)?;
                    crate::translate::clear_cached_builtin_lease();
                    state.external_display_cache.invalidate_all();
                    Ok(json!({ "ok": true, "target": "builtin", "stopped": stopped }))
                }
                "external_local" => {
                    // RFC-001 §4.2: ALWAYS check live status; NEVER use the 20s display cache!
                    let base_url = cfg.external_local.base_url.trim();
                    if base_url.is_empty() {
                        return Err(ApiError::bad_request(anyhow!("未配置本机引擎地址")));
                    }
                    let model_id = input
                        .model_id
                        .unwrap_or_else(|| cfg.external_local.model.clone());
                    let expected_identity = cfg
                        .external_local
                        .strata_unload_authorized_identity
                        .clone()
                        .or_else(|| cfg.external_local.local_confirmed_identity.clone());
                    // Defect #8 (RFC-001 §4.2): fail closed if service identity is not pinned.
                    if expected_identity
                        .as_deref()
                        .is_none_or(|s| s.trim().is_empty())
                    {
                        return Ok(json!({
                            "ok": false,
                            "target": "external_local",
                            "outcome": UnloadOutcome::AbortedIdentityMismatch,
                        }));
                    }
                    let user_authorized = cfg
                        .external_local
                        .strata_unload_authorized_identity
                        .is_some()
                        || input.authorize_once == Some(true);
                    let origin = normalize_origin(base_url).ok();
                    let api_key = match (
                        &cfg.external_local.api_key,
                        cfg.external_local.api_key_origin.as_deref(),
                        origin.as_deref(),
                    ) {
                        (Some(k), Some(bound), Some(cur)) if bound == cur => Some(k.clone()),
                        _ => None,
                    };
                    let outcome = unload_strata_model(&StrataUnloadRequest {
                        base_url: base_url.to_owned(),
                        model_id,
                        api_key,
                        expected_identity,
                        user_authorized,
                        timeout: Duration::from_secs(10),
                    });
                    state.external_display_cache.invalidate_all();
                    let ok = outcome == UnloadOutcome::Unloaded;
                    Ok(json!({
                        "ok": ok,
                        "target": "external_local",
                        "outcome": outcome,
                    }))
                }
                other => Err(ApiError::bad_request(anyhow!(
                    "unsupported unload target '{other}'"
                ))),
            }
        }
        (&Method::Post, "/api/llm/remove") => {
            #[derive(Deserialize)]
            struct RemoveRequest {
                filename: String,
            }
            state.check_open()?;
            let input: RemoveRequest = read_json(request)?;
            let cfg = state.config();
            let paths = state.llm_paths(&cfg);
            let active_filename = read_runtime_state(&paths).ok().flatten().and_then(|s| {
                Path::new(&s.model_path)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            });
            remove_model(&paths, &input.filename, active_filename.as_deref())
                .map_err(ApiError::bad_request)?;
            crate::translate::clear_cached_builtin_lease();
            Ok(json!({ "ok": true, "removed": input.filename }))
        }
        (&Method::Get, "/api/compile") => {
            if let Some(raw_report_id) = query_value(query, "report_id")? {
                let report_id: i64 = raw_report_id
                    .parse()
                    .map_err(|_| ApiError::bad_request(anyhow!("invalid report_id")))?;
                let found = state
                    .find_compile_job_by_report_id(report_id)
                    .ok_or_else(|| {
                        ApiError::with_status(404, anyhow!("该报告的推理轨迹不在当前运行内存中"))
                    })?;
                Ok(json!(found))
            } else if let Some(job_id) = query_value(query, "job_id")? {
                let found = state
                    .find_compile_job_by_id(&job_id)
                    .ok_or_else(|| ApiError::with_status(404, anyhow!("compile job not found")))?;
                Ok(json!(found))
            } else {
                Ok(json!(&*state.compile.lock().unwrap()))
            }
        }
        (&Method::Post, "/api/compile") => {
            let raw: Value = read_json(request)?;
            if let Some(obj) = raw.as_object()
                && obj.contains_key("execution_source")
            {
                return Err(ApiError::bad_request(anyhow!(
                    "execution_source is fixed by the server and cannot be supplied by clients"
                )));
            }
            #[derive(Deserialize)]
            struct CompileRequest {
                #[serde(default)]
                perspective: Perspective,
                range: Option<CompileWindow>,
                since_ms: Option<u64>,
                until_ms: Option<u64>,
            }
            let input: CompileRequest = serde_json::from_value(raw)
                .map_err(|_| ApiError::bad_request(anyhow!("invalid JSON request")))?;
            let window = input.range.unwrap_or(match input.perspective {
                Perspective::Daily => CompileWindow::Today,
                Perspective::Weekly => CompileWindow::Last7Days,
                Perspective::Handoff => CompileWindow::All,
            });
            let range = CompileRange::resolve(window, input.since_ms, input.until_ms)
                .map_err(ApiError::bad_request)?;
            let job = state.start_compile(input.perspective, range)?;
            Ok(json!(job))
        }
        (&Method::Post, "/api/compile/cancel") => {
            #[derive(Deserialize)]
            struct CancelRequest {
                job_id: String,
            }
            let input: CancelRequest = read_json(request)?;
            let job = state.cancel_compile(&input.job_id)?;
            Ok(json!(job))
        }
        (&Method::Post, "/api/daily-review/catch-up") => {
            let raw: Value = read_optional_json_any(request)?;
            if let Some(obj) = raw.as_object()
                && obj.contains_key("execution_source")
            {
                return Err(ApiError::bad_request(anyhow!(
                    "execution_source is fixed by the server and cannot be supplied by clients"
                )));
            }
            // RFC-001 §7.3: manual catch-up runs with ManualGui source (423-gated while locked).
            let range = CompileRange::resolve(CompileWindow::Today, None, None)
                .map_err(ApiError::bad_request)?;
            let job = state.start_compile(Perspective::Daily, range)?;
            Ok(json!(job))
        }
        (&Method::Get, "/api/doctor") => Ok(json!(crate::doctor::run_doctor(&state.data_dir))),
        (&Method::Get, "/api/update") => {
            let cfg = state.config().update;
            Ok(json!(state.updater.status_snapshot(&cfg)))
        }
        (&Method::Post, "/api/update/check") => {
            state.check_open()?;
            #[derive(Default, Deserialize)]
            struct CheckReq {
                auto_download: Option<bool>,
            }
            let input: CheckReq = read_optional_json(request)?;
            let cfg = state.config().update;
            let auto_dl = input.auto_download.unwrap_or(cfg.auto_download);
            Ok(json!(state.updater.start_check(auto_dl, &cfg)))
        }
        (&Method::Post, "/api/update/download") => {
            state.check_open()?;
            let cfg = state.config().update;
            let status = state
                .updater
                .start_download(&cfg)
                .map_err(ApiError::bad_request)?;
            Ok(json!(status))
        }
        (&Method::Post, "/api/update/cancel") => {
            state.check_open()?;
            let cfg = state.config().update;
            Ok(json!(state.updater.cancel_download(&cfg)))
        }
        (&Method::Post, "/api/update/install") => {
            state.check_open()?;
            #[derive(Default, Deserialize)]
            struct InstallReq {
                #[serde(default)]
                force: bool,
            }
            let input: InstallReq = read_optional_json(request)?;
            let busy = state.active_busy_tasks();
            if !busy.is_empty() && !input.force {
                return Err(ApiError::with_extra(
                    409,
                    anyhow!("有后台任务正在进行，请等待完成或确认强制重启更新"),
                    json!({ "busy_tasks": busy }),
                ));
            }
            let version = state.updater.prepare_and_spawn_installer()?;
            let exit_cb = state.exit_app.lock().unwrap().clone();
            if let Some(cb) = exit_cb {
                let _ = thread::Builder::new()
                    .name("AppUpdateExit".into())
                    .spawn(move || {
                        thread::sleep(Duration::from_millis(250));
                        cb();
                    });
            }
            let cfg = state.config().update;
            Ok(json!({
                "installing": true,
                "version": version,
                "status": state.updater.status_snapshot(&cfg),
            }))
        }
        (&Method::Post, "/api/update/open-release") => {
            state.check_open()?;
            let url = state.updater.open_release_page()?;
            Ok(json!({ "url": url }))
        }
        (&Method::Get, "/api/vault") => Ok(json!(state.vault()?.list_entities()?)),
        (&Method::Post, "/api/vault/register") => {
            #[derive(Deserialize)]
            struct Register {
                kind: EntityKind,
                canonical: String,
                #[serde(default)]
                aliases: Vec<String>,
            }
            let input: Register = read_json(request)?;
            let mut vault = state.vault()?;
            let aliases: Vec<_> = input.aliases.iter().map(String::as_str).collect();
            let token = vault
                .register(input.kind, &input.canonical, &aliases)
                .map_err(ApiError::bad_request)?;
            // Defect #5 (RFC-001 §8.4): invalidate queued/retrying/in-flight jobs older than privacy_revision.
            if let Ok(privacy_rev) = vault.privacy_revision() {
                let _ = invalidate_queue_v2(
                    &state.data_dir,
                    Some(privacy_rev),
                    None,
                    "vault entity registered",
                );
            }
            Ok(json!({"token": token, "entities": vault.list_entities()?}))
        }
        (&Method::Post, "/api/vault/forget") => {
            #[derive(Deserialize)]
            struct Forget {
                selector: String,
            }
            let input: Forget = read_json(request)?;
            let mut vault = state.vault()?;
            let removed = vault.forget(&input.selector)?;
            if removed {
                state.clear_in_memory_compile_traces();
                if let Ok(privacy_rev) = vault.privacy_revision() {
                    let _ = invalidate_queue_v2(
                        &state.data_dir,
                        Some(privacy_rev),
                        None,
                        "vault entity forgotten",
                    );
                }
            }
            Ok(json!({"removed": removed, "entities": vault.list_entities()?}))
        }
        (&Method::Post, "/api/commits/delete") => {
            #[derive(Deserialize)]
            struct Delete {
                id: i64,
            }
            let input: Delete = read_json(request)?;
            let mut store = MemoryStore::open(&state.data_dir)?;
            let deleted = input.id > 0 && store.delete_commit(input.id)?;
            if deleted {
                state.clear_in_memory_compile_traces();
                if let Ok(revs) = store.revisions() {
                    let _ = invalidate_queue_v2(
                        &state.data_dir,
                        None,
                        Some(revs.source_revision),
                        "memory deleted",
                    );
                }
            }
            Ok(json!({"deleted": deleted}))
        }
        (&Method::Post, "/api/commits/purge") => {
            #[derive(Deserialize)]
            struct Purge {
                older_than_days: u64,
            }
            let input: Purge = read_json(request)?;
            if !(1..=3650).contains(&input.older_than_days) {
                return Err(ApiError::bad_request(anyhow!(
                    "older_than_days must be between 1 and 3650"
                )));
            }
            let mut store = MemoryStore::open(&state.data_dir)?;
            let deleted = store.purge_older_than_days(input.older_than_days)?;
            if deleted > 0 {
                state.clear_in_memory_compile_traces();
                if let Ok(revs) = store.revisions() {
                    let _ = invalidate_queue_v2(
                        &state.data_dir,
                        None,
                        Some(revs.source_revision),
                        "memories purged",
                    );
                }
            }
            Ok(json!({"deleted": deleted}))
        }
        (&Method::Get, "/api/compilations") => {
            let perspective = query_value(query, "perspective")?
                .map(|p| p.parse())
                .transpose()
                .map_err(ApiError::bad_request)?;
            Ok(json!(
                MemoryStore::open(&state.data_dir)?
                    .list_compilations(perspective, query_limit(query)?)?
            ))
        }
        (&Method::Post, "/api/compilations/edit") => {
            #[derive(Deserialize)]
            struct EditCompilationRequest {
                id: i64,
                edited_markdown: Option<String>,
            }
            state.check_open()?;
            let input: EditCompilationRequest = read_json_with_limit(request, 512 * 1024)?;
            if input.id <= 0 {
                return Err(ApiError::bad_request(anyhow!(
                    "id must be a positive integer"
                )));
            }
            let updated = MemoryStore::open(&state.data_dir)?
                .update_compilation_edited_markdown(input.id, input.edited_markdown.as_deref())?
                .ok_or_else(|| ApiError::with_status(404, anyhow!("compilation not found")))?;
            {
                let mut job = state.compile.lock().unwrap();
                if let Some(report) = job.report.as_mut()
                    && report.get("id").and_then(Value::as_i64) == Some(updated.id)
                {
                    report["edited_markdown"] = json!(updated.edited_markdown);
                }
            }
            Ok(json!(updated))
        }
        (&Method::Get, "/api/recall") => {
            let term = query_value(query, "q")?.unwrap_or_default();
            let peer = query_value(query, "peer")?.filter(|value| !value.trim().is_empty());
            let app = query_value(query, "app")?.filter(|value| !value.trim().is_empty());
            let limit = query_limit(query)?;
            let paginated = query_value(query, "paginated")?
                .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
            if paginated {
                let offset = query_offset(query)?;
                let (items, total) = state.with_read_store(|store| {
                    if term.trim().is_empty() && peer.is_none() && app.is_none() {
                        store.active_commits_page(limit, offset)
                    } else {
                        store.recall_page(&term, peer.as_deref(), app.as_deref(), limit, offset)
                    }
                })?;
                Ok(json!({
                    "items": items,
                    "total": total,
                    "offset": offset,
                    "limit": limit,
                }))
            } else {
                let commits = state.with_read_store(|store| {
                    if term.trim().is_empty() && peer.is_none() && app.is_none() {
                        let mut commits = store.active_commits(Some(limit))?;
                        commits.reverse();
                        Ok(commits)
                    } else {
                        store.recall(&term, peer.as_deref(), app.as_deref(), limit)
                    }
                })?;
                Ok(json!(commits))
            }
        }
        (&Method::Post, "/api/import-ndjson") => {
            #[derive(Deserialize)]
            struct ImportRequest {
                path: PathBuf,
            }
            let input: ImportRequest = read_json(request)?;
            state.check_open()?;
            let mut store = MemoryStore::open(&state.data_dir)?;
            Ok(json!(
                store
                    .import_ndjson(&input.path)
                    .map_err(ApiError::bad_request)?
            ))
        }
        _ => Err(ApiError {
            status: 404,
            source: anyhow!("route not found"),
            extra: None,
        }),
    }
}

fn read_password<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Zeroizing<String>, D::Error> {
    String::deserialize(input).map(Zeroizing::new)
}

fn deserialize_optional_backend_kind<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<Option<BackendKind>, D::Error> {
    let raw = Option::<String>::deserialize(input)?;
    match raw.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(value) => value
            .parse::<BackendKind>()
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

fn read_json<T: DeserializeOwned>(request: &mut Request) -> ApiResult<T> {
    read_json_with_limit(request, 64 * 1024)
}

fn read_json_with_limit<T: DeserializeOwned>(request: &mut Request, max_body: u64) -> ApiResult<T> {
    let mut bytes = Zeroizing::new(Vec::new());
    request
        .as_reader()
        .take(max_body + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ApiError::bad_request(anyhow!("could not read request body")))?;
    if bytes.len() as u64 > max_body {
        return Err(ApiError {
            status: 413,
            source: anyhow!("request exceeds {} KiB", max_body / 1024),
            extra: None,
        });
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::bad_request(anyhow!("invalid JSON request")))
}

fn read_optional_json_any<T: DeserializeOwned + Default>(request: &mut Request) -> ApiResult<T> {
    const MAX_BODY: u64 = 64 * 1024;
    let mut bytes = Zeroizing::new(Vec::new());
    request
        .as_reader()
        .take(MAX_BODY + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ApiError::bad_request(anyhow!("could not read request body")))?;
    if bytes.len() as u64 > MAX_BODY {
        return Err(ApiError {
            status: 413,
            source: anyhow!("request exceeds 64 KiB"),
            extra: None,
        });
    }
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::bad_request(anyhow!("invalid JSON request")))
}

#[cfg(windows)]
fn read_optional_json<T: DeserializeOwned + Default>(request: &mut Request) -> ApiResult<T> {
    read_optional_json_any(request)
}

fn query_offset(query: &str) -> ApiResult<usize> {
    query_value(query, "offset")?
        .map_or(Ok(0), |value| value.parse::<usize>())
        .map_err(|_| ApiError::bad_request(anyhow!("offset must be a non-negative integer")))
}

fn query_limit(query: &str) -> ApiResult<usize> {
    query_value(query, "limit")?
        .map_or(Ok(20), |value| value.parse::<usize>())
        .ok()
        .filter(|&limit| limit > 0)
        .ok_or_else(|| ApiError::bad_request(anyhow!("limit must be a positive integer")))
}

fn query_value(query: &str, name: &str) -> ApiResult<Option<String>> {
    query
        .split('&')
        .map(|pair| pair.split_once('=').unwrap_or((pair, "")))
        .find_map(|(key, value)| (key == name).then_some(value))
        .map(|raw| {
            decode_query_value(raw)
                .ok_or_else(|| ApiError::bad_request(anyhow!("invalid encoding for {name}")))
        })
        .transpose()
}

fn decode_query_value(raw: &str) -> Option<String> {
    let mut input = raw.as_bytes().iter().copied();
    let mut decoded = Vec::with_capacity(raw.len());
    while let Some(byte) = input.next() {
        decoded.push(match byte {
            b'+' => b' ',
            b'%' => hex::decode([input.next()?, input.next()?]).ok()?[0],
            byte => byte,
        });
    }
    String::from_utf8(decoded).ok()
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name, value).expect("valid HTTP response header")
}

fn send_json(request: Request, status: u16, body: Value) {
    let response = Response::from_string(body.to_string())
        .with_status_code(StatusCode(status))
        .with_header(header("Content-Type", "application/json; charset=utf-8"))
        .with_header(header("Cache-Control", "no-store"))
        .with_header(header("X-Content-Type-Options", "nosniff"));
    let _ = request.respond(response);
}

#[cfg(test)]
#[path = "gui_server_tests.rs"]
mod tests;
