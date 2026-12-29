#[cfg(windows)]
use std::sync::Weak;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
};

use anyhow::Result;

use crate::config::{GuiConfig, TranslateEnterMode};
use crate::inference::coordination::CompileCoordinator;
#[cfg(windows)]
use crate::{
    rime_context::ContextReranker,
    rime_pipe::RimeTelemetry,
    theme::ThemeRegistry,
    translate_hud::{TranslateCoordinator, TranslatePauseState},
};
#[cfg(windows)]
use typeriary_poc_hud_win::win_hud::HudWakeHandle;

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct TranslatePauseSnapshot {
    pub session_paused: bool,
    pub muted_dialog_count: usize,
    pub compile_paused: bool,
}

pub type PinChangeCallback = Arc<dyn Fn(Option<(i32, i32)>) + Send + Sync>;

#[derive(Default)]
pub struct DaemonOptions {
    pub ndjson_log: Option<PathBuf>,
    pub disable_wechat: bool,
    pub blocked_processes: Vec<String>,
    pub adapters_path: Option<PathBuf>,
    pub recall_hud_enabled: bool,
    pub recall_hud_hotkey: String,
    pub retention_days: Option<u32>,
    pub on_pin_change: Option<PinChangeCallback>,
    pub on_enter_mode_change: Option<Arc<dyn Fn(TranslateEnterMode) + Send + Sync>>,
    pub on_think_change: Option<Arc<dyn Fn(bool) + Send + Sync>>,
    pub on_enabled_change: Option<Arc<dyn Fn(bool) + Send + Sync>>,
    pub on_open_console: Option<Arc<dyn Fn() + Send + Sync>>,
}

pub struct DaemonController {
    data_dir: PathBuf,
    privacy_locked: Arc<AtomicBool>,
    #[cfg(windows)]
    recall_hud_wake: Arc<Mutex<HudWakeHandle>>,
    #[cfg(windows)]
    theme_registry: Arc<Mutex<ThemeRegistry>>,
    translate_config: Arc<Mutex<GuiConfig>>,
    #[cfg(windows)]
    pub(crate) translate_pause: Arc<Mutex<TranslatePauseState>>,
    #[cfg(windows)]
    translate_coordinator: Arc<Mutex<Option<Weak<TranslateCoordinator>>>>,
    #[cfg(windows)]
    context_reranker: Arc<Mutex<Option<Weak<ContextReranker>>>>,
    #[cfg(windows)]
    voice_coordinator: Arc<Mutex<Option<Weak<crate::voice_input::VoiceCoordinator>>>>,
    stop: Option<Arc<AtomicBool>>,
    worker: Option<JoinHandle<()>>,
    last_error: Arc<Mutex<Option<String>>>,
    #[cfg(windows)]
    rime_telemetry: Arc<RimeTelemetry>,
}

impl DaemonController {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_owned(),
            privacy_locked: Arc::default(),
            #[cfg(windows)]
            recall_hud_wake: Arc::new(Mutex::new(HudWakeHandle::new())),
            #[cfg(windows)]
            theme_registry: Arc::new(Mutex::new(ThemeRegistry::load(data_dir))),
            translate_config: Arc::new(Mutex::new(GuiConfig::default())),
            #[cfg(windows)]
            translate_pause: Arc::default(),
            #[cfg(windows)]
            translate_coordinator: Arc::default(),
            #[cfg(windows)]
            context_reranker: Arc::default(),
            #[cfg(windows)]
            voice_coordinator: Arc::default(),
            stop: None,
            worker: None,
            last_error: Arc::new(Mutex::new(None)),
            #[cfg(windows)]
            rime_telemetry: Arc::new(RimeTelemetry::default()),
        }
    }

    #[cfg(windows)]
    pub fn start(&mut self, options: DaemonOptions) -> Result<()> {
        if self.is_running() {
            return Ok(());
        }
        self.stop();
        *self.last_error.lock().unwrap() = None;
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let error = Arc::clone(&self.last_error);
        let data_dir = self.data_dir.clone();
        let recall_hud_wake = HudWakeHandle::new();
        *self.recall_hud_wake.lock().unwrap() = recall_hud_wake.clone();
        *self.theme_registry.lock().unwrap() = ThemeRegistry::load(&data_dir);
        let health = CaptureHealth {
            privacy_locked: Arc::clone(&self.privacy_locked),
            recall_hud_wake,
            theme_registry: Arc::clone(&self.theme_registry),
            telemetry: self.rime_telemetry(),
            error: Some(Arc::clone(&error)),
            translate_config: self.translate_config.clone(),
            translate_pause: self.translate_pause.clone(),
            translate_coordinator: Some(Arc::clone(&self.translate_coordinator)),
            context_reranker: Some(Arc::clone(&self.context_reranker)),
            voice_coordinator: Some(Arc::clone(&self.voice_coordinator)),
        };
        let worker = std::thread::Builder::new()
            .name("GUI capture".into())
            .spawn(move || {
                if let Err(failure) = windows::run_capture(&data_dir, options, worker_stop, health)
                {
                    *error.lock().unwrap() = Some(format!("{failure:#}"));
                }
            })?;
        self.stop = Some(stop);
        self.worker = Some(worker);
        Ok(())
    }

    #[cfg(not(windows))]
    pub fn start(&mut self, _: DaemonOptions) -> Result<()> {
        anyhow::bail!("daemon is available only on Windows");
    }

    pub fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        #[cfg(windows)]
        self.recall_hud_wake.lock().unwrap().request_stop();
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            *self.last_error.lock().unwrap() = Some("capture thread panicked".into());
        }
        #[cfg(windows)]
        {
            *self.translate_coordinator.lock().unwrap() = None;
            *self.context_reranker.lock().unwrap() = None;
            *self.voice_coordinator.lock().unwrap() = None;
        }
    }

    pub(crate) fn set_privacy_locked(&self, locked: bool) {
        self.privacy_locked.store(locked, Ordering::Release);
        #[cfg(windows)]
        if let Some(reranker) = self
            .context_reranker
            .lock()
            .unwrap()
            .as_ref()
            .and_then(Weak::upgrade)
        {
            reranker.set_privacy_locked(locked);
        }
        // Keep RegisterHotKey active while locked; notify Recall HUD to clear any cached memories
        // and close an open unlocked panel immediately.
        #[cfg(windows)]
        self.recall_hud_wake.lock().unwrap().notify_lock_changed();
    }

    pub fn set_translate_config(&self, config: GuiConfig) {
        *self.translate_config.lock().unwrap() = config;
        self.sync_voice_config();
        self.notify_theme_changed();
    }

    pub(crate) fn sync_voice_config(&self) {
        #[cfg(windows)]
        {
            let voice_cfg = self.translate_config.lock().unwrap().voice_input;
            if let Some(voice) = self
                .voice_coordinator
                .lock()
                .unwrap()
                .as_ref()
                .and_then(Weak::upgrade)
            {
                voice.set_hold_ms(voice_cfg.hold_ms);
                voice.set_enabled(voice_cfg.enabled);
            }
        }
    }

    #[cfg(windows)]
    pub(crate) fn unload_voice_engine(&self) {
        if let Some(voice) = self
            .voice_coordinator
            .lock()
            .unwrap()
            .as_ref()
            .and_then(Weak::upgrade)
        {
            voice.unload_engine();
        }
    }

    #[cfg(windows)]
    pub(crate) fn reload_voice_engine(&self) {
        if let Some(voice) = self
            .voice_coordinator
            .lock()
            .unwrap()
            .as_ref()
            .and_then(Weak::upgrade)
        {
            voice.reload_engine();
        }
    }

    pub(crate) fn notify_theme_changed(&self) {
        #[cfg(windows)]
        {
            *self.theme_registry.lock().unwrap() = ThemeRegistry::load(&self.data_dir);
            if let Some(coordinator) = self
                .translate_coordinator
                .lock()
                .unwrap()
                .as_ref()
                .and_then(Weak::upgrade)
            {
                coordinator.refresh_theme();
            }
            if let Some(voice) = self
                .voice_coordinator
                .lock()
                .unwrap()
                .as_ref()
                .and_then(Weak::upgrade)
            {
                voice.refresh_theme();
            }
            self.recall_hud_wake.lock().unwrap().notify_theme_changed();
        }
    }

    pub(crate) fn lock_translate_config(&self) -> std::sync::MutexGuard<'_, GuiConfig> {
        self.translate_config.lock().unwrap()
    }

    pub fn compile_coordinator(&self) -> CompileCoordinator {
        CompileCoordinator::new(&self.data_dir)
    }

    pub fn translate_pause_snapshot(&self) -> TranslatePauseSnapshot {
        let compile_paused = self
            .compile_coordinator()
            .is_translation_paused_by_compile();
        #[cfg(windows)]
        {
            let mut snap = self.translate_pause.lock().unwrap().snapshot();
            snap.compile_paused = compile_paused;
            snap
        }
        #[cfg(not(windows))]
        TranslatePauseSnapshot {
            compile_paused,
            ..TranslatePauseSnapshot::default()
        }
    }

    /// Clears ONLY user/session/dialog pauses; NEVER clears an active compile lease (RFC §5.1).
    pub fn resume_translate_pause(&self) {
        #[cfg(windows)]
        self.translate_pause.lock().unwrap().resume_all();
    }

    pub(crate) fn translate_enter_mode(&self) -> TranslateEnterMode {
        self.translate_config.lock().unwrap().translate.enter_mode
    }

    pub(crate) fn translate_pinned_position(&self) -> Option<(i32, i32)> {
        self.translate_config
            .lock()
            .unwrap()
            .translate
            .pinned_position
    }

    pub fn is_running(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().unwrap().clone()
    }

    #[cfg(test)]
    pub(crate) fn set_last_error_for_test(&self, error: impl Into<String>) {
        *self.last_error.lock().unwrap() = Some(error.into());
    }

    #[cfg(windows)]
    pub fn rime_telemetry(&self) -> Arc<RimeTelemetry> {
        Arc::clone(&self.rime_telemetry)
    }
}

