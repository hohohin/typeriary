use std::{
    io::{self, Cursor, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};
use typeriary_poc_privacy_gateway::{
    compiler::{Perspective, SessionDiff},
    gateway::default_prompt_instructions,
    queue::Queue,
    scrubber::RuleSource,
    vault::{EntityKind, Vault},
};
use zeroize::Zeroizing;

#[cfg(windows)]
use crate::{
    rime_setup::{RimeInstallManager, RimeSetupAction},
    voice_asr::{VoiceSetupManager, detect_voice_status},
};
use crate::{
    compile::{CompileRange, CompileSettings, CompileWindow, compile_memories_in_range},
    config::{
        BackendMode, ConfigUpdate, GuiConfig, PrivacyLockConfig, PublicConfig, TranslateUpdate,
        WindowBounds, load_or_create_vault_key,
    },
    daemon::{DaemonController, DaemonOptions},
    ollama::{SetupManager, detect_ollama_status},
    store::{MemoryStore, StoredCompilation},
    theme::{ThemeRegistry, ThemeVisualSnapshot, UiColorMode},
    translate::{
        StreamControl, credential_matches, local_translation_model, translate_text_stream,
        warmup_translation_model, without_key_prefix,
    },
};

const TOKEN_HEADER: &str = "X-Typeriary-Token";
const PRIVACY_LOCK_STATE_FILE: &str = "privacy-lock-state.json";
const HTML: &str = include_str!("gui.html");
const OLLAMA_STATUS_CACHE_TTL: Duration = Duration::from_secs(20);
const RIME_STATUS_CACHE_TTL: Duration = Duration::from_secs(10);
const VOICE_STATUS_CACHE_TTL: Duration = Duration::from_secs(10);
const FAST_POOL_WORKERS: usize = 8;
const SLOW_POOL_WORKERS: usize = 4;
const MAX_SLOW_REQUESTS: usize = 8;
const MAX_FAST_REQUESTS: usize = 32;
const LOCKED_CONFIG_ALLOWLIST: &[&str] = &[
    "ui_theme",
    "ui_color_mode",
    "window_bounds",
    "onboarding_dismissed",
];

pub type ThemeObserver = Arc<dyn Fn(ThemeVisualSnapshot) + Send + Sync>;
pub type OpenConsoleCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrayMenuState {
    pub privacy_lock_enabled: bool,
    pub privacy_locked: bool,
    pub translate_enabled: bool,
    pub translate_paused: bool,
}

pub struct GuiServer {
    base_url: String,
    state: Arc<AppState>,
    listener: Option<JoinHandle<()>>,
}

impl GuiServer {
    pub fn start(data_dir: &Path, start_daemon: bool) -> Result<Self> {
        let data_dir = std::path::absolute(data_dir)?;
        let config = GuiConfig::load(&data_dir)?;
        MemoryStore::open(&data_dir)?;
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
            ollama_cache: Mutex::new(None),
            ollama_fetch_lock: Mutex::new(()),
            #[cfg(windows)]
            rime_status_cache: Mutex::new(None),
            #[cfg(windows)]
            voice_status_cache: Mutex::new(None),
            enter_mode_change: Mutex::new(None),
            think_change: Mutex::new(None),
            enabled_change: Mutex::new(None),
            pin_change: Mutex::new(None),
            setup: SetupManager::default(),
            #[cfg(windows)]
            rime_setup: RimeInstallManager::default(),
            #[cfg(windows)]
            voice_setup: VoiceSetupManager::default(),
            compile: Mutex::new(CompileJob::default()),
        });
        if start_daemon {
            state.controls.lock().unwrap().start_daemon(&state)?;
        }
        let worker_state = Arc::clone(&state);
        let listener = thread::Builder::new()
            .name("GUI HTTP listener".into())
            .spawn(move || serve(server, worker_state))?;
        Ok(Self {
            base_url,
            state,
            listener: Some(listener),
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

    pub fn window_bounds(&self) -> Option<WindowBounds> {
        self.state.controls.lock().unwrap().config.window_bounds
    }

    pub fn save_window_bounds(&self, bounds: WindowBounds) {
        let mut controls = self.state.controls.lock().unwrap();
        if controls.config.window_bounds == Some(bounds) {
            return;
        }
        let _ = self.state.update_config(
            &mut controls,
            ConfigUpdate {
                window_bounds: Some(bounds),
                ..Default::default()
            },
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
        let runtime = self.state.privacy_lock.read().unwrap();
        let mut controls = self.state.controls.lock().unwrap();
        let privacy_locked = controls.config.privacy_lock.enabled && !runtime.unlocked;
        let translate_enabled = controls.daemon.lock_translate_config().translate.enabled;
        let pause = controls.daemon.translate_pause_snapshot();
        if translate_enabled && !pause.session_paused && pause.muted_dialog_count == 0 {
            #[cfg(windows)]
            controls
                .daemon
                .translate_pause
                .lock()
                .unwrap()
                .pause_session();
        } else if translate_enabled {
            controls.daemon.resume_translate_pause();
        } else if !privacy_locked {
            let _ = self.state.update_config(
                &mut controls,
                ConfigUpdate {
                    translate: Some(TranslateUpdate {
                        enabled: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
        }
    }
}

impl Drop for GuiServer {
    fn drop(&mut self) {
        self.state.closing.store(true, Ordering::Relaxed);
        self.state.setup.shutdown();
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

struct CachedOllamaStatus {
    base_url: String,
    fetched_at: Instant,
    value: Value,
}

struct AppState {
    data_dir: PathBuf,
    port: u16,
    token: String,
    closing: AtomicBool,
    controls: Mutex<Controls>,
    // Acquire privacy_lock before controls whenever both are needed.
    privacy_lock: RwLock<PrivacyLockRuntime>,
    read_store: Mutex<Option<MemoryStore>>,
    themes: Mutex<ThemeRegistry>,
    theme_observer: Mutex<Option<ThemeObserver>>,
    open_console: Mutex<Option<OpenConsoleCallback>>,
    ollama_cache: Mutex<Option<CachedOllamaStatus>>,
    ollama_fetch_lock: Mutex<()>,
    #[cfg(windows)]
    rime_status_cache: Mutex<Option<(Instant, Value)>>,
    #[cfg(windows)]
    voice_status_cache: Mutex<Option<(Instant, Value)>>,
    enter_mode_change: Mutex<Option<crate::config::TranslateEnterMode>>,
    think_change: Mutex<Option<bool>>,
    enabled_change: Mutex<Option<bool>>,
    pin_change: Mutex<Option<Option<(i32, i32)>>>,
    setup: SetupManager,
    #[cfg(windows)]
    rime_setup: RimeInstallManager,
    #[cfg(windows)]
    voice_setup: VoiceSetupManager,
    compile: Mutex<CompileJob>,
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
        let translate_paused = pause.session_paused || pause.muted_dialog_count > 0;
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
            let mut config = controls.config.clone();
            let mut runtime_cfg = controls.daemon.lock_translate_config();
            config.translate.enter_mode = runtime_cfg.translate.enter_mode;
            config.translate.think = runtime_cfg.translate.think;
            config.translate.enabled = runtime_cfg.translate.enabled;
            config.translate.pinned_position = runtime_cfg.translate.pinned_position;
            config.privacy_lock = lock;
            config.save(&self.data_dir)?;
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
        let mut controls = self.controls.lock().unwrap();
        if controls.config.translate.enter_mode == mode
            || controls.daemon.translate_enter_mode() != mode
        {
            return;
        }
        let mut config = controls.config.clone();
        config.translate.enter_mode = mode;
        if config.save(&self.data_dir).is_ok() {
            controls.config = config;
        } else {
            let mut runtime = controls.daemon.lock_translate_config();
            if runtime.translate.enter_mode == mode {
                runtime.translate.enter_mode = controls.config.translate.enter_mode;
            }
            eprintln!("Could not save the translation Enter mode");
        }
    }

    fn persist_think_change(&self) {
        let Some(enabled) = self.think_change.lock().unwrap().take() else {
            return;
        };
        let mut controls = self.controls.lock().unwrap();
        let mut runtime = controls.daemon.lock_translate_config();
        if controls.config.translate.think == enabled || runtime.translate.think != enabled {
            return;
        }
        let mut config = controls.config.clone();
        config.translate.think = enabled;
        if config.save(&self.data_dir).is_err() {
            runtime.translate.think = controls.config.translate.think;
            eprintln!("Could not save the translation thinking mode");
            return;
        }
        drop(runtime);
        controls.config = config;
    }

    fn persist_enabled_change(&self) {
        let Some(enabled) = self.enabled_change.lock().unwrap().take() else {
            return;
        };
        let mut controls = self.controls.lock().unwrap();
        let mut runtime = controls.daemon.lock_translate_config();
        if runtime.translate.enabled != enabled || controls.config.translate.enabled == enabled {
            return;
        }
        let mut config = controls.config.clone();
        config.translate.enabled = enabled;
        if config.save(&self.data_dir).is_err() {
            runtime.translate.enabled = controls.config.translate.enabled;
            eprintln!("Could not save the live translation setting");
            return;
        }
        drop(runtime);
        controls.config = config;
    }

    fn persist_pin_change(&self) {
        let Some(position) = self.pin_change.lock().unwrap().take() else {
            return;
        };
        let mut controls = self.controls.lock().unwrap();
        if controls.config.translate.pinned_position == position
            || controls.daemon.translate_pinned_position() != position
        {
            return;
        }
        let mut config = controls.config.clone();
        config.translate.pinned_position = position;
        if config.save(&self.data_dir).is_ok() {
            controls.config = config;
        } else {
            let mut runtime = controls.daemon.lock_translate_config();
            if runtime.translate.pinned_position == position {
                runtime.translate.pinned_position = controls.config.translate.pinned_position;
            }
            eprintln!("Could not save the translation bar position");
        }
    }

    fn update_config(
        self: &Arc<Self>,
        controls: &mut Controls,
        update: ConfigUpdate,
    ) -> Result<()> {
        self.check_open()?;
        let mut current = controls.config.clone();
        // Serialize the read/merge/save with HUD clicks and drag releases.
        let mut runtime = controls.daemon.lock_translate_config();
        current.translate.enter_mode = runtime.translate.enter_mode;
        current.translate.think = runtime.translate.think;
        current.translate.enabled = runtime.translate.enabled;
        current.translate.pinned_position = runtime.translate.pinned_position;
        let resume = update
            .translate
            .as_ref()
            .is_some_and(|t| t.enabled == Some(true));
        let config = current.updated(update)?;
        let restart = controls.daemon.is_running()
            && (config.disable_wechat != current.disable_wechat
                || config.blocked_processes != current.blocked_processes
                || config.adapters_path != current.adapters_path
                || config.recall_hud_enabled != current.recall_hud_enabled
                || config.recall_hud_hotkey != current.recall_hud_hotkey
                || config
                    .retention_days
                    .is_some_and(|days| current.retention_days.is_none_or(|old| days < old)));
        config.save(&self.data_dir)?;
        #[cfg(all(windows, not(test)))]
        if config.autostart != current.autostart
            && let Err(error) = crate::gui_window::sync_autostart(config.autostart)
        {
            current
                .save(&self.data_dir)
                .context("restore configuration after autostart failed")?;
            return Err(error);
        }
        let theme_changed =
            config.ui_theme != current.ui_theme || config.ui_color_mode != current.ui_color_mode;
        let visual = theme_changed.then(|| {
            self.themes
                .lock()
                .unwrap()
                .visual_snapshot(&config.ui_theme, config.ui_color_mode)
        });
        *runtime = config.clone();
        if resume {
            controls.daemon.resume_translate_pause();
        }
        drop(runtime);
        if config.voice_input != current.voice_input {
            controls.daemon.sync_voice_config();
        }
        if theme_changed {
            controls.daemon.notify_theme_changed();
            if let Some(visual) = visual
                && let Some(observer) = self.theme_observer.lock().unwrap().clone()
            {
                observer(visual);
            }
        }
        if config.translate.enabled
            && local_translation_model(&config).is_some()
            && (!current.translate.enabled
                || local_translation_model(&config) != local_translation_model(&current))
        {
            let warmup_config = config.clone();
            let _ = thread::Builder::new()
                .name("Translation warmup".into())
                .spawn(move || warmup_translation_model(&warmup_config));
        }
        let ollama_url_changed = config.ollama_base_url != current.ollama_base_url;
        if restart {
            controls.daemon.stop();
        }
        controls.config = config;
        if ollama_url_changed {
            *self.ollama_cache.lock().unwrap() = None;
        }
        if restart {
            controls.start_daemon(self)?;
        }
        Ok(())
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
            // Keep HTTP tests independent of local Rime installations and registry paths.
            let telemetry = telemetry.snapshot();
            crate::rime_setup::RimeStatus {
                weasel_installed: false,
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

    fn cached_ollama_status(&self, base_url: &str) -> Value {
        {
            let cache = self.ollama_cache.lock().unwrap();
            if let Some(entry) = cache.as_ref()
                && entry.base_url == base_url
                && entry.fetched_at.elapsed() < OLLAMA_STATUS_CACHE_TTL
            {
                return entry.value.clone();
            }
        }
        // Singleflight guard prevents concurrent cache misses from stampeding Ollama/TCP connect.
        let _inflight = self.ollama_fetch_lock.lock().unwrap();
        {
            let cache = self.ollama_cache.lock().unwrap();
            if let Some(entry) = cache.as_ref()
                && entry.base_url == base_url
                && entry.fetched_at.elapsed() < OLLAMA_STATUS_CACHE_TTL
            {
                return entry.value.clone();
            }
        }
        let value = json!(detect_ollama_status(base_url));
        *self.ollama_cache.lock().unwrap() = Some(CachedOllamaStatus {
            base_url: base_url.to_owned(),
            fetched_at: Instant::now(),
            value: value.clone(),
        });
        value
    }

    fn initial_tab(&self, cfg: &GuiConfig) -> &'static str {
        if cfg.privacy_lock.enabled || cfg.onboarding_dismissed {
            return "memory";
        }
        if cfg.mode == BackendMode::CustomApi
            && !cfg.api_endpoint.trim().is_empty()
            && !cfg.api_model.trim().is_empty()
        {
            return "memory";
        }
        if self
            .with_read_store(|store| store.active_commits(Some(1)))
            .is_ok_and(|commits| !commits.is_empty())
        {
            return "memory";
        }
        let cached_ready = self
            .ollama_cache
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|entry| {
                entry.base_url == cfg.ollama_base_url
                    && entry.value["running"] == true
                    && entry.value["installed_models"]
                        .as_array()
                        .is_some_and(|models| {
                            models.iter().any(|model| {
                                model.as_str().is_some_and(|name| {
                                    name == cfg.local_model
                                        || (!cfg.local_model.contains(':')
                                            && name == format!("{}:latest", cfg.local_model))
                                })
                            })
                        })
            });
        if cached_ready { "memory" } else { "model" }
    }

    fn snapshot(&self) -> Result<Value> {
        let (ollama_url, daemon_running, daemon_error, daemon_pause) = {
            let controls = self.controls.lock().unwrap();
            (
                controls.config.ollama_base_url.clone(),
                controls.daemon.is_running(),
                controls.daemon.last_error(),
                controls.daemon.translate_pause_snapshot(),
            )
        };
        let ollama = self.cached_ollama_status(&ollama_url);
        let privacy = self.privacy_lock.read().unwrap();
        let config = self.config();
        let (stats, latest, job) = if config.privacy_lock.enabled && !privacy.unlocked {
            let running = self.compile.lock().unwrap().running;
            let summary = CompileJob {
                running,
                phase: if running { "running" } else { "idle" },
                ..Default::default()
            };
            (Value::Null, Value::Null, json!(summary))
        } else {
            let (stats, latest) = self.with_read_store(|store| {
                Ok((store.stats()?, store.latest_compilation(None)?))
            })?;
            (
                json!(stats),
                json!(latest),
                json!(&*self.compile.lock().unwrap()),
            )
        };
        let state = json!({
            "data_dir": self.data_dir,
            "daemon_running": daemon_running,
            "daemon_error": daemon_error,
            "translate_pause": daemon_pause,
            "config": privacy.public_config(&config),
            "privacy_lock": privacy.status(config.privacy_lock.enabled),
            "default_prompts": {
                "daily": default_prompt_instructions(Perspective::Daily),
                "weekly": default_prompt_instructions(Perspective::Weekly),
                "handoff": default_prompt_instructions(Perspective::Handoff),
            },
            "stats": stats,
            "ollama": ollama,
            "setup_job": self.setup.state(),
            "compile_job": job,
            "latest_compilation": latest,
        });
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

    fn start_compile(
        self: &Arc<Self>,
        perspective: Perspective,
        range: CompileRange,
    ) -> Result<()> {
        self.check_open()?;
        let config = self.config();
        let mut job = self.compile.lock().unwrap();
        ensure!(!job.running, "analysis is already running");
        *job = CompileJob {
            running: true,
            phase: "running",
            perspective: Some(perspective),
            ..Default::default()
        };
        let state = Arc::clone(self);
        if let Err(error) = thread::Builder::new()
            .name("GUI memory analysis".into())
            .spawn(move || {
                let result = state.compile(perspective, range, &config);
                let mut job = state.compile.lock().unwrap();
                job.running = false;
                match result {
                    Ok(report) => {
                        job.phase = "ready";
                        job.report = Some(report);
                    }
                    Err(error) => {
                        job.phase = "error";
                        job.error = Some(format!("{error:#}"));
                    }
                }
            })
        {
            job.running = false;
            job.phase = "error";
            job.error = Some(error.to_string());
            return Err(error).context("start memory analysis worker");
        }
        Ok(())
    }

    fn vault(&self) -> Result<Vault> {
        let key = load_or_create_vault_key(&self.data_dir)?;
        Vault::open(self.data_dir.join("vault.sqlite3"), &key).context("open local vault")
    }

    fn compile(
        &self,
        perspective: Perspective,
        range: CompileRange,
        config: &GuiConfig,
    ) -> Result<StoredCompilation> {
        let backend = config.analysis_backend()?;
        let store = MemoryStore::open(&self.data_dir)?;
        let mut vault = self.vault()?;
        let mut queue =
            Queue::open(self.data_dir.join("queue.sqlite3")).context("open compilation queue")?;
        let custom_prompt = config.prompts.for_perspective(perspective);
        let lease_ms = Some(
            config
                .timeout_secs
                .saturating_add(60)
                .saturating_mul(1000) as i64,
        );
        compile_memories_in_range(
            &store,
            &mut vault,
            &mut queue,
            backend.as_ref(),
            CompileSettings {
                perspective,
                range,
                register_peers: config.register_peers,
                custom_prompt,
                lease_ms,
            },
            |rows| {
                self.compile.lock().unwrap().audit = rows.iter().map(AuditRow::from).collect();
                Ok(())
            },
        )
    }
}

#[derive(Serialize)]
struct CompileJob {
    running: bool,
    phase: &'static str,
    perspective: Option<Perspective>,
    error: Option<String>,
    report: Option<StoredCompilation>,
    audit: Vec<AuditRow>,
}

impl Default for CompileJob {
    fn default() -> Self {
        Self {
            running: false,
            phase: "idle",
            perspective: None,
            error: None,
            report: None,
            audit: Vec::new(),
        }
    }
}

#[derive(Serialize)]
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

fn is_slow_endpoint(request: &Request) -> bool {
    let target = request.url();
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    request.method() == &Method::Post
        && matches!(
            path,
            "/api/translate/test" | "/api/translate/test/stream" | "/api/test-connection"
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
    let (fast_tx, fast_workers) =
        spawn_http_pool("GUI HTTP fast", FAST_POOL_WORKERS, MAX_FAST_REQUESTS, &state);
    let (slow_tx, slow_workers) =
        spawn_http_pool("GUI HTTP slow", SLOW_POOL_WORKERS, MAX_SLOW_REQUESTS, &state);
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
        let locked = {
            let runtime = state.privacy_lock.read().unwrap();
            state.is_privacy_locked(&runtime)
        };
        if locked {
            Err(ApiError::locked())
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
            (error.status, body)
        }
    };
    let keys = {
        let controls = state.controls.lock().unwrap();
        [
            controls.config.api_key.clone().map(Zeroizing::new),
            controls
                .config
                .translate
                .api_key
                .clone()
                .map(Zeroizing::new),
        ]
    };
    for key in keys.iter().flatten() {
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
}

impl From<anyhow::Error> for ApiError {
    fn from(source: anyhow::Error) -> Self {
        Self {
            status: 500,
            source,
        }
    }
}

impl ApiError {
    fn with_status(status: u16, source: anyhow::Error) -> Self {
        Self { status, source }
    }

    fn locked() -> Self {
        Self::with_status(423, anyhow!("记忆库已锁定，请先输入密码解锁"))
    }

    fn bad_request(source: anyhow::Error) -> Self {
        Self {
            status: 400,
            source,
        }
    }
}

type ApiResult<T> = std::result::Result<T, ApiError>;

struct TranslationTest {
    config: GuiConfig,
    text: String,
    keys: Vec<Zeroizing<String>>,
}

impl TranslationTest {
    fn read(request: &mut Request, state: &AppState) -> ApiResult<Self> {
        #[derive(Deserialize)]
        struct TranslateTest {
            text: Option<String>,
            translate: Option<crate::config::TranslateUpdate>,
        }
        let input: TranslateTest = read_json(request)?;
        let saved = state.config();
        let config = saved
            .updated(ConfigUpdate {
                translate: input.translate,
                ..Default::default()
            })
            .map_err(ApiError::bad_request)?;
        let text = input
            .text
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "你好，明天下午三点开会".into());
        let mut keys = Vec::new();
        for key in [
            &saved.api_key,
            &saved.translate.api_key,
            &config.api_key,
            &config.translate.api_key,
        ]
        .into_iter()
        .flatten()
        {
            let key = key.strip_prefix("Bearer ").unwrap_or(key);
            if !key.is_empty() && !keys.iter().any(|k: &Zeroizing<String>| k.as_str() == key) {
                keys.push(Zeroizing::new(key.to_owned()));
            }
        }
        Ok(Self { config, text, keys })
    }

    fn redact(&self, body: &mut Value) {
        for key in &self.keys {
            hide_key(body, key);
        }
    }

    fn run(
        &self,
        state: &AppState,
        mut delta: impl FnMut(&str, u128, u128) -> StreamControl,
    ) -> Value {
        let started = Instant::now();
        let mut ttft = None;
        let result = translate_text_stream(&self.config, &self.text, |partial| {
            if state.closing.load(Ordering::Relaxed) {
                return StreamControl::Cancel;
            }
            let mut preview = Value::String(partial.to_owned());
            self.redact(&mut preview);
            let preview = preview.as_str().unwrap();
            // Protect saved credentials too when the test uses an unsaved override.
            let safe_len = self
                .keys
                .iter()
                .map(|k| without_key_prefix(preview, k).len())
                .min()
                .unwrap_or(preview.len());
            if safe_len == 0 {
                return StreamControl::Continue;
            }
            let latency = started.elapsed().as_millis();
            delta(&preview[..safe_len], *ttft.get_or_insert(latency), latency)
        });
        let (ok, translated, message) = match result {
            Ok(res) => (true, res.translated, "翻译成功".to_owned()),
            Err(error) => (false, String::new(), error.to_string()),
        };
        let latency = started.elapsed().as_millis();
        let mut done = json!({
            "ok": ok, "translated": translated, "latency_ms": latency,
            "ttft_ms": ttft.or_else(|| ok.then_some(latency)), "message": message
        });
        self.redact(&mut done);
        done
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
                StreamControl::Continue
            } else {
                StreamControl::Cancel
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
    // tiny_http's chunked body encoder buffers 8 KiB. Let it write the headers,
    // then flush each chunk ourselves so even a one-character delta reaches fetch.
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

fn route(
    request: &mut Request,
    state: &Arc<AppState>,
    path: &str,
    query: &str,
) -> ApiResult<Value> {
    // Keep authorization and the protected operation on the same side of a tray lock,
    // except for slow network tests where holding a lock across HTTP I/O would freeze tray lock.
    let _access = match (request.method(), path) {
        (&Method::Post, "/api/test-connection" | "/api/translate/test") => {
            let runtime = state.privacy_lock.read().unwrap();
            if state.is_privacy_locked(&runtime) {
                return Err(ApiError::locked());
            }
            None
        }
        (&Method::Get, "/api/recall" | "/api/compilations" | "/api/compile" | "/api/vault")
        | (
            &Method::Post,
            "/api/commits/delete"
            | "/api/commits/purge"
            | "/api/import-ndjson"
            | "/api/compile"
            | "/api/compilations/edit"
            | "/api/vault/register"
            | "/api/vault/forget"
            | "/api/daemon"
            | "/api/translate/resume"
            | "/api/ollama/setup"
            | "/api/voice/install",
        ) => {
            let runtime = state.privacy_lock.read().unwrap();
            if state.is_privacy_locked(&runtime) {
                return Err(ApiError::locked());
            }
            Some(runtime)
        }
        (&Method::Post, p) if p.starts_with("/api/rime/") => {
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
        (
            &Method::Post,
            "/api/rime/install"
            | "/api/rime/install-ice"
            | "/api/rime/install-grammar"
            | "/api/rime/deploy"
            | "/api/rime/uninstall",
        ) => {
            #[derive(Default, Deserialize)]
            struct RimeDeployRequest {
                #[serde(default)]
                extra_schemas: Vec<String>,
            }
            state.check_open()?;
            *state.rime_status_cache.lock().unwrap() = None;
            let (action, schemas) = match path {
                "/api/rime/install" => (RimeSetupAction::Install, Vec::new()),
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
                .start(action, schemas, state.config().rime_fuzzy)
                .map_err(ApiError::bad_request)?;
            Ok(json!(state.rime_setup.state()))
        }
        (&Method::Post, "/api/translate/resume") => {
            state.check_open()?;
            let controls = state.controls.lock().unwrap();
            controls.daemon.resume_translate_pause();
            Ok(json!({ "translate_pause": controls.daemon.translate_pause_snapshot() }))
        }
        (&Method::Get, "/api/config") => {
            let privacy = state.privacy_lock.read().unwrap();
            Ok(json!(privacy.public_config(&state.config())))
        }
        (&Method::Post, "/api/config") => {
            let fields: Value = read_json(request)?;
            let privacy = state.privacy_lock.read().unwrap();
            if state.is_privacy_locked(&privacy) {
                let Some(map) = fields.as_object() else {
                    return Err(ApiError::bad_request(anyhow!("invalid JSON request")));
                };
                if map
                    .keys()
                    .any(|key| !LOCKED_CONFIG_ALLOWLIST.contains(&key.as_str()))
                {
                    return Err(ApiError::locked());
                }
            }
            let update = serde_json::from_value(fields)
                .map_err(|_| ApiError::bad_request(anyhow!("invalid JSON request")))?;
            let mut controls = state.controls.lock().unwrap();
            state
                .update_config(&mut controls, update)
                .map_err(ApiError::bad_request)?;
            Ok(json!(privacy.public_config(&controls.config)))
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
        (&Method::Post, "/api/test-connection") => {
            let mut update: ConfigUpdate = read_json(request)?;
            update.mode.get_or_insert(BackendMode::CustomApi);
            let started = Instant::now();
            let result = state
                .config()
                .updated(update)
                .and_then(|config| config.analysis_backend())
                .and_then(|backend| backend.health_check().context("connection check failed"));
            let message = result
                .as_ref()
                .map_or_else(|error| format!("{error:#}"), |()| "连接成功".into());
            Ok(
                json!({"ok": result.is_ok(), "latency_ms": started.elapsed().as_millis(), "message": message}),
            )
        }
        (&Method::Post, "/api/translate/test") => Ok(
            TranslationTest::read(request, state)?.run(state, |_, _, _| StreamControl::Continue)
        ),
        (&Method::Get, "/api/ollama/setup") => Ok(json!(state.setup.state())),
        (&Method::Post, "/api/ollama/setup") => {
            #[derive(Deserialize)]
            struct SetupRequest {
                model: Option<String>,
                base_url: Option<String>,
            }
            let input: SetupRequest = read_json(request)?;
            let config = state.config();
            let model = input.model.unwrap_or(config.local_model).trim().to_owned();
            let base_url = input.base_url.unwrap_or(config.ollama_base_url);
            let callback_state = Arc::clone(state);
            let (saved_model, saved_url) = (model.clone(), base_url.clone());
            state
                .setup
                .start_one_click_setup(model, base_url, move || {
                    let privacy = callback_state.privacy_lock.read().unwrap();
                    if callback_state.is_privacy_locked(&privacy) {
                        anyhow::bail!("记忆库已锁定，已取消自动写入模型配置");
                    }
                    let mut controls = callback_state.controls.lock().unwrap();
                    let result = callback_state.update_config(
                        &mut controls,
                        ConfigUpdate {
                            mode: Some(BackendMode::LocalOllama),
                            local_model: Some(saved_model),
                            ollama_base_url: Some(saved_url),
                            ..Default::default()
                        },
                    );
                    *callback_state.ollama_cache.lock().unwrap() = None;
                    result
                })
                .map_err(ApiError::bad_request)?;
            Ok(json!(state.setup.state()))
        }
        (&Method::Get, "/api/compile") => Ok(json!(&*state.compile.lock().unwrap())),
        (&Method::Get, "/api/doctor") => Ok(json!(crate::doctor::run_doctor(&state.data_dir))),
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
            Ok(json!({"token": token, "entities": vault.list_entities()?}))
        }
        (&Method::Post, "/api/vault/forget") => {
            #[derive(Deserialize)]
            struct Forget {
                selector: String,
            }
            let input: Forget = read_json(request)?;
            let mut vault = state.vault()?;
            Ok(
                json!({"removed": vault.forget(&input.selector)?, "entities": vault.list_entities()?}),
            )
        }
        (&Method::Post, "/api/commits/delete") => {
            #[derive(Deserialize)]
            struct Delete {
                id: i64,
            }
            let input: Delete = read_json(request)?;
            let deleted =
                input.id > 0 && MemoryStore::open(&state.data_dir)?.delete_commit(input.id)?;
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
            let deleted =
                MemoryStore::open(&state.data_dir)?.purge_older_than_days(input.older_than_days)?;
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
                    && report.id == updated.id
                {
                    report.edited_markdown = updated.edited_markdown.clone();
                }
            }
            Ok(json!(updated))
        }
        (&Method::Post, "/api/compile") => {
            #[derive(Deserialize)]
            struct CompileRequest {
                #[serde(default)]
                perspective: Perspective,
                range: Option<CompileWindow>,
                since_ms: Option<u64>,
                until_ms: Option<u64>,
            }
            let input: CompileRequest = read_json(request)?;
            let window = input.range.unwrap_or(match input.perspective {
                Perspective::Daily => CompileWindow::Today,
                Perspective::Weekly => CompileWindow::Last7Days,
                Perspective::Handoff => CompileWindow::All,
            });
            let range = CompileRange::resolve(window, input.since_ms, input.until_ms)
                .map_err(ApiError::bad_request)?;
            state
                .start_compile(input.perspective, range)
                .map_err(ApiError::bad_request)?;
            Ok(json!(&*state.compile.lock().unwrap()))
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
        }),
    }
}

fn read_password<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Zeroizing<String>, D::Error> {
    String::deserialize(input).map(Zeroizing::new)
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
        });
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::bad_request(anyhow!("invalid JSON request")))
}

#[cfg(windows)]
fn read_optional_json<T: DeserializeOwned + Default>(request: &mut Request) -> ApiResult<T> {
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
        });
    }
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::bad_request(anyhow!("invalid JSON request")))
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
