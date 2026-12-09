use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
};

use anyhow::Result;

use crate::config::{CaptureMode, GuiConfig, TranslateEnterMode};
#[cfg(windows)]
use crate::rime_pipe::RimeTelemetry;

#[derive(Default)]
pub struct DaemonOptions {
    pub ndjson_log: Option<PathBuf>,
    pub wechat_hud: bool,
    pub crop_config: Option<PathBuf>,
    pub disable_wechat: bool,
    pub capture_mode: CaptureMode,
    pub blocked_processes: Vec<String>,
    pub adapters_path: Option<PathBuf>,
    pub recall_hud_enabled: bool,
    pub recall_hud_hotkey: String,
    pub retention_days: Option<u32>,
    pub on_pin_change: Option<Arc<dyn Fn(Option<(i32, i32)>) + Send + Sync>>,
    pub on_enter_mode_change: Option<Arc<dyn Fn(TranslateEnterMode) + Send + Sync>>,
}

pub struct DaemonController {
    #[cfg(windows)]
    data_dir: PathBuf,
    hud_enabled: Arc<AtomicBool>,
    translate_config: Arc<Mutex<GuiConfig>>,
    stop: Option<Arc<AtomicBool>>,
    worker: Option<JoinHandle<()>>,
    last_error: Arc<Mutex<Option<String>>>,
    #[cfg(windows)]
    rime_telemetry: Arc<RimeTelemetry>,
}