impl Drop for DaemonController {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) fn merge_config_into_options(config: &GuiConfig, options: &mut DaemonOptions) {
    let mut seen = std::collections::HashSet::new();
    let mut merged = Vec::new();
    for name in options
        .blocked_processes
        .iter()
        .chain(&config.blocked_processes)
    {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_ascii_lowercase()) {
            merged.push(trimmed.to_owned());
        }
    }
    options.blocked_processes = merged;
    if options.adapters_path.is_none() {
        options.adapters_path = config
            .adapters_path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
    }
    options.disable_wechat |= config.disable_wechat;
    if options.retention_days.is_none() {
        options.retention_days = config.retention_days;
    }
}

#[cfg(not(windows))]
pub fn run(_: &Path, _: DaemonOptions) -> Result<()> {
    anyhow::bail!("daemon is available only on Windows");
}

#[cfg(windows)]
pub(crate) use windows::ConsoleStop;
#[cfg(windows)]
pub(crate) use windows::load_adapters;
#[cfg(windows)]
pub use windows::run;

#[cfg(windows)]
struct CaptureHealth {
    privacy_locked: Arc<AtomicBool>,
    recall_hud_wake: HudWakeHandle,
    theme_registry: Arc<Mutex<ThemeRegistry>>,
    telemetry: Arc<RimeTelemetry>,
    error: Option<Arc<Mutex<Option<String>>>>,
    translate_config: Arc<Mutex<GuiConfig>>,
    translate_pause: Arc<Mutex<TranslatePauseState>>,
    translate_coordinator: Option<Arc<Mutex<Option<Weak<TranslateCoordinator>>>>>,
    context_reranker: Option<Arc<Mutex<Option<Weak<ContextReranker>>>>>,
    voice_coordinator: Option<Arc<Mutex<Option<Weak<crate::voice_input::VoiceCoordinator>>>>>,
}

#[cfg(windows)]
mod windows {
    use std::{
        collections::VecDeque,
        fs::{self, File, OpenOptions},
        io::Write,
        os::windows::fs::OpenOptionsExt,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc::{self, Receiver, RecvTimeoutError, Sender},
        },
        thread::{self, Scope, ScopedJoinHandle},
        time::{Duration, Instant},
    };

    use anyhow::{Context, anyhow};
    use serde_json::json;
    use typeriary_poc_capture_win::{
        adapter::Adapters,
        core::{
            Access, FlushReason, InputOrigin, InputSample, InputSensor, PrivacyGuard, SensorEvent,
        },
        diff::CommitEngine,
        privacy::LocalPrivacyGuard,
        win_sensor::{SensorMode, WindowsSensor},
    };
    use typeriary_poc_hud_win::{
        recall_store::Memory,
        win_hud::{HudHost, HudSearchFn, HudTheme, run_daemon_with_host},
    };
    use typeriary_poc_wechat_ocr::{WeChatWatchConfig, WeChatWatchEvent, run_watch_loop};

    use super::*;
    use crate::{
        rime::{RIME_PIPE_NAME, RecentRimeDeduper, effective_char},
        rime_pipe::{
            EXCLUDED_PROCESSES, FocusClock, MAX_IDLE_CUTOFF, RimeContextSources,
            run_rime_pipe_loop_with_translate,
        },
        store::{InsertOutcome, MIN_FOCUS_DWELL_MS, MemoryStore, NewCommit, NewFocusDwell},
        unix_time_ms,
    };

    const POLL_INTERVAL: Duration = Duration::from_millis(100);
    const WECHAT_PROCESS: &str = "weixin.exe";

    #[derive(Clone)]
    enum WorkerFailure {
        StopDaemon,
        Report(Option<Arc<Mutex<Option<String>>>>),
    }

    pub fn run(data_dir: &Path, mut options: DaemonOptions) -> Result<()> {
        let mut log = options.ndjson_log.as_deref().map(open_log).transpose()?;
        let _console = ConsoleStop::install()?;
        let stop = Arc::new(AtomicBool::new(false));
        let config = GuiConfig::load_and_migrate(data_dir)?;
        merge_config_into_options(&config, &mut options);
        let privacy_locked = Arc::new(AtomicBool::new(config.privacy_lock.enabled));
        let translate_config = Arc::new(Mutex::new(config));
        if options.on_enter_mode_change.is_none() {
            let data_dir = data_dir.to_owned();
            options.on_enter_mode_change = Some(Arc::new(move |mode| {
                let saved = GuiConfig::load(&data_dir).and_then(|mut config| {
                    config.translate.enter_mode = mode;
                    config.save(&data_dir)
                });
                if saved.is_err() {
                    eprintln!("Could not save the translation Enter mode");
                }
            }));
        }
        if options.on_think_change.is_none() {
            let data_dir = data_dir.to_owned();
            options.on_think_change = Some(Arc::new(move |enabled| {
                let saved = GuiConfig::load(&data_dir).and_then(|mut config| {
                    config.translate.think = enabled;
                    config.save(&data_dir)
                });
                if saved.is_err() {
                    eprintln!("Could not save the translation thinking mode");
                }
            }));
        }
        if options.on_enabled_change.is_none() {
            let data_dir = data_dir.to_owned();
            options.on_enabled_change = Some(Arc::new(move |enabled| {
                let saved = GuiConfig::load(&data_dir).and_then(|mut config| {
                    config.translate.enabled = enabled;
                    config.save(&data_dir)
                });
                if saved.is_err() {
                    eprintln!("Could not save the live translation setting");
                }
            }));
        }
        if options.on_pin_change.is_none() {
            let data_dir = data_dir.to_owned();
            options.on_pin_change = Some(Arc::new(move |position| {
                let saved = GuiConfig::load(&data_dir).and_then(|mut config| {
                    config.translate.pinned_position = position;
                    config.save(&data_dir)
                });
                if saved.is_err() {
                    eprintln!("Could not save the translation bar position");
                }
            }));
        }
        capture(
            data_dir,
            log.as_mut(),
            options,
            stop,
            false,
            Some(&CONSOLE_STOP),
            CaptureHealth {
                privacy_locked,
                recall_hud_wake: HudWakeHandle::new(),
                theme_registry: Arc::new(Mutex::new(ThemeRegistry::load(data_dir))),
                telemetry: Arc::default(),
                error: None,
                translate_config,
                translate_pause: Arc::default(),
                translate_coordinator: None,
                context_reranker: None,
                voice_coordinator: None,
            },
        )
    }

    pub(super) fn run_capture(
        data_dir: &Path,
        options: DaemonOptions,
        stop: Arc<AtomicBool>,
        health: CaptureHealth,
    ) -> Result<()> {
        let mut log = options.ndjson_log.as_deref().map(open_log).transpose()?;
        capture(data_dir, log.as_mut(), options, stop, true, None, health)
    }

    const HUD_SEARCH_LIMIT: usize = 80;

    fn search_hud_memories_guarded(
        data_dir: &Path,
        privacy_locked: &AtomicBool,
        store_slot: &Mutex<Option<MemoryStore>>,
        query: &str,
    ) -> Vec<Memory> {
        if privacy_locked.load(Ordering::Acquire) {
            *store_slot.lock().unwrap() = None;
            return Vec::new();
        }
        let mut slot = store_slot.lock().unwrap();
        if slot.is_none() {
            match MemoryStore::open(data_dir) {
                Ok(store) => *slot = Some(store),
                Err(_) => return Vec::new(),
            }
        }
        let result = slot
            .as_ref()
            .map(|store| store.search_hud_memories(query, HUD_SEARCH_LIMIT));
        match result {
            Some(Ok(items)) => items,
            _ => {
                *slot = None;
                Vec::new()
            }
        }
    }

    fn run_recall_hud(
        data_dir: PathBuf,
        hotkey: &str,
        wake: HudWakeHandle,
        privacy_locked: Arc<AtomicBool>,
        translate_config: Arc<Mutex<GuiConfig>>,
        theme_registry: Arc<Mutex<ThemeRegistry>>,
        on_open_console: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<()> {
        let store_slot: Arc<Mutex<Option<MemoryStore>>> = Arc::new(Mutex::new(None));
        let search_slot = Arc::clone(&store_slot);
        let search_gate = Arc::clone(&privacy_locked);
        let search: HudSearchFn = Arc::new(move |query| {
            search_hud_memories_guarded(&data_dir, &search_gate, &search_slot, query)
        });
        let clear_slot = Arc::clone(&store_slot);
        let clear_gate = Arc::clone(&privacy_locked);
        let on_clear_cache: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            // WAL readers automatically see new commits without reopening; only drop when locked.
            if clear_gate.load(Ordering::Acquire) {
                *clear_slot.lock().unwrap() = None;
            }
        });
        let is_locked: Arc<dyn Fn() -> bool + Send + Sync> =
            Arc::new(move || privacy_locked.load(Ordering::Acquire));
        let theme: Arc<dyn Fn() -> HudTheme + Send + Sync> = Arc::new(move || {
            let (theme_id, color_mode) = {
                let cfg = translate_config.lock().unwrap();
                (cfg.ui_theme.clone(), cfg.ui_color_mode)
            };
            theme_registry
                .lock()
                .unwrap()
                .recall_hud_theme(&theme_id, color_mode)
        });
        run_daemon_with_host(
            hotkey,
            HudHost {
                wake,
                search,
                is_locked,
                on_clear_cache: Some(on_clear_cache),
                theme,
                on_open_console,
            },
        )
        .map_err(|error| anyhow!("{error}"))
    }

    fn open_capture_store(data_dir: &Path, retention_days: Option<u32>) -> Result<MemoryStore> {
        let mut store = MemoryStore::open(data_dir)?;
        if let Some(days) = retention_days.filter(|&days| days > 0) {
            store.purge_older_than_days(u64::from(days))?;
        }
        Ok(store)
    }

    fn append_self_exclusions(blocked: &mut Vec<String>, gui: bool) {
        blocked.extend(EXCLUDED_PROCESSES.map(str::to_owned));
        if gui {
            if let Some(name) = std::env::current_exe().ok().and_then(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            }) {
                blocked.push(name);
            }
            blocked.push("msedgewebview2.exe".into());
        }
    }

    fn capture(
        data_dir: &Path,
        log: Option<&mut File>,
        options: DaemonOptions,
        stop: Arc<AtomicBool>,
        gui: bool,
        console_stop: Option<&AtomicBool>,
        health: CaptureHealth,
    ) -> Result<()> {
        let mut store = open_capture_store(data_dir, options.retention_days)?;
        // Resolve exclusions before any worker (including the separate OCR watcher) starts.
        let adapters = load_adapters(options.adapters_path.as_deref(), &options.blocked_processes)?;
        let disable_wechat = options.disable_wechat
            || LocalPrivacyGuard::new(adapters.blocked_processes.clone())
                .check(WECHAT_PROCESS, false)
                != Access::Normal;
        thread::scope(|scope| {
            let _stop_recall_on_exit = StopHudOnDrop(&health.recall_hud_wake);
            let _stop_on_exit = StopOnDrop(&stop);
            let (send, receive) = mpsc::channel();
            let (dwell_tx, dwell_rx) = mpsc::channel();
            if options.recall_hud_enabled {
                let hotkey = options.recall_hud_hotkey.trim();
                let hotkey = if hotkey.is_empty() {
                    "Alt+Shift+Space"
                } else {
                    hotkey
                }
                .to_owned();
                let hud_data_dir = data_dir.to_owned();
                let privacy_locked = Arc::clone(&health.privacy_locked);
                let recall_wake = health.recall_hud_wake.clone();
                let hud_translate_config = Arc::clone(&health.translate_config);
                let hud_theme_registry = Arc::clone(&health.theme_registry);
                let on_open_console = options.on_open_console.clone();
                let result = spawn_capture(
                    scope,
                    "Recall HUD",
                    &stop,
                    send.clone(),
                    WorkerFailure::Report(health.error.clone()),
                    move |_stop, sender| {
                        drop(sender); // The writer can drain before the native HUD session exits.
                        run_recall_hud(
                            hud_data_dir,
                            &hotkey,
                            recall_wake,
                            privacy_locked,
                            hud_translate_config,
                            hud_theme_registry,
                            on_open_console,
                        )
                    },
                );
                if let Err(error) = result {
                    if let Some(slot) = &health.error {
                        *slot.lock().unwrap() = Some(format!("{error:#}"));
                    } else {
                        eprintln!("{error:#}");
                    }
                }
            }
            let auxiliary = WorkerFailure::Report(health.error.clone());
            let voice = VoiceFallback::default();
            let context_reranker = Arc::new(ContextReranker::new(Some(data_dir.to_owned())));
            if let Some(slot) = &health.context_reranker {
                *slot.lock().unwrap() = Some(Arc::downgrade(&context_reranker));
            }
            context_reranker.set_privacy_locked(health.privacy_locked.load(Ordering::Acquire));
            voice
                .sources
                .set_context_reranker(Arc::clone(&context_reranker));
            let mut rime_blocked = options.blocked_processes;
            append_self_exclusions(&mut rime_blocked, gui);
            let voice_coordinator = match crate::voice_input::VoiceCoordinator::start(
                Arc::clone(&health.translate_config),
                Arc::clone(&health.theme_registry),
                data_dir.to_owned(),
                voice.sources.clone(),
                rime_blocked.clone(),
            ) {
                Ok(coordinator) => {
                    let coordinator = Arc::new(coordinator);
                    if let Some(slot) = &health.voice_coordinator {
                        *slot.lock().unwrap() = Some(Arc::downgrade(&coordinator));
                    }
                    Some(coordinator)
                }
                Err(failure) => {
                    let message = format!("Voice input unavailable: {failure:#}");
                    if let Some(error) = &health.error {
                        *error.lock().unwrap() = Some(message);
                    } else {
                        eprintln!("{message}");
                    }
                    None
                }
            };
            let rime_voice = voice.clone();
            let rime_reranker = Arc::clone(&context_reranker);
            let rime_coordinator_slot = health.translate_coordinator;
            let rime_data_dir = data_dir.to_owned();
            let rime = spawn_capture(
                scope,
                "RIME named pipe",
                &stop,
                send.clone(),
                WorkerFailure::StopDaemon,
                move |stop, send| {
                    let translate = Arc::new(TranslateCoordinator::start_with_adapters(
                        health.translate_config,
                        health.translate_pause,
                        send.clone(),
                        rime_voice.deduper.clone(),
                        rime_voice.sources.clone(),
                        rime_blocked.clone(),
                        options.adapters_path.clone(),
                        options.on_enter_mode_change,
                        options.on_think_change,
                        options.on_pin_change,
                        options.on_enabled_change,
                    )?);
                    translate.set_theme_registry(Arc::clone(&health.theme_registry));
                    translate.set_compile_coordinator(CompileCoordinator::new(&rime_data_dir));
                    translate.set_data_dir(rime_data_dir.clone());
                    translate.set_theme_data_dir(rime_data_dir);
                    if let Some(slot) = &rime_coordinator_slot {
                        *slot.lock().unwrap() = Some(Arc::downgrade(&translate));
                    }
                    run_rime_pipe_loop_with_translate(
                        RIME_PIPE_NAME,
                        stop,
                        health.telemetry,
                        rime_voice.sources,
                        rime_voice.deduper,
                        Some(translate),
                        Some(rime_reranker),
                        rime_blocked,
                        options.adapters_path,
                        |commit| {
                            send.send(commit)
                                .map_err(|_| anyhow!("memory writer stopped"))
                        },
                    )
                },
            )?;
            let uia_voice = voice.clone();
            let uia = spawn_capture(
                scope,
                "Windows UIA",
                &stop,
                send.clone(),
                auxiliary.clone(),
                move |stop, send| capture_uia(stop, send, dwell_tx, gui, uia_voice, adapters),
            )?;
            let wechat = if disable_wechat {
                None
            } else {
                crate::rime_pipe::check_sensor_integrity()?;
                let config = WeChatWatchConfig {
                    process: WECHAT_PROCESS.into(),
                    interval: Duration::from_millis(500),
                    header_config: Default::default(),
                };
                let sources = voice.sources;
                Some(spawn_capture(
                    scope,
                    "WeChat OCR",
                    &stop,
                    send.clone(),
                    auxiliary,
                    move |stop, sender| {
                        drop(sender);
                        capture_wechat(config, stop, sources)
                    },
                )?)
            };
            drop(send);
            let writes = write_commits(
                &mut store,
                log,
                receive,
                dwell_rx,
                &stop,
                console_stop,
                options.retention_days,
            );
            stop.store(true, Ordering::Relaxed);
            health.recall_hud_wake.request_stop();
            let uia_result = join_capture(uia, "Windows UIA");
            let wechat_result = wechat.map(|handle| join_capture(handle, "WeChat OCR"));
            let rime_result = join_capture(rime, "RIME named pipe");
            if let Some(slot) = &health.voice_coordinator {
                *slot.lock().unwrap() = None;
            }
            drop(voice_coordinator);
            writes?;
            uia_result?;
            wechat_result.transpose()?;
            rime_result?;
            Ok(())
        })
    }

    struct StopOnDrop<'a>(&'a AtomicBool);

    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    struct StopHudOnDrop<'a>(&'a HudWakeHandle);

    impl Drop for StopHudOnDrop<'_> {
        fn drop(&mut self) {
            self.0.request_stop();
        }
    }

    fn spawn_capture<'scope>(
        scope: &'scope Scope<'scope, '_>,
        name: &'static str,
        stop: &Arc<AtomicBool>,
        send: Sender<NewCommit>,
        failure: WorkerFailure,
        capture: impl FnOnce(Arc<AtomicBool>, Sender<NewCommit>) -> Result<()> + Send + 'scope,
    ) -> Result<ScopedJoinHandle<'scope, Result<()>>> {
        let stop = Arc::clone(stop);
        thread::Builder::new()
            .name(name.into())
            .spawn_scoped(scope, move || {
                let _stop_on_exit =
                    matches!(failure, WorkerFailure::StopDaemon).then(|| StopOnDrop(&stop));
                let result = capture(Arc::clone(&stop), send)
                    .with_context(|| format!("{name} capture stopped"));
                if let WorkerFailure::Report(error) = failure {
                    if let Err(failure) = result {
                        let message = format!("{failure:#}");
                        if let Some(error) = error {
                            *error.lock().unwrap() = Some(message);
                        } else {
                            eprintln!("{message}");
                        }
                    }
                    Ok(())
                } else {
                    result
                }
            })
            .with_context(|| format!("start {name} capture thread"))
    }

    fn join_capture(handle: ScopedJoinHandle<'_, Result<()>>, name: &str) -> Result<()> {
        handle
            .join()
            .map_err(|_| anyhow!("{name} capture thread panicked"))?
    }

    #[derive(Clone, Default)]
    struct VoiceFallback {
        sources: RimeContextSources,
        deduper: Arc<Mutex<RecentRimeDeduper>>,
    }

    pub(crate) fn load_adapters(path: Option<&Path>, extra_blocked: &[String]) -> Result<Adapters> {
        let mut adapters = if let Some(path) = path {
            let json = fs::read_to_string(path)
                .with_context(|| format!("read adapters {}", path.display()))?;
            Adapters::from_json(&json)
                .map_err(anyhow::Error::from_boxed)
                .with_context(|| format!("parse adapters {}", path.display()))?
        } else {
            Adapters::built_in().map_err(anyhow::Error::from_boxed)?
        };
        adapters.blocked_processes.extend_from_slice(extra_blocked);
        Ok(adapters)
    }

    struct FocusSession {
        clock: FocusClock,
        row: NewFocusDwell,
        last_seen: Instant,
    }

    impl FocusSession {
        fn into_row(mut self) -> NewFocusDwell {
            self.row.commit_count = self.clock.commit_count.load(Ordering::Relaxed);
            self.row
        }
    }

    #[derive(Default)]
    struct FocusDwellTracker {
        sources: RimeContextSources,
        active: Option<FocusSession>,
    }

    impl FocusDwellTracker {
        fn observe(
            &mut self,
            now: Instant,
            now_ms: u64,
            idle: Duration,
            event: &SensorEvent,
        ) -> Option<FocusSession> {
            // Detect Windows Modern Standby / Sleep gaps even when the wake key resets GetLastInputInfo.
            if let Some(active) = &self.active
                && now.saturating_duration_since(active.last_seen) >= MAX_IDLE_CUTOFF
            {
                let gap_end = active.last_seen;
                let elapsed_ms = gap_end
                    .saturating_duration_since(active.clock.started_at)
                    .as_millis() as u64;
                let gap_end_ms = active.row.started_at_ms.saturating_add(elapsed_ms);
                return self.close(gap_end, gap_end_ms);
            }
            if idle >= MAX_IDLE_CUTOFF {
                return self.end_idle(now, now_ms, idle);
            }
            let context = &event.context;
            let InputSample::Editable { control_id, .. } = event.input else {
                return self.close(now, now_ms);
            };
            if context.access != Access::Normal {
                return self.close(now, now_ms);
            }
            let window = (context.window_id, context.process_id);
            let peer = self
                .sources
                .peer_name(window, now)
                .or_else(|| context.peer_name.clone());
            if let Some(active) = &mut self.active
                && active.clock.window == window
                && active.clock.peer == peer
                && active.row.control_id == control_id
            {
                active.row.window_title.clone_from(&context.window_title);
                active.last_seen = now;
                return None;
            }
            let previous = self.close(now, now_ms);
            let clock = FocusClock {
                window,
                peer: peer.clone(),
                started_at: now,
                commit_count: Arc::default(),
            };
            self.sources.update_focus_clock(Some((
                window,
                peer.clone(),
                now,
                Arc::clone(&clock.commit_count),
            )));
            self.active = Some(FocusSession {
                clock,
                last_seen: now,
                row: NewFocusDwell {
                    started_at_ms: now_ms,
                    ended_at_ms: now_ms,
                    duration_ms: 0,
                    app: context.process_name.clone(),
                    window_title: context.window_title.clone(),
                    peer_name: peer,
                    control_id,
                    commit_count: 0,
                },
            });
            previous
        }

        fn close(&mut self, end: Instant, end_ms: u64) -> Option<FocusSession> {
            let mut session = self.active.take()?;
            self.sources.update_focus_clock(None);
            session.row.duration_ms = end
                .saturating_duration_since(session.clock.started_at)
                .as_millis() as u64;
            session.row.ended_at_ms = end_ms.max(session.row.started_at_ms);
            (session.row.duration_ms >= MIN_FOCUS_DWELL_MS).then_some(session)
        }

        fn end_idle(&mut self, now: Instant, now_ms: u64, idle: Duration) -> Option<FocusSession> {
            let start = self.active.as_ref()?.clock.started_at;
            let last_input = now.checked_sub(idle).unwrap_or(start);
            let idle_ms = u64::try_from(idle.as_millis()).unwrap_or(u64::MAX);
            let mut session = self.close(last_input, now_ms.saturating_sub(idle_ms))?;
            session.row.duration_ms = session
                .row
                .duration_ms
                .min(MAX_IDLE_CUTOFF.as_millis() as u64);
            Some(session)
        }

        fn finish(&mut self, now: Instant, now_ms: u64) -> Option<NewFocusDwell> {
            self.close(now, now_ms).map(FocusSession::into_row)
        }
    }

    impl Drop for FocusDwellTracker {
        fn drop(&mut self) {
            self.sources.update_focus_clock(None);
        }
    }

    fn system_idle_duration() -> Duration {
        use ::windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
        let mut input = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            ..Default::default()
        };
        // An unavailable idle clock cannot authorize a new dwell.
        if !unsafe { GetLastInputInfo(&mut input) }.as_bool() {
            return Duration::MAX;
        }
        Duration::from_millis(unsafe { GetTickCount() }.wrapping_sub(input.dwTime).into())
    }

    const UIA_RECONNECT_DELAYS_MS: &[u64] = &[1_000, 2_000, 4_000, 8_000, 15_000];

    fn is_retryable_uia_start_error(err: &anyhow::Error) -> bool {
        use typeriary_poc_capture_win::win_sensor::{UiaInitError, is_retryable_uia_init_error};
        err.chain().any(|cause| {
            cause
                .downcast_ref::<UiaInitError>()
                .is_some_and(|e| is_retryable_uia_init_error(e.source_error()))
                || cause
                    .downcast_ref::<std::sync::mpsc::RecvTimeoutError>()
                    .is_some_and(|e| matches!(e, std::sync::mpsc::RecvTimeoutError::Timeout))
        })
    }

    fn interruptible_sleep(stop: &AtomicBool, total: Duration) {
        let deadline = Instant::now() + total;
        while !stop.load(Ordering::Relaxed) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(remaining.min(Duration::from_millis(100)));
        }
    }

    fn capture_uia(
        stop: Arc<AtomicBool>,
        send: Sender<NewCommit>,
        dwell_tx: Sender<NewFocusDwell>,
        gui: bool,
        voice: VoiceFallback,
        mut adapters: Adapters,
    ) -> Result<()> {
        // Apply self-exclusions before the sensor reads editable values.
        append_self_exclusions(&mut adapters.blocked_processes, gui);
        crate::rime_pipe::check_sensor_integrity()?;
        let mut engine = CommitEngine::new(Duration::from_secs(2), Duration::from_secs(300));
        let session_prefix = u64::from(std::process::id()) << 32;
        static NEXT_GUI_SESSION: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(1);
        let mut current_session = (0, 0);
        let mut tracker = FocusDwellTracker {
            sources: voice.sources.clone(),
            active: None,
        };
        let mut pending = VecDeque::new();
        let mut sensor_error = None;
        let mut consecutive_failures = 0usize;
        'reconnect: while !stop.load(Ordering::Relaxed) {
            let sensor = match WindowsSensor::start_with_pause(
                SensorMode::Live,
                adapters.clone(),
                voice.sources.uia_pause_gate(),
            )
            .map_err(anyhow::Error::from_boxed)
            {
                Ok(sensor) => sensor,
                Err(error) => {
                    if !stop.load(Ordering::Relaxed)
                        && is_retryable_uia_start_error(&error)
                        && consecutive_failures < UIA_RECONNECT_DELAYS_MS.len()
                    {
                        let delay =
                            Duration::from_millis(UIA_RECONNECT_DELAYS_MS[consecutive_failures]);
                        consecutive_failures += 1;
                        eprintln!(
                            "Windows UIA init failed (attempt {consecutive_failures}/{}): {error:#}; retrying in {}s",
                            UIA_RECONNECT_DELAYS_MS.len(),
                            delay.as_secs()
                        );
                        interruptible_sleep(&stop, delay);
                        continue 'reconnect;
                    }
                    sensor_error = Some(error);
                    break 'reconnect;
                }
            };
            let mut received_event = false;
            while !stop.load(Ordering::Relaxed) {
                flush_pending(&mut pending, &send, &dwell_tx, Instant::now())?;
                let sample = match sensor.recv_timeout(POLL_INTERVAL) {
                    Ok(sample) => sample,
                    Err(error) => {
                        let error = anyhow::Error::from_boxed(error);
                        if !stop.load(Ordering::Relaxed)
                            && consecutive_failures < UIA_RECONNECT_DELAYS_MS.len()
                        {
                            let now = Instant::now();
                            let now_ms = unix_time_ms();
                            let end = tracker.active.as_ref().map_or(now, |s| s.last_seen);
                            let end_ms = now_ms.saturating_sub(
                                now.saturating_duration_since(end).as_millis() as u64,
                            );
                            if let Some(dwell) = tracker.finish(end, end_ms) {
                                dwell_tx
                                    .send(dwell)
                                    .map_err(|_| anyhow!("memory writer stopped"))?;
                            }
                            flush_pending(&mut pending, &send, &dwell_tx, now)?;
                            let delay = Duration::from_millis(
                                UIA_RECONNECT_DELAYS_MS[consecutive_failures],
                            );
                            consecutive_failures += 1;
                            eprintln!(
                                "Windows UIA worker disconnected (attempt {consecutive_failures}/{}): {error:#}; restarting in {}s",
                                UIA_RECONNECT_DELAYS_MS.len(),
                                delay.as_secs()
                            );
                            interruptible_sleep(&stop, delay);
                            continue 'reconnect;
                        }
                        sensor_error = Some(error);
                        break 'reconnect;
                    }
                };
                let Some(mut event) = sample else {
                    let idle = system_idle_duration();
                    if idle >= MAX_IDLE_CUTOFF
                        && let Some(session) =
                            tracker.end_idle(Instant::now(), unix_time_ms(), idle)
                    {
                        pending.push_back(PendingCapture::Dwell(session));
                    }
                    continue;
                };
                if !received_event {
                    received_event = true;
                    consecutive_failures = 0;
                }
                let now = Instant::now();
                let now_ms = unix_time_ms();
                // Injection suppresses text ingestion only. The guarded sensor still
                // observes the real focus, including a switch to a restricted control.
                voice.sources.publish_uia(&event.context, event.observed_at);
                if let Some(session) = tracker.observe(now, now_ms, system_idle_duration(), &event)
                {
                    pending.push_back(PendingCapture::Dwell(session));
                }
                if event.context.access == Access::Normal {
                    let editable = match &event.input {
                        InputSample::Editable { control_id, text } => {
                            Some((*control_id, text.as_str()))
                        }
                        _ => None,
                    };
                    voice.sources.publish_uia_scope(
                        &event.context,
                        editable,
                        event.scope_control_id,
                        event.text_scope.take(),
                        event.observed_at,
                    );
                    if voice.sources.ignores_event(event.observed_at) {
                        // Reset the bulk-input baseline while keys are being injected.
                        event.input = InputSample::Unavailable;
                        event.text_scope = None;
                    }
                } else {
                    if event.context.access != Access::Unavailable {
                        voice.sources.publish_uia_non_editable((
                            event.context.window_id,
                            event.context.process_id,
                        ));
                    }
                    // Reset the bulk-input baseline on restricted or transient glitches.
                    event.input = InputSample::Unavailable;
                    event.text_scope = None;
                }
                let Some(commit) = engine.ingest(event) else {
                    continue;
                };
                if commit.origin != InputOrigin::VoiceOrBulkInsert
                    || commit.reason != FlushReason::SendClear
                    || commit
                        .text
                        .chars()
                        .filter(|&ch| effective_char(ch))
                        .take(2)
                        .count()
                        < 2
                {
                    continue;
                }
                // The engine emits sessions in order and starts counting again on every GUI restart.
                let session = if gui {
                    if current_session.0 != commit.session_id {
                        current_session = (
                            commit.session_id,
                            NEXT_GUI_SESSION.fetch_add(1, Ordering::Relaxed),
                        );
                    }
                    current_session.1
                } else {
                    commit.session_id
                };
                let peer_name = voice
                    .sources
                    .peer_name(
                        (commit.context.window_id, commit.context.process_id),
                        Instant::now(),
                    )
                    .or(commit.context.peer_name);
                let window = (commit.context.window_id, commit.context.process_id);
                let clock = tracker.active.as_ref().map(|s| &s.clock).filter(|c| {
                    commit.reason == FlushReason::SendClear
                        && c.matches(window, peer_name.as_deref())
                });
                let commit = NewCommit {
                    timestamp_ms: now_ms,
                    dwell_ms: clock
                        .map(|c| c.elapsed_ms(now))
                        .filter(|&ms| ms >= MIN_FOCUS_DWELL_MS),
                    app: commit.context.process_name,
                    window_title: commit.context.window_title,
                    peer_name,
                    session_id: session_prefix + session,
                    origin: format!("{:?}", commit.origin),
                    reason: format!("{:?}", commit.reason),
                    text: commit.text,
                };
                // Give RIME time to register a matching commit or clear.
                pending.push_back(PendingCapture::Voice {
                    deadline: now + Duration::from_secs(1),
                    commit,
                    count: clock.map(|c| Arc::clone(&c.commit_count)),
                    deduper: voice.deduper.clone(),
                });
            }
        }
        let now = Instant::now();
        let now_ms = unix_time_ms();
        let idle = system_idle_duration();
        tracker.sources.update_focus_clock(None);
        if idle >= MAX_IDLE_CUTOFF
            && let Some(session) = tracker.end_idle(now, now_ms, idle)
        {
            pending.push_back(PendingCapture::Dwell(session));
        }
        let end = if sensor_error.is_some() {
            tracker.active.as_ref().map_or(now, |s| s.last_seen)
        } else {
            now
        };
        let end_ms = now_ms.saturating_sub(now.saturating_duration_since(end).as_millis() as u64);
        while let Some(next) = pending.front() {
            if let PendingCapture::Voice { deadline, .. } = next {
                thread::sleep(deadline.saturating_duration_since(Instant::now()));
            }
            flush_pending(&mut pending, &send, &dwell_tx, Instant::now())?;
        }
        if let Some(dwell) = tracker.finish(end, end_ms) {
            dwell_tx
                .send(dwell)
                .map_err(|_| anyhow!("memory writer stopped"))?;
        }
        sensor_error.map_or(Ok(()), Err)
    }

    enum PendingCapture {
        Voice {
            deadline: Instant,
            commit: NewCommit,
            count: Option<Arc<std::sync::atomic::AtomicUsize>>,
            deduper: Arc<Mutex<RecentRimeDeduper>>,
        },
        Dwell(FocusSession),
    }

    fn flush_pending(
        pending: &mut VecDeque<PendingCapture>,
        send: &Sender<NewCommit>,
        dwell_tx: &Sender<NewFocusDwell>,
        now: Instant,
    ) -> Result<()> {
        while let Some(next) = pending.front() {
            if matches!(next, PendingCapture::Voice { deadline, .. } if *deadline > now) {
                break;
            }
            match pending.pop_front().unwrap() {
                PendingCapture::Dwell(session) => dwell_tx
                    .send(session.into_row())
                    .map_err(|_| anyhow!("memory writer stopped"))?,
                PendingCapture::Voice {
                    commit,
                    count,
                    deduper,
                    ..
                } => {
                    if !deduper.lock().unwrap().should_suppress_voice(
                        &commit.app,
                        &commit.text,
                        now,
                    ) {
                        send.send(commit)
                            .map_err(|_| anyhow!("memory writer stopped"))?;
                        if let Some(count) = count {
                            count.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn capture_wechat(
        config: WeChatWatchConfig,
        stop: Arc<AtomicBool>,
        sources: RimeContextSources,
    ) -> Result<()> {
        run_watch_loop(config, stop, |record| {
            let WeChatWatchEvent::Context(context) = record.event;
            sources.publish_wechat((context.window_id, context.process_id), context.peer_name);
            Ok(())
        })
        .map_err(|error| anyhow!("{error}"))
    }

    const WAL_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(600);
    const WAL_CHECKPOINT_WRITES: usize = 500;
    const RETENTION_PURGE_INTERVAL: Duration = Duration::from_secs(6 * 3600);

    fn write_commits(
        store: &mut MemoryStore,
        mut log: Option<&mut File>,
        receive: Receiver<NewCommit>,
        dwell_rx: Receiver<NewFocusDwell>,
        stop: &AtomicBool,
        console_stop: Option<&AtomicBool>,
        retention_days: Option<u32>,
    ) -> Result<()> {
        let mut writes_since_checkpoint: usize = 0;
        let mut last_checkpoint = Instant::now();
        let mut last_purge = Instant::now();
        loop {
            if console_stop.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                stop.store(true, Ordering::Relaxed);
            }
            match receive.recv_timeout(POLL_INTERVAL) {
                Ok(commit) => {
                    let inserted = store
                        .insert_commit(&commit)
                        .context("write captured commit")?;
                    if inserted != InsertOutcome::Noise {
                        writes_since_checkpoint += 1;
                    }
                    if let Some(file) = log.as_deref_mut()
                        && inserted != InsertOutcome::Noise
                    {
                        write_record(file, &commit).context("append to capture NDJSON")?;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            for dwell in dwell_rx.try_iter() {
                store
                    .insert_focus_dwell(&dwell)
                    .context("write focus dwell")?;
                writes_since_checkpoint += 1;
            }
            if writes_since_checkpoint >= WAL_CHECKPOINT_WRITES
                || (writes_since_checkpoint > 0
                    && last_checkpoint.elapsed() >= WAL_CHECKPOINT_INTERVAL)
            {
                let _ = store.checkpoint_passive();
                writes_since_checkpoint = 0;
                last_checkpoint = Instant::now();
            }
            if let Some(days) = retention_days.filter(|&d| d > 0)
                && last_purge.elapsed() >= RETENTION_PURGE_INTERVAL
            {
                let _ = store.purge_older_than_days(u64::from(days));
                last_purge = Instant::now();
            }
        }
        for dwell in dwell_rx {
            store
                .insert_focus_dwell(&dwell)
                .context("write final focus dwell")?;
        }
        let _ = store.checkpoint_passive();
        Ok(())
    }

    fn open_log(path: &Path) -> Result<File> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .share_mode(0x7)
            .open(path)
            .with_context(|| format!("open shared NDJSON log {}", path.display()))
    }

    fn write_record(file: &mut impl Write, commit: &NewCommit) -> Result<()> {
        let mut record = json!({
            "timestamp_ms": commit.timestamp_ms,
            "type": "commit",
            "data": {
                "text": commit.text,
                "origin": commit.origin,
                "reason": commit.reason,
                "session_id": commit.session_id,
                "context": {
                    "process_name": commit.app,
                    "window_title": commit.window_title,
                    "peer_name": commit.peer_name,
                },
            },
        });
        if let Some(ms) = commit.dwell_ms {
            record["data"]["dwell_ms"] = json!(ms);
        }
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');
        file.write_all(&line)?;
        file.flush()?;
        Ok(())
    }

    static CONSOLE_STOP: AtomicBool = AtomicBool::new(false);
    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetTickCount() -> u32;
        fn SetConsoleCtrlHandler(handler: extern "system" fn(u32) -> i32, add: i32) -> i32;
    }

    extern "system" fn notify_console_stop(event: u32) -> i32 {
        if matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
            CONSOLE_STOP.store(true, Ordering::Relaxed);
            return 1;
        }
        0
    }

    pub(crate) struct ConsoleStop;

    impl ConsoleStop {
        pub(crate) fn install() -> Result<Self> {
            CONSOLE_STOP.store(false, Ordering::Relaxed);
            // The callback only updates a static atomic and never unwinds.
            if unsafe { SetConsoleCtrlHandler(notify_console_stop, 1) } == 0 {
                return Err(std::io::Error::last_os_error()).context("install Ctrl+C handler");
            }
            Ok(Self)
        }

        pub(crate) fn requested(&self) -> bool {
            CONSOLE_STOP.load(Ordering::Relaxed)
        }
    }

    impl Drop for ConsoleStop {
        fn drop(&mut self) {
            // Remove the same callback that was registered during installation.
            unsafe { SetConsoleCtrlHandler(notify_console_stop, 0) };
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::test_support::ScratchDir;
        use typeriary_poc_privacy_gateway::ingest;

        fn editable(now: Instant) -> SensorEvent {
            SensorEvent {
                observed_at: now,
                text_scope: None,
                scope_control_id: None,
                context: typeriary_poc_capture_win::core::ContextSnapshot {
                    window_id: 5,
                    process_id: 6,
                    process_name: "chat.exe".into(),
                    peer_name: Some("测试甲".into()),
                    window_title: "窗口".into(),
                    ..Default::default()
                },
                input: InputSample::Editable {
                    control_id: 7,
                    text: String::new(),
                },
            }
        }

        #[test]
        fn focus_switches_on_window_process_control_and_peer_and_counts_only_matching_commits() {
            let start = Instant::now();
            let at = |ms| start + Duration::from_millis(ms);
            let mut tracker = FocusDwellTracker::default();
            let sources = tracker.sources.clone();
            let mut event = editable(start);
            let observe = |tracker: &mut FocusDwellTracker, ms, event: &SensorEvent| {
                tracker
                    .observe(at(ms), ms, Duration::ZERO, event)
                    .map(FocusSession::into_row)
            };
            assert!(observe(&mut tracker, 0, &event).is_none());
            assert_eq!(sources.record_commit_dwell((5, 6), None, at(999)), None);
            assert_eq!(
                sources.record_commit_dwell((5, 6), Some("测试乙"), at(1100)),
                None
            );
            assert_eq!(sources.record_commit_dwell((5, 8), None, at(1100)), None);
            assert_eq!(
                sources.record_commit_dwell((5, 6), Some("测试甲"), at(1200)),
                Some(1200)
            );
            event.context.window_title = "新标题".into();
            assert!(observe(&mut tracker, 1300, &event).is_none());
            event.context.peer_name = Some("测试乙".into());
            let first = observe(&mut tracker, 1500, &event).unwrap();
            assert_eq!(
                (
                    first.duration_ms,
                    first.commit_count,
                    first.window_title.as_str()
                ),
                (1500, 2, "新标题")
            );
            assert_eq!(first.peer_name.as_deref(), Some("测试甲"));
            event.context.window_id += 1;
            assert!(observe(&mut tracker, 2499, &event).is_none()); // 999ms
            event.context.process_id += 1;
            let second = observe(&mut tracker, 3499, &event).unwrap();
            assert_eq!(
                (
                    second.started_at_ms,
                    second.duration_ms,
                    second.commit_count
                ),
                (2499, 1000, 0)
            );
            event.input = InputSample::Editable {
                control_id: 8,
                text: String::new(),
            };
            assert_eq!(observe(&mut tracker, 4499, &event).unwrap().control_id, 7);
            assert_eq!(tracker.finish(at(5499), 5499).unwrap().control_id, 8);
            assert_eq!(sources.record_commit_dwell((6, 7), None, at(6000)), None);
        }

        #[test]
        fn idle_ends_at_last_real_input_and_only_resumes_after_activity() {
            let start = Instant::now();
            let mut tracker = FocusDwellTracker::default();
            let event = editable(start);
            let mut sample = |seconds, idle| {
                tracker
                    .observe(
                        start + Duration::from_secs(seconds),
                        seconds * 1000,
                        Duration::from_secs(idle),
                        &event,
                    )
                    .map(FocusSession::into_row)
            };
            assert!(sample(5, 0).is_none());
            assert!(sample(11, 0).is_none());
            assert!(sample(200, 189).is_none());
            assert!(sample(310, 299).is_none());
            let first = sample(311, 300).unwrap();
            assert_eq!(
                (first.started_at_ms, first.ended_at_ms, first.duration_ms),
                (5000, 11000, 6000)
            );
            assert!(sample(800, 789).is_none());
            assert!(sample(801, 0).is_none());
            assert!(sample(900, 0).is_none());
            assert!(sample(1100, 0).is_none());
            assert!(sample(1205, 0).is_none());
            let sources = tracker.sources.clone();
            assert_eq!(
                sources.record_commit_dwell((5, 6), None, start + Duration::from_secs(1205)),
                Some(300_000)
            );
            let row = tracker
                .end_idle(
                    start + Duration::from_secs(1505),
                    1_505_000,
                    MAX_IDLE_CUTOFF,
                )
                .unwrap()
                .into_row();
            assert_eq!(
                (
                    row.started_at_ms,
                    row.ended_at_ms,
                    row.duration_ms,
                    row.commit_count
                ),
                (801_000, 1_205_000, 300_000, 1)
            );
            assert!(
                tracker
                    .finish(start + Duration::from_secs(1600), 1_600_000)
                    .is_none()
            );
        }

        #[test]
        fn restricted_or_noneditable_focus_immediately_ends_and_clears_the_clock() {
            let start = Instant::now();
            for (access, input) in [
                (Access::BlockedPassword, editable(start).input),
                (Access::BlockedProcess, editable(start).input),
                (Access::Elevated, editable(start).input),
                (Access::Unavailable, editable(start).input),
                (Access::Normal, InputSample::OtherFocus),
                (Access::Normal, InputSample::Unavailable),
            ] {
                let mut tracker = FocusDwellTracker::default();
                let mut event = editable(start);
                assert!(tracker.observe(start, 10, Duration::ZERO, &event).is_none());
                event.context.access = access;
                event.context.window_title = "受限标题".into();
                event.input = input;
                let end = start + Duration::from_secs(3);
                let row = tracker
                    .observe(end, 3010, Duration::ZERO, &event)
                    .unwrap()
                    .into_row();
                assert_eq!((row.window_title.as_str(), row.duration_ms), ("窗口", 3000));
                assert!(tracker.observe(end, 3010, Duration::ZERO, &event).is_none());
                assert_eq!(tracker.sources.record_commit_dwell((5, 6), None, end), None);
                assert!(
                    tracker
                        .finish(end + Duration::from_secs(10), 13010)
                        .is_none()
                );
            }
        }

        #[test]
        fn pending_voice_keeps_its_original_focus_and_counts_only_after_deduplication() -> Result<()>
        {
            let start = Instant::now();
            let mut tracker = FocusDwellTracker::default();
            let mut event = editable(start);
            tracker.observe(start, 0, Duration::ZERO, &event);
            let count = tracker.active.as_ref().unwrap().clock.commit_count.clone();
            let draft = |text: &str| NewCommit {
                timestamp_ms: 1200,
                dwell_ms: Some(1200),
                app: "chat.exe".into(),
                window_title: "窗口".into(),
                peer_name: Some("测试甲".into()),
                session_id: 1,
                origin: "VoiceOrBulkInsert".into(),
                reason: "SendClear".into(),
                text: text.into(),
            };
            let deadline = start + Duration::from_millis(2200);
            let deduper = Arc::new(Mutex::new(RecentRimeDeduper::default()));
            let mut pending = VecDeque::new();
            for text in ["语音输入", "重复文本"] {
                pending.push_back(PendingCapture::Voice {
                    deadline,
                    commit: draft(text),
                    count: Some(count.clone()),
                    deduper: deduper.clone(),
                });
            }
            let switch = start + Duration::from_millis(1300);
            tracker
                .sources
                .record_commit_dwell((5, 6), Some("测试甲"), switch);
            deduper
                .lock()
                .unwrap()
                .record("chat.exe", "重复文本", switch);
            event.context.peer_name = Some("测试乙".into());
            pending.push_back(PendingCapture::Dwell(
                tracker
                    .observe(switch, 1300, Duration::ZERO, &event)
                    .unwrap(),
            ));
            let (send, receive) = mpsc::channel();
            let (dwell_tx, dwell_rx) = mpsc::channel();
            flush_pending(&mut pending, &send, &dwell_tx, switch)?;
            assert!(receive.try_recv().is_err());
            assert!(dwell_rx.try_recv().is_err());
            flush_pending(&mut pending, &send, &dwell_tx, deadline)?;
            let commit = receive.try_recv()?;
            assert_eq!(
                (commit.text.as_str(), commit.dwell_ms),
                ("语音输入", Some(1200))
            );
            assert!(receive.try_recv().is_err());
            let first = dwell_rx.try_recv()?;
            assert_eq!(
                (first.commit_count, first.peer_name.as_deref()),
                (2, Some("测试甲"))
            );
            assert_eq!(
                tracker
                    .finish(start + Duration::from_secs(3), 3000)
                    .unwrap()
                    .commit_count,
                0
            );
            Ok(())
        }

        #[test]
        fn recall_lock_keeps_hotkey_alive_skips_opening_store_and_searches_full_history()
        -> Result<()> {
            let dir = ScratchDir::new()?;
            let controller = DaemonController::new(dir.path());
            let store_slot = Mutex::new(None);
            let search = |q: &str| {
                search_hud_memories_guarded(dir.path(), &controller.privacy_locked, &store_slot, q)
            };
            controller.set_privacy_locked(true);
            assert!(
                !controller.recall_hud_wake.lock().unwrap().is_stopped(),
                "privacy lock must keep the Recall HUD hotkey active"
            );
            assert!(search("").is_empty());
            assert!(!dir.path().join("memory.sqlite3").exists());
            let mut db = MemoryStore::open(dir.path())?;
            let base = unix_time_ms().saturating_sub(500_000);
            db.insert_commit(&NewCommit {
                dwell_ms: None,
                timestamp_ms: base,
                session_id: 1,
                app: "editor.exe".into(),
                window_title: "Archive".into(),
                peer_name: Some("老张".into()),
                origin: "Typing".into(),
                reason: "SendClear".into(),
                text: "深层历史归档里程碑记录".into(),
            })?;
            for i in 2..=210u64 {
                db.insert_commit(&NewCommit {
                    dwell_ms: None,
                    timestamp_ms: base + i * 1000,
                    session_id: i,
                    app: "editor.exe".into(),
                    window_title: "Notes".into(),
                    peer_name: None,
                    origin: "Typing".into(),
                    reason: "SendClear".into(),
                    text: format!("常规条目编号 {i}"),
                })?;
            }
            drop(db);
            assert!(search("里程碑").is_empty());
            controller.set_privacy_locked(false);
            let hits = search("里程碑");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].text, "深层历史归档里程碑记录");
            assert_eq!(hits[0].peer, "老张");
            controller.set_privacy_locked(true);
            assert!(search("里程碑").is_empty());
            assert!(
                store_slot.lock().unwrap().is_none(),
                "locking must release cached SQLite store handle"
            );
            Ok(())
        }

        #[test]
        fn retention_at_capture_start_only_purges_expired_memories() -> Result<()> {
            let dir = ScratchDir::new()?;
            let mut store = MemoryStore::open(dir.path())?;
            let now = unix_time_ms();
            for days in [1, 10] {
                store.insert_commit(&NewCommit {
                    dwell_ms: None,
                    timestamp_ms: now - days * crate::compile::DAY_MS,
                    app: "editor.exe".into(),
                    window_title: "Notes".into(),
                    peer_name: None,
                    session_id: days,
                    origin: "Typing".into(),
                    reason: "SendClear".into(),
                    text: format!("Project update from {days} days ago"),
                })?;
            }
            drop(store);
            for retention in [None, Some(0)] {
                assert_eq!(
                    open_capture_store(dir.path(), retention)?
                        .active_commits(None)?
                        .len(),
                    2
                );
            }
            let kept = open_capture_store(dir.path(), Some(7))?.active_commits(None)?;
            assert_eq!(kept.len(), 1);
            assert_eq!(kept[0].session_id, 1);
            Ok(())
        }

        #[test]
        fn custom_adapters_extend_process_exclusions() -> Result<()> {
            let dir = ScratchDir::new()?;
            let path = dir.path().join("adapters.json");
            fs::write(&path, r#"{"rules": [], "blocked_processes": ["file.exe"]}"#)?;
            let adapters = load_adapters(Some(&path), &["user.exe".into()])?;
            assert_eq!(adapters.blocked_processes, ["file.exe", "user.exe"]);
            fs::write(&path, "{}!")?;
            assert!(
                load_adapters(Some(&path), &[])
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("adapters.json")
            );
            Ok(())
        }

        #[test]
        fn shutdown_drains_pending_commits_into_sqlite_and_shared_ndjson() -> Result<()> {
            let data = ScratchDir::new()?;
            let mut store = MemoryStore::open(data.path())?;
            let path = data.path().join("capture.ndjson");
            let mut log = open_log(&path)?;
            let (send, receive) = mpsc::channel();
            let commit = NewCommit {
                timestamp_ms: 1500,
                dwell_ms: Some(1250),
                app: "Weixin.exe".into(),
                window_title: "微信".into(),
                peer_name: Some("张三".into()),
                session_id: 12,
                origin: "VisualOcr".into(),
                reason: "SendClear".into(),
                text: "确认交付\n周一发送".into(),
            };
            send.send(commit)?;
            drop(send);
            let (dwell_tx, dwell_rx) = mpsc::channel();
            dwell_tx.send(NewFocusDwell {
                started_at_ms: 250,
                ended_at_ms: 1500,
                duration_ms: 1250,
                app: "Weixin.exe".into(),
                window_title: "微信".into(),
                peer_name: Some("张三".into()),
                control_id: 7,
                commit_count: 1,
            })?;
            drop(dwell_tx);

            let stop = AtomicBool::new(false);
            assert_eq!(notify_console_stop(CTRL_C_EVENT), 1);
            let result = write_commits(
                &mut store,
                Some(&mut log),
                receive,
                dwell_rx,
                &stop,
                Some(&CONSOLE_STOP),
                None,
            );
            CONSOLE_STOP.store(false, Ordering::Relaxed);
            result?;
            assert!(stop.load(Ordering::Relaxed));

            let records = ingest::read_ndjson_file(&path)?;
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].dwell_ms, Some(1250));
            assert_eq!(records[0].text, "确认交付\n周一发送");
            assert_eq!(records[0].peer_name.as_deref(), Some("张三"));
            assert_eq!(records[0].origin, "VisualOcr");
            assert_eq!(store.active_commits(None)?[0].timestamp_ms, 1500);
            assert_eq!(store.stats()?.total_dwell_ms, 1250);
            assert_eq!(store.import_ndjson(&path)?.duplicates, 1);
            Ok(())
        }

        #[test]
        fn merge_config_into_options_dedups_blocks_and_preserves_explicit_flags() {
            let mut config = GuiConfig::default();
            config.blocked_processes = vec![
                "notes.exe".into(),
                "Keep.exe".into(),
                "  ".into(),
                "vault.exe".into(),
            ];
            config.adapters_path = Some("  custom/adapters.json  ".into());
            config.disable_wechat = true;
            config.retention_days = Some(14);
            let mut options = DaemonOptions {
                blocked_processes: vec!["Notes.EXE".into(), "cli.exe".into()],
                adapters_path: None,
                disable_wechat: false,
                retention_days: None,
                ..Default::default()
            };
            merge_config_into_options(&config, &mut options);
            assert_eq!(
                options.blocked_processes,
                ["Notes.EXE", "cli.exe", "Keep.exe", "vault.exe"]
            );
            assert_eq!(
                options.adapters_path,
                Some(PathBuf::from("custom/adapters.json"))
            );
            assert!(options.disable_wechat);
            assert_eq!(options.retention_days, Some(14));

            // Explicit CLI overrides are preserved.
            let mut explicit = DaemonOptions {
                adapters_path: Some(PathBuf::from("cli-adapters.json")),
                disable_wechat: false,
                retention_days: Some(3),
                ..Default::default()
            };
            let mut quiet_config = GuiConfig::default();
            quiet_config.adapters_path = Some("gui-adapters.json".into());
            quiet_config.disable_wechat = false;
            quiet_config.retention_days = Some(30);
            merge_config_into_options(&quiet_config, &mut explicit);
            assert_eq!(
                explicit.adapters_path,
                Some(PathBuf::from("cli-adapters.json"))
            );
            assert!(!explicit.disable_wechat);
            assert_eq!(explicit.retention_days, Some(3));
        }

        #[test]
        fn translate_pause_snapshot_reports_compile_paused_and_ignores_resume() -> Result<()> {
            let dir = crate::test_support::ScratchDir::new()?;
            let controller = DaemonController::new(dir.path());
            let initial = controller.translate_pause_snapshot();
            assert!(!initial.compile_paused);
            assert!(!initial.session_paused);
            assert_eq!(initial.muted_dialog_count, 0);

            controller.translate_pause.lock().unwrap().pause_session();
            let guard = controller.compile_coordinator().acquire(
                "daemon-compile-1",
                crate::inference::routing::ExecutionSource::ManualGui,
            )?;
            let during = controller.translate_pause_snapshot();
            assert!(during.compile_paused);
            assert!(during.session_paused);

            // resume_translate_pause MUST clear session_paused while keeping compile_paused = true.
            controller.resume_translate_pause();
            let after_resume = controller.translate_pause_snapshot();
            assert!(after_resume.compile_paused);
            assert!(!after_resume.session_paused);

            drop(guard);
            let after_release = controller.translate_pause_snapshot();
            assert!(!after_release.compile_paused);
            assert!(!after_release.session_paused);
            Ok(())
        }

        #[test]
        fn focus_dwell_closes_at_last_seen_across_sleep_gap() {
            let start = Instant::now();
            let mut tracker = FocusDwellTracker::default();
            let event = editable(start);
            assert!(
                tracker
                    .observe(start, 1_000, Duration::ZERO, &event)
                    .is_none()
            );
            let before_sleep = start + Duration::from_secs(10);
            assert!(
                tracker
                    .observe(before_sleep, 11_000, Duration::ZERO, &event)
                    .is_none()
            );
            // System sleeps for 10 minutes; wake keypress resets system idle to 0s.
            let after_wake = before_sleep + Duration::from_secs(600);
            let closed = tracker
                .observe(after_wake, 611_000, Duration::ZERO, &event)
                .expect("sleep gap must close active dwell at last_seen")
                .into_row();
            assert_eq!(closed.duration_ms, 10_000);
            assert_eq!(closed.ended_at_ms, 11_000);
            assert!(tracker.active.is_none());
        }
    }
}