impl DaemonController {
    pub fn new(data_dir: &Path) -> Self {
        #[cfg(not(windows))]
        let _ = data_dir;
        Self {
            #[cfg(windows)]
            data_dir: data_dir.to_owned(),
            hud_enabled: Arc::new(AtomicBool::new(false)),
            translate_config: Arc::new(Mutex::new(GuiConfig::default())),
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
        self.set_wechat_hud(options.wechat_hud);
        *self.last_error.lock().unwrap() = None;
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let hud = Arc::clone(&self.hud_enabled);
        let error = Arc::clone(&self.last_error);
        let telemetry = self.rime_telemetry();
        let data_dir = self.data_dir.clone();
        let translate_config = self.translate_config.clone();
        let worker = std::thread::Builder::new()
            .name("GUI capture".into())
            .spawn(move || {
                if let Err(failure) = windows::run_capture(
                    &data_dir,
                    options,
                    worker_stop,
                    hud,
                    telemetry,
                    Arc::clone(&error),
                    translate_config,
                ) {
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
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            *self.last_error.lock().unwrap() = Some("capture thread panicked".into());
        }
    }

    pub fn set_wechat_hud(&self, enabled: bool) {
        self.hud_enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn set_translate_config(&self, config: GuiConfig) {
        *self.translate_config.lock().unwrap() = config;
    }

    pub(crate) fn lock_translate_config(&self) -> std::sync::MutexGuard<'_, GuiConfig> {
        self.translate_config.lock().unwrap()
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

    pub fn wechat_hud_enabled(&self) -> bool {
        self.hud_enabled.load(Ordering::Relaxed)
    }

    pub fn is_running(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().unwrap().clone()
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
        core::{Access, FlushReason, InputOrigin, InputSensor, PrivacyGuard},
        diff::CommitEngine,
        privacy::LocalPrivacyGuard,
        win_sensor::{SensorMode, WindowsSensor},
    };
    use typeriary_poc_hud_win::{recall_store::RecallStore, win_hud::run_daemon_with_provider};
    use typeriary_poc_wechat_ocr::{WeChatWatchConfig, WeChatWatchEvent, run_watch_loop};

    use super::*;
    use crate::{
        rime::{RIME_PIPE_NAME, RecentRimeDeduper, effective_char},
        rime_pipe::{EXCLUDED_PROCESSES, RimeContextSources, run_rime_pipe_loop_with_translate},
        store::{InsertOutcome, MemoryStore, NewCommit},
        translate_hud::TranslateCoordinator,
        unix_time_ms,
    };

    const POLL_INTERVAL: Duration = Duration::from_millis(100);
    const WECHAT_PROCESS: &str = "weixin.exe";

    struct CaptureHealth {
        telemetry: Arc<RimeTelemetry>,
        error: Option<Arc<Mutex<Option<String>>>>,
        translate_config: Arc<Mutex<GuiConfig>>,
    }

    #[derive(Clone)]
    enum WorkerFailure {
        StopDaemon,
        Report(Option<Arc<Mutex<Option<String>>>>),
    }

    pub fn run(data_dir: &Path, mut options: DaemonOptions) -> Result<()> {
        let mut log = options.ndjson_log.as_deref().map(open_log).transpose()?;
        let _console = ConsoleStop::install()?;
        let stop = Arc::new(AtomicBool::new(false));
        let translate_config = Arc::new(Mutex::new(GuiConfig::load(data_dir)?));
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
            None,
            Some(&CONSOLE_STOP),
            CaptureHealth {
                telemetry: Arc::default(),
                error: None,
                translate_config,
            },
        )
    }

    pub(super) fn run_capture(
        data_dir: &Path,
        options: DaemonOptions,
        stop: Arc<AtomicBool>,
        hud: Arc<AtomicBool>,
        telemetry: Arc<RimeTelemetry>,
        error: Arc<Mutex<Option<String>>>,
        translate_config: Arc<Mutex<GuiConfig>>,
    ) -> Result<()> {
        let mut log = options.ndjson_log.as_deref().map(open_log).transpose()?;
        capture(
            data_dir,
            log.as_mut(),
            options,
            stop,
            Some(hud),
            None,
            CaptureHealth {
                telemetry,
                error: Some(error),
                translate_config,
            },
        )
    }

    fn open_capture_store(data_dir: &Path, retention_days: Option<u32>) -> Result<MemoryStore> {
        let mut store = MemoryStore::open(data_dir)?;
        if let Some(days) = retention_days.filter(|&days| days > 0) {
            store.purge_older_than_days(u64::from(days))?;
        }
        Ok(store)
    }

    fn capture(
        data_dir: &Path,
        log: Option<&mut File>,
        options: DaemonOptions,
        stop: Arc<AtomicBool>,
        hud: Option<Arc<AtomicBool>>,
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
            let _stop_on_exit = StopOnDrop(&stop);
            let (send, receive) = mpsc::channel();
            let gui = hud.is_some();
            let hybrid = options.capture_mode == CaptureMode::RimeHybrid;
            if options.recall_hud_enabled {
                let hotkey = options.recall_hud_hotkey.trim();
                let hotkey = if hotkey.is_empty() {
                    "Alt+Shift+Space"
                } else {
                    hotkey
                }
                .to_owned();
                let hud_data_dir = data_dir.to_owned();
                let result = spawn_capture(
                    scope,
                    "Recall HUD",
                    &stop,
                    send.clone(),
                    WorkerFailure::Report(health.error.clone()),
                    move |stop, _| {
                        run_daemon_with_provider(
                            &hotkey,
                            stop,
                            Arc::new(move || {
                                MemoryStore::open(&hud_data_dir)
                                    .and_then(|s| s.to_hud_recall_store(200))
                                    .unwrap_or_else(|_| RecallStore::from_memories(Vec::new()))
                            }),
                        )
                        .map_err(|error| anyhow!("{error}"))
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
            let auxiliary = if hybrid {
                WorkerFailure::Report(health.error)
            } else {
                WorkerFailure::StopDaemon
            };
            let voice = hybrid.then(VoiceFallback::default);
            let rime = if let Some(voice) = &voice {
                let voice = voice.clone();
                Some(spawn_capture(
                    scope,
                    "RIME named pipe",
                    &stop,
                    send.clone(),
                    WorkerFailure::StopDaemon,
                    move |stop, send| {
                        let translate = TranslateCoordinator::new(
                            health.translate_config,
                            send.clone(),
                            voice.deduper.clone(),
                            voice.sources.clone(),
                            options.on_enter_mode_change,
                            options.on_pin_change,
                        )?;
                        run_rime_pipe_loop_with_translate(
                            RIME_PIPE_NAME,
                            stop,
                            health.telemetry,
                            voice.sources,
                            voice.deduper,
                            Some(Arc::new(translate)),
                            options.blocked_processes,
                            options.adapters_path,
                            |commit| {
                                send.send(commit)
                                    .map_err(|_| anyhow!("memory writer stopped"))
                            },
                        )
                    },
                )?)
            } else {
                None
            };
            let uia_voice = voice.clone();
            let uia = spawn_capture(
                scope,
                "Windows UIA",
                &stop,
                send.clone(),
                auxiliary.clone(),
                move |stop, send| capture_uia(stop, send, gui, uia_voice, disable_wechat, adapters),
            )?;
            let wechat = if disable_wechat {
                None
            } else {
                let config = WeChatWatchConfig {
                    enable_hud: options.wechat_hud,
                    hud_enabled: hud,
                    crop_config: options.crop_config,
                    header_only: hybrid,
                    ..Default::default()
                };
                Some(spawn_capture(
                    scope,
                    "WeChat OCR",
                    &stop,
                    send.clone(),
                    auxiliary,
                    move |stop, send| {
                        capture_wechat(config, stop, send, voice.map(|voice| voice.sources))
                    },
                )?)
            };
            drop(send);
            let writes = write_commits(&mut store, log, receive, &stop, console_stop);
            stop.store(true, Ordering::Relaxed);
            let uia_result = join_capture(uia, "Windows UIA");
            let wechat_result = wechat.map(|handle| join_capture(handle, "WeChat OCR"));
            let rime_result = rime.map(|handle| join_capture(handle, "RIME named pipe"));
            writes?;
            uia_result?;
            wechat_result.transpose()?;
            rime_result.transpose()?;
            Ok(())
        })
    }

    struct StopOnDrop<'a>(&'a AtomicBool);

    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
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

    fn capture_uia(
        stop: Arc<AtomicBool>,
        send: Sender<NewCommit>,
        gui: bool,
        voice: Option<VoiceFallback>,
        disable_wechat: bool,
        mut adapters: Adapters,
    ) -> Result<()> {
        // Apply the exclusion before the sensor reads editable values.
        let exclude_weixin = voice.is_none() || disable_wechat;
        if exclude_weixin {
            adapters.blocked_processes.push(WECHAT_PROCESS.into());
        }
        if voice.is_some() {
            adapters
                .blocked_processes
                .extend(EXCLUDED_PROCESSES.map(str::to_owned));
        }
        if gui {
            if let Some(name) = std::env::current_exe().ok().and_then(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            }) {
                adapters.blocked_processes.push(name);
            }
            adapters.blocked_processes.push("msedgewebview2.exe".into());
        }
        let sensor =
            WindowsSensor::start(SensorMode::Live, adapters).map_err(anyhow::Error::from_boxed)?;
        let mut engine = CommitEngine::new(Duration::from_secs(2), Duration::from_secs(300));
        let session_prefix = u64::from(std::process::id()) << 32;
        static NEXT_GUI_SESSION: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(1);
        let mut current_session = (0, 0);
        let mut pending_voice = VecDeque::new();
        while !stop.load(Ordering::Relaxed) {
            if let Some(voice) = &voice {
                flush_voice(&mut pending_voice, voice, &send, Instant::now())?;
            }
            let Some(event) = sensor
                .recv_timeout(POLL_INTERVAL)
                .map_err(anyhow::Error::from_boxed)?
            else {
                continue;
            };
            if exclude_weixin
                && event
                    .context
                    .process_name
                    .eq_ignore_ascii_case(WECHAT_PROCESS)
            {
                continue;
            }
            if let Some(voice) = &voice {
                voice.sources.publish_uia(&event.context, event.observed_at);
            }
            let Some(commit) = engine.ingest(event) else {
                continue;
            };
            if voice.is_some()
                && (commit.origin != InputOrigin::VoiceOrBulkInsert
                    || commit.reason != FlushReason::SendClear
                    || commit
                        .text
                        .chars()
                        .filter(|&ch| effective_char(ch))
                        .take(2)
                        .count()
                        < 2)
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
                .as_ref()
                .and_then(|voice| {
                    voice.sources.peer_name(
                        (commit.context.window_id, commit.context.process_id),
                        Instant::now(),
                    )
                })
                .or(commit.context.peer_name);
            let commit = NewCommit {
                timestamp_ms: unix_time_ms(),
                app: commit.context.process_name,
                window_title: commit.context.window_title,
                peer_name,
                session_id: session_prefix + session,
                origin: format!("{:?}", commit.origin),
                reason: format!("{:?}", commit.reason),
                text: commit.text,
            };
            if voice.is_some() {
                // Give RIME time to register a matching commit or clear.
                pending_voice.push_back((Instant::now() + Duration::from_secs(1), commit));
            } else {
                send.send(commit)
                    .map_err(|_| anyhow!("memory writer stopped"))?;
            }
        }
        if let Some(voice) = &voice {
            while let Some((deadline, _)) = pending_voice.front() {
                thread::sleep(deadline.saturating_duration_since(Instant::now()));
                flush_voice(&mut pending_voice, voice, &send, Instant::now())?;
            }
        }
        Ok(())
    }

    fn flush_voice(
        pending: &mut VecDeque<(Instant, NewCommit)>,
        voice: &VoiceFallback,
        send: &Sender<NewCommit>,
        now: Instant,
    ) -> Result<()> {
        while pending
            .front()
            .is_some_and(|(deadline, _)| *deadline <= now)
        {
            let (_, commit) = pending.pop_front().unwrap();
            if !voice
                .deduper
                .lock()
                .unwrap()
                .should_suppress_voice(&commit.app, &commit.text, now)
            {
                send.send(commit)
                    .map_err(|_| anyhow!("memory writer stopped"))?;
            }
        }
        Ok(())
    }

    fn capture_wechat(
        config: WeChatWatchConfig,
        stop: Arc<AtomicBool>,
        send: Sender<NewCommit>,
        sources: Option<RimeContextSources>,
    ) -> Result<()> {
        run_watch_loop(config, stop, |record| {
            if let Some(sources) = &sources {
                if let WeChatWatchEvent::Context(context) = record.event {
                    sources
                        .publish_wechat((context.window_id, context.process_id), context.peer_name);
                }
            } else if let WeChatWatchEvent::Commit(commit) = record.event {
                send.send(NewCommit {
                    timestamp_ms: u64::try_from(record.timestamp_ms)?,
                    app: commit.context.process_name,
                    window_title: commit.context.window_title.into(),
                    peer_name: commit.context.peer_name,
                    session_id: commit.session_id,
                    origin: commit.origin.into(),
                    reason: commit.reason.into(),
                    text: commit.text,
                })
                .map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::BrokenPipe, "memory writer stopped")
                })?;
            }
            Ok(())
        })
        .map_err(|error| anyhow!("{error}"))
    }

    fn write_commits(
        store: &mut MemoryStore,
        mut log: Option<&mut File>,
        receive: Receiver<NewCommit>,
        stop: &AtomicBool,
        console_stop: Option<&AtomicBool>,
    ) -> Result<()> {
        loop {
            if console_stop.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                stop.store(true, Ordering::Relaxed);
            }
            match receive.recv_timeout(POLL_INTERVAL) {
                Ok(commit) => {
                    let inserted = store
                        .insert_commit(&commit)
                        .context("write captured commit")?;
                    if let Some(file) = log.as_deref_mut()
                        && inserted != InsertOutcome::Noise
                    {
                        write_record(file, &commit).context("append to capture NDJSON")?;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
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
        let record = json!({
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

        #[test]
        fn retention_at_capture_start_only_purges_expired_memories() -> Result<()> {
            let dir = ScratchDir::new()?;
            let mut store = MemoryStore::open(dir.path())?;
            let now = unix_time_ms();
            for days in [1, 10] {
                store.insert_commit(&NewCommit {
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

            let stop = AtomicBool::new(false);
            assert_eq!(notify_console_stop(CTRL_C_EVENT), 1);
            let result = write_commits(
                &mut store,
                Some(&mut log),
                receive,
                &stop,
                Some(&CONSOLE_STOP),
            );
            CONSOLE_STOP.store(false, Ordering::Relaxed);
            result?;
            assert!(stop.load(Ordering::Relaxed));

            let records = ingest::read_ndjson_file(&path)?;
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].text, "确认交付\n周一发送");
            assert_eq!(records[0].peer_name.as_deref(), Some("张三"));
            assert_eq!(records[0].origin, "VisualOcr");
            assert_eq!(store.active_commits(None)?[0].timestamp_ms, 1500);
            assert_eq!(store.import_ndjson(&path)?.duplicates, 1);
            Ok(())
        }
    }
}
