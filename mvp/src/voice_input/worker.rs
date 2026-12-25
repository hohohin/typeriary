use std::{
    mem::size_of,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use typeriary_poc_capture_win::{
    core::{Access, PrivacyGuard},
    privacy::{LocalPrivacyGuard, window_access},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, RECT, WPARAM},
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        UI::{
            Input::KeyboardAndMouse::{
                GetKeyboardLayout, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
                KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC,
                MapVirtualKeyW, SendInput, VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU, VK_NONAME,
                VK_RWIN,
            },
            TextServices::{
                CLSID_TF_InputProcessorProfiles, GUID_TFCAT_TIP_KEYBOARD,
                ITfInputProcessorProfileMgr, TF_INPUTPROCESSORPROFILE,
                TF_PROFILETYPE_INPUTPROCESSOR,
            },
            WindowsAndMessaging::{
                DispatchMessageW, FindWindowW, GetWindowRect, GetWindowThreadProcessId, MSG,
                PM_REMOVE, PeekMessageW, PostMessageW, PostThreadMessageW,
                SPI_GETTHREADLOCALINPUTSETTINGS, SystemParametersInfoW, TranslateMessage, WM_APP,
                WM_CLOSE, WM_QUIT,
            },
        },
    },
    core::{BOOL, GUID, w},
};

use super::{
    ASR_IDLE_UNLOAD, MAX_HOLD_DURATION, VK_RMENU_CODE, VoiceHudPhase,
    hook::{key_down, key_hook_loop},
    hud::{set_active_voice_hud_rect, ui_hud_loop},
    state::{AsrBackend, AsrJob, run_asr_loop_with},
};
use crate::{
    config::GuiConfig,
    rime_pipe::{
        EXCLUDED_PROCESSES, HIGH_INTEGRITY, RimeContextSources, WindowKey,
        current_process_integrity, foreground_window, gui_thread_info, process_identity_for_pid,
    },
    theme::ThemeRegistry,
    translate_hud::{ThemePalette, caret_rect, rect, weasel_candidate_windows},
    voice_asr::{LocalAsrEngine, MicRecorder, audio_has_speech, detect_voice_status},
};

pub(super) const VOICE_INJECT_TAG: usize = 0x5459_5643;
const CLSID_WEASEL_TIP: GUID = GUID::from_u128(0xa3f4cded_b1e9_41ee_9ca6_7b4d0de6cb0a);
const WEASEL_LANGIDS: [u16; 5] = [0x0804, 0x0404, 0x0C04, 0x1004, 0x1404];

pub(super) const TICK_MS: u32 = 33;
const WORKER_QUEUE_CAP: usize = 64;

pub(super) const WM_VOICE_PRECHECK_RESULT: u32 = WM_APP + 10;
pub(super) const WM_VOICE_HUD_STATE: u32 = WM_APP + 11;
pub(super) const WM_VOICE_THEME_REFRESH: u32 = WM_APP + 12;
pub(super) const WM_VOICE_SYNC_HOOK: u32 = WM_APP + 13;
pub(super) const WM_VOICE_ARM_HOLD: u32 = WM_APP + 14;
pub(super) const WM_VOICE_CANCEL_HOLD: u32 = WM_APP + 15;
pub(super) const WM_VOICE_HOLD_FIRED: u32 = WM_APP + 16;
pub(super) const WM_VOICE_SESSION_ENDED: u32 = WM_APP + 17;

const MODEL_MISSING_SHOW_MS: u64 = 2200;
const MIC_ERROR_SHOW_MS: u64 = 2000;
const NO_SPEECH_SHOW_MS: u64 = 1100;
const INJECT_ERROR_SHOW_MS: u64 = 1800;

struct ComSta;
impl ComSta {
    fn enter() -> Option<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        hr.is_ok().then_some(Self)
    }
}
impl Drop for ComSta {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

pub(super) struct Shared {
    config: Arc<Mutex<GuiConfig>>,
    theme_registry: Arc<Mutex<ThemeRegistry>>,
    data_dir: PathBuf,
    sources: RimeContextSources,
    guard: LocalPrivacyGuard,
    asr_tx: Mutex<Option<SyncSender<AsrJob>>>,
    pub(super) enabled: AtomicBool,
    hold_ms: AtomicU64,
    pub(super) stopped: AtomicBool,
    pub(super) stop_requested_seq: AtomicU64,
    latest_peak_bits: Arc<AtomicU64>,
    pub(super) hud_state: Mutex<HudSnapshot>,
    worker_tx: Mutex<Option<SyncSender<WorkerMsg>>>,
    hud_hwnd: AtomicU64,
    hook_tid: AtomicU32,
    pub(super) hook_active: AtomicBool,
}

#[derive(Clone, Debug)]
pub(super) struct HudSnapshot {
    pub(super) phase: VoiceHudPhase,
    pub(super) seq: u64,
    pub(super) target: WindowKey,
    pub(super) anchor: Option<RECT>,
    pub(super) started_at: Instant,
    pub(super) hide_at: Option<Instant>,
}

impl Default for HudSnapshot {
    fn default() -> Self {
        Self {
            phase: VoiceHudPhase::Hidden,
            seq: 0,
            target: (0, 0),
            anchor: None,
            started_at: Instant::now(),
            hide_at: None,
        }
    }
}

pub(super) enum WorkerMsg {
    Precheck {
        seq: u64,
        fg_window: WindowKey,
    },
    Activate {
        seq: u64,
        vk: u16,
        fg_window: WindowKey,
    },
    Stop {
        seq: u64,
        cancel: bool,
    },
    UnloadEngine,
    Shutdown,
}

impl Shared {
    pub(super) fn send_worker(&self, msg: WorkerMsg) {
        if let Some(tx) = self.worker_tx.lock().unwrap().as_ref() {
            let _ = tx.try_send(msg);
        }
    }

    fn send_asr(&self, job: AsrJob) {
        if let Some(tx) = self.asr_tx.lock().unwrap().as_ref() {
            let _ = tx.try_send(job);
        }
    }

    pub(super) fn post_hud(&self, msg: u32, wp: usize, lp: isize) {
        let raw = self.hud_hwnd.load(Ordering::Acquire);
        if raw != 0 {
            let _ =
                unsafe { PostMessageW(Some(HWND(raw as usize as _)), msg, WPARAM(wp), LPARAM(lp)) };
        }
    }

    pub(super) fn post_hook(&self, msg: u32, wp: usize, lp: isize) {
        let tid = self.hook_tid.load(Ordering::Acquire);
        if tid != 0 {
            let _ = unsafe { PostThreadMessageW(tid, msg, WPARAM(wp), LPARAM(lp)) };
        }
    }

    fn set_hud(&self, snapshot: HudSnapshot) {
        *self.hud_state.lock().unwrap() = snapshot;
        self.post_hud(WM_VOICE_HUD_STATE, 0, 0);
    }

    fn show_toast(
        &self,
        phase: VoiceHudPhase,
        seq: u64,
        target: WindowKey,
        anchor: Option<RECT>,
        duration_ms: u64,
    ) {
        let now = Instant::now();
        self.set_hud(HudSnapshot {
            phase,
            seq,
            target,
            anchor,
            started_at: now,
            hide_at: Some(now + Duration::from_millis(duration_ms)),
        });
    }

    fn hide_hud(&self, seq: u64) {
        self.set_hud(HudSnapshot {
            phase: VoiceHudPhase::Hidden,
            seq,
            ..HudSnapshot::default()
        });
    }

    fn set_peak(&self, peak: f32) {
        self.latest_peak_bits
            .store(peak.to_bits() as u64, Ordering::Relaxed);
    }

    pub(super) fn peak(&self) -> f32 {
        f32::from_bits(self.latest_peak_bits.load(Ordering::Relaxed) as u32)
    }

    pub(super) fn hold_ms(&self) -> u64 {
        self.hold_ms.load(Ordering::Acquire)
    }

    pub(super) fn current_palette(&self) -> ThemePalette {
        let (theme_id, color_mode) = {
            let cfg = self.config.lock().unwrap();
            (cfg.ui_theme.clone(), cfg.ui_color_mode)
        };
        let registry = self.theme_registry.lock().unwrap();
        ThemePalette::for_registry(&registry, &theme_id, color_mode)
    }
}

pub struct VoiceCoordinator {
    shared: Arc<Shared>,
    hook_thread: Option<JoinHandle<()>>,
    ui_thread: Option<JoinHandle<()>>,
    worker_thread: Option<JoinHandle<()>>,
    asr_thread: Option<JoinHandle<()>>,
}

impl VoiceCoordinator {
    pub fn start(
        config: Arc<Mutex<GuiConfig>>,
        theme_registry: Arc<Mutex<ThemeRegistry>>,
        data_dir: PathBuf,
        sources: RimeContextSources,
        blocked_processes: Vec<String>,
    ) -> Result<Self> {
        let mut blocked = blocked_processes;
        blocked.extend(EXCLUDED_PROCESSES.map(str::to_owned));
        let (initial_enabled, initial_hold_ms) = {
            let cfg = config.lock().unwrap();
            (cfg.voice_input.enabled, cfg.voice_input.hold_ms)
        };
        let (asr_tx, asr_rx) = mpsc::sync_channel::<AsrJob>(8);
        let (worker_tx, worker_rx) = mpsc::sync_channel(WORKER_QUEUE_CAP);
        let shared = Arc::new(Shared {
            config,
            theme_registry,
            data_dir: data_dir.clone(),
            sources,
            guard: LocalPrivacyGuard::new(blocked),
            asr_tx: Mutex::new(Some(asr_tx)),
            enabled: AtomicBool::new(initial_enabled),
            hold_ms: AtomicU64::new(initial_hold_ms),
            stopped: AtomicBool::new(false),
            stop_requested_seq: AtomicU64::new(0),
            latest_peak_bits: Arc::new(AtomicU64::new(0f32.to_bits() as u64)),
            hud_state: Mutex::new(HudSnapshot::default()),
            worker_tx: Mutex::new(Some(worker_tx)),
            hud_hwnd: AtomicU64::new(0),
            hook_tid: AtomicU32::new(0),
            hook_active: AtomicBool::new(false),
        });

        let asr_data_dir = data_dir;
        let asr_thread = thread::Builder::new()
            .name("Voice ASR".into())
            .spawn(move || asr_loop(asr_data_dir, asr_rx))
            .context("start voice ASR thread")?;

        let worker_shared = Arc::clone(&shared);
        let worker_thread = thread::Builder::new()
            .name("Voice worker".into())
            .spawn(move || worker_loop(worker_shared, worker_rx))
            .context("start voice worker thread")?;

        let (hud_ready_tx, hud_ready_rx) = mpsc::sync_channel(1);
        let ui_shared = Arc::clone(&shared);
        let ui_thread = thread::Builder::new()
            .name("Voice HUD".into())
            .spawn(move || ui_hud_loop(ui_shared, hud_ready_tx))
            .context("start voice HUD thread")?;

        let hud_hwnd = match hud_ready_rx.recv() {
            Ok(Ok(hwnd_raw)) => hwnd_raw,
            Ok(Err(error)) => {
                shutdown_threads(
                    &shared,
                    None,
                    Some(ui_thread),
                    Some(worker_thread),
                    Some(asr_thread),
                );
                return Err(error);
            }
            Err(_) => {
                shutdown_threads(
                    &shared,
                    None,
                    Some(ui_thread),
                    Some(worker_thread),
                    Some(asr_thread),
                );
                return Err(anyhow!("voice HUD thread exited before initialization"));
            }
        };
        shared.hud_hwnd.store(hud_hwnd as u64, Ordering::Release);

        let (hook_ready_tx, hook_ready_rx) = mpsc::sync_channel(1);
        let hook_shared = Arc::clone(&shared);
        let hook_thread = thread::Builder::new()
            .name("Voice key hook".into())
            .spawn(move || key_hook_loop(hook_shared, hook_ready_tx))
            .context("start voice key hook thread")?;

        match hook_ready_rx.recv() {
            Ok(Ok(tid)) => {
                shared.hook_tid.store(tid, Ordering::Release);
                // Keep ASR cold until the user presses Right Alt to avoid idle RAM bloat.
                Ok(Self {
                    shared,
                    hook_thread: Some(hook_thread),
                    ui_thread: Some(ui_thread),
                    worker_thread: Some(worker_thread),
                    asr_thread: Some(asr_thread),
                })
            }
            Ok(Err(error)) => {
                shutdown_threads(
                    &shared,
                    Some(hook_thread),
                    Some(ui_thread),
                    Some(worker_thread),
                    Some(asr_thread),
                );
                Err(error)
            }
            Err(_) => {
                shutdown_threads(
                    &shared,
                    Some(hook_thread),
                    Some(ui_thread),
                    Some(worker_thread),
                    Some(asr_thread),
                );
                Err(anyhow!(
                    "voice key hook thread exited before initialization"
                ))
            }
        }
    }

    pub fn set_hold_ms(&self, hold_ms: u64) {
        self.shared.hold_ms.store(hold_ms, Ordering::Release);
    }

    pub fn set_enabled(&self, enabled: bool) {
        let prev = self.shared.enabled.swap(enabled, Ordering::AcqRel);
        if prev != enabled {
            self.shared.post_hook(WM_VOICE_SYNC_HOOK, 0, 0);
            if !enabled {
                self.shared.send_worker(WorkerMsg::UnloadEngine);
            }
        }
    }

    pub fn unload_engine(&self) {
        self.shared.send_asr(AsrJob::Unload);
    }

    pub fn reload_engine(&self) {
        // Unload stale recognizer; the fresh model warms concurrently on next Right Alt hold.
        self.shared.send_asr(AsrJob::Unload);
    }

    pub fn refresh_theme(&self) {
        let (enabled, hold_ms) = {
            let cfg = self.shared.config.lock().unwrap();
            (cfg.voice_input.enabled, cfg.voice_input.hold_ms)
        };
        self.shared.hold_ms.store(hold_ms, Ordering::Release);
        self.set_enabled(enabled);
        let raw = self.shared.hud_hwnd.load(Ordering::Acquire);
        if raw != 0 {
            let _ = unsafe {
                PostMessageW(
                    Some(HWND(raw as usize as _)),
                    WM_VOICE_THEME_REFRESH,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
        }
    }
}

fn shutdown_threads(
    shared: &Shared,
    hook_thread: Option<JoinHandle<()>>,
    ui_thread: Option<JoinHandle<()>>,
    worker_thread: Option<JoinHandle<()>>,
    asr_thread: Option<JoinHandle<()>>,
) {
    shared.stopped.store(true, Ordering::Release);
    let hook_tid = shared.hook_tid.swap(0, Ordering::AcqRel);
    if hook_tid != 0 {
        let _ = unsafe { PostThreadMessageW(hook_tid, WM_QUIT, WPARAM(0), LPARAM(0)) };
    }
    let raw = shared.hud_hwnd.swap(0, Ordering::AcqRel);
    if raw != 0 {
        let _ = unsafe {
            PostMessageW(
                Some(HWND(raw as usize as _)),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            )
        };
    }
    if let Some(tx) = shared.worker_tx.lock().unwrap().take() {
        let _ = tx.try_send(WorkerMsg::Shutdown);
    }
    if let Some(handle) = hook_thread {
        let _ = handle.join();
    }
    if let Some(handle) = ui_thread {
        let _ = handle.join();
    }
    if let Some(handle) = worker_thread {
        let _ = handle.join();
    }
    if let Some(tx) = shared.asr_tx.lock().unwrap().take() {
        let _ = tx.send(AsrJob::Shutdown);
    }
    if let Some(handle) = asr_thread {
        let _ = handle.join();
    }
    set_active_voice_hud_rect(None);
}

impl Drop for VoiceCoordinator {
    fn drop(&mut self) {
        shutdown_threads(
            &self.shared,
            self.hook_thread.take(),
            self.ui_thread.take(),
            self.worker_thread.take(),
            self.asr_thread.take(),
        );
    }
}

fn pump_sta_messages() {
    let mut msg = MSG::default();
    while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

struct WeaselDetector {
    mgr: Option<ITfInputProcessorProfileMgr>,
}

impl WeaselDetector {
    fn new() -> Self {
        Self { mgr: None }
    }

    fn ensure_mgr(&mut self) -> Option<&ITfInputProcessorProfileMgr> {
        if self.mgr.is_none() {
            self.mgr = unsafe {
                CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)
            }
            .ok();
        }
        self.mgr.as_ref()
    }

    fn is_weasel_active(
        &mut self,
        window: WindowKey,
        sources: &RimeContextSources,
        now: Instant,
    ) -> bool {
        pump_sta_messages();
        let focus_tid = gui_thread_info(window)
            .map(|g| g.hwndFocus)
            .filter(|h| !h.is_invalid())
            .map(|h| unsafe { GetWindowThreadProcessId(h, None) })
            .filter(|&tid| tid != 0)
            .unwrap_or_else(|| unsafe {
                GetWindowThreadProcessId(HWND(window.0 as usize as _), None)
            });
        let hkl = unsafe { GetKeyboardLayout(focus_tid) };
        let langid = (hkl.0 as usize & 0xFFFF) as u16;

        let mut per_window = BOOL(0);
        let _ = unsafe {
            SystemParametersInfoW(
                SPI_GETTHREADLOCALINPUTSETTINGS,
                0,
                Some((&raw mut per_window).cast()),
                Default::default(),
            )
        };

        let tsf_profile = if let Some(mgr) = self.ensure_mgr() {
            let mut profile = TF_INPUTPROCESSORPROFILE::default();
            match unsafe { mgr.GetActiveProfile(&GUID_TFCAT_TIP_KEYBOARD, &mut profile) } {
                Ok(()) => Some(profile),
                Err(_) => {
                    self.mgr = None;
                    None
                }
            }
        } else {
            None
        };
        let tsf_is_weasel = tsf_profile.is_some_and(|p| {
            p.dwProfileType == TF_PROFILETYPE_INPUTPROCESSOR && p.clsid == CLSID_WEASEL_TIP
        });

        if !per_window.as_bool() {
            return tsf_is_weasel;
        }
        if !WEASEL_LANGIDS.contains(&langid) {
            return false;
        }
        let weasel_alive = unsafe { FindWindowW(w!("WeaselIPCWindow_1.0"), None) }.is_ok()
            || !weasel_candidate_windows(rect(-32_768, -32_768, 32_768, 32_768)).is_empty();
        if !weasel_alive {
            return false;
        }
        tsf_is_weasel || sources.recent_rime_window(window, now, Duration::from_secs(300))
    }
}

fn key_input(vk: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    let scan = if vk == VK_NONAME {
        0
    } else {
        unsafe { MapVirtualKeyW(u32::from(vk.0), MAPVK_VK_TO_VSC) as u16 }
    };
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: VOICE_INJECT_TAG,
            },
        },
    }
}

fn send_alt_release_masked(vk: u16) {
    let alt_vk = VIRTUAL_KEY(vk);
    let alt_up_flags = if vk == VK_RMENU_CODE {
        KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP
    } else {
        KEYEVENTF_KEYUP
    };
    let inputs = [
        key_input(VK_NONAME, KEYBD_EVENT_FLAGS(0)),
        key_input(VK_NONAME, KEYEVENTF_KEYUP),
        key_input(alt_vk, alt_up_flags),
    ];
    unsafe {
        let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

fn inject_unicode_text(text: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_millis(150);
    while [VK_MENU, VK_CONTROL, VK_LWIN, VK_RWIN]
        .into_iter()
        .any(key_down)
    {
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(8));
    }

    let units: Vec<u16> = text.encode_utf16().collect();
    if units.is_empty() {
        return Ok(());
    }
    let mut batch = Vec::with_capacity(64);
    let chunks = units.chunks(32);
    let total_chunks = chunks.len();
    for (idx, chunk) in chunks.enumerate() {
        batch.clear();
        for &unit in chunk {
            batch.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE,
                        time: 0,
                        dwExtraInfo: VOICE_INJECT_TAG,
                    },
                },
            });
            batch.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: VOICE_INJECT_TAG,
                    },
                },
            });
        }
        let sent = unsafe { SendInput(&batch, size_of::<INPUT>() as i32) } as usize;
        ensure!(
            sent == batch.len(),
            "无法向当前输入框发送文本（{sent}/{}）",
            batch.len()
        );
        if idx + 1 < total_chunks {
            thread::sleep(Duration::from_millis(2));
        }
    }
    Ok(())
}

struct ActiveSession {
    seq: u64,
    fg_window: WindowKey,
    anchor: Option<RECT>,
    started_at: Instant,
    recorder: MicRecorder,
}

fn window_allowed(shared: &Shared, window: WindowKey, now: Instant, self_integrity: u32) -> bool {
    if window.0 == 0 || window.1 == 0 || window.1 == std::process::id() {
        return false;
    }
    if shared.sources.privacy_denied(window, now)
        || shared.sources.is_composing(window)
        || crate::translate_hud::weasel_candidate_visible()
    {
        return false;
    }
    let Ok((process, integrity)) = process_identity_for_pid(window.1) else {
        return false;
    };
    if integrity >= HIGH_INTEGRITY
        || window_access(self_integrity, integrity, false) != Access::Normal
        || shared.guard.check(&process, false) != Access::Normal
    {
        return false;
    }
    true
}

fn focus_switched_away(orig: WindowKey) -> bool {
    let cur = foreground_window();
    cur != orig && cur.0 != 0
}

impl AsrBackend for LocalAsrEngine {
    fn is_loaded(&self) -> bool {
        self.is_loaded()
    }

    fn warm(&mut self) -> Result<()> {
        self.ensure_loaded()
    }

    fn unload(&mut self) {
        LocalAsrEngine::unload(self);
    }

    fn transcribe(&mut self, samples: &[f32]) -> Result<String> {
        LocalAsrEngine::transcribe(self, samples)
    }
}

fn asr_loop(data_dir: PathBuf, rx: Receiver<AsrJob>) {
    run_asr_loop_with(rx, ASR_IDLE_UNLOAD, LocalAsrEngine::new(data_dir));
}

fn worker_loop(shared: Arc<Shared>, rx: Receiver<WorkerMsg>) {
    let _com = ComSta::enter();
    let mut detector = WeaselDetector::new();
    let self_integrity = current_process_integrity().unwrap_or(0x2000);
    let mut active: Option<ActiveSession> = None;
    let mut last_anchor: Option<(WindowKey, Option<RECT>)> = None;

    loop {
        let timeout = if active.is_some() {
            Duration::from_millis(TICK_MS as u64)
        } else {
            Duration::from_millis(250)
        };
        let msg = match rx.recv_timeout(timeout) {
            Ok(msg) => Some(msg),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        pump_sta_messages();
        if let Some(msg) = msg {
            match msg {
                WorkerMsg::Precheck { seq, fg_window } => {
                    let now = Instant::now();
                    let allowed = shared.enabled.load(Ordering::Acquire)
                        && window_allowed(&shared, fg_window, now, self_integrity)
                        && detector.is_weasel_active(fg_window, &shared.sources, now);
                    if allowed {
                        let r = gui_thread_info(fg_window).and_then(|info| {
                            let mut bounds = RECT::default();
                            unsafe { GetWindowRect(HWND(fg_window.0 as usize as _), &mut bounds) }
                                .ok()?;
                            caret_rect(info, bounds, HWND(fg_window.0 as usize as _))
                        });
                        last_anchor = Some((fg_window, r));
                    }
                    shared.post_hook(WM_VOICE_PRECHECK_RESULT, seq as usize, isize::from(allowed));
                }
                WorkerMsg::Activate { seq, vk, fg_window } => {
                    // Always release the passed-through physical Alt DOWN exactly once.
                    send_alt_release_masked(vk);
                    if shared.stopped.load(Ordering::Acquire)
                        || shared.stop_requested_seq.load(Ordering::Acquire) == seq
                    {
                        continue;
                    }
                    let anchor = last_anchor
                        .filter(|(w, _)| *w == fg_window)
                        .and_then(|(_, r)| r);
                    if !detect_voice_status(&shared.data_dir).ready {
                        shared.show_toast(
                            VoiceHudPhase::ModelMissing,
                            seq,
                            fg_window,
                            anchor,
                            MODEL_MISSING_SHOW_MS,
                        );
                        continue;
                    }
                    shared.set_peak(0.0);
                    let recorder = match MicRecorder::start(Arc::clone(&shared.latest_peak_bits)) {
                        Ok(rec) => rec,
                        Err(_) => {
                            shared.show_toast(
                                VoiceHudPhase::MicError,
                                seq,
                                fg_window,
                                anchor,
                                MIC_ERROR_SHOW_MS,
                            );
                            continue;
                        }
                    };
                    // Warm the offline ONNX recognizer concurrently while the user speaks.
                    shared.send_asr(AsrJob::Warm);
                    let now = Instant::now();
                    shared.set_hud(HudSnapshot {
                        phase: VoiceHudPhase::Listening,
                        seq,
                        target: fg_window,
                        anchor,
                        started_at: now,
                        hide_at: None,
                    });
                    active = Some(ActiveSession {
                        seq,
                        fg_window,
                        anchor,
                        started_at: now,
                        recorder,
                    });
                }
                WorkerMsg::Stop { seq, cancel } => {
                    if let Some(session) = active.take()
                        && session.seq == seq
                    {
                        finish_session(&shared, session, cancel, self_integrity);
                    }
                }
                WorkerMsg::UnloadEngine => {
                    if active.is_none() {
                        shared.send_asr(AsrJob::Unload);
                    }
                }
                WorkerMsg::Shutdown => {
                    if let Some(session) = active.take() {
                        finish_session(&shared, session, true, self_integrity);
                    }
                    break;
                }
            }
        }

        if let Some(session) = active.as_ref() {
            let now = Instant::now();
            if focus_switched_away(session.fg_window) {
                let ended = active.take().unwrap();
                finish_session(&shared, ended, true, self_integrity);
            } else if now.saturating_duration_since(session.started_at) >= MAX_HOLD_DURATION {
                let ended = active.take().unwrap();
                finish_session(&shared, ended, false, self_integrity);
            }
        }
    }
}

fn finish_session(shared: &Shared, session: ActiveSession, cancel: bool, self_integrity: u32) {
    let held = Instant::now().saturating_duration_since(session.started_at);
    let samples = session.recorder.stop();
    shared.set_peak(0.0);

    if cancel || shared.stopped.load(Ordering::Acquire) {
        drop(samples);
        shared.hide_hud(session.seq);
        return;
    }
    if !audio_has_speech(&samples) {
        drop(samples);
        if held >= Duration::from_millis(450) {
            shared.show_toast(
                VoiceHudPhase::NoSpeech,
                session.seq,
                session.fg_window,
                session.anchor,
                NO_SPEECH_SHOW_MS,
            );
        } else {
            shared.hide_hud(session.seq);
        }
        return;
    }

    shared.set_hud(HudSnapshot {
        phase: VoiceHudPhase::Transcribing,
        seq: session.seq,
        target: session.fg_window,
        anchor: session.anchor,
        started_at: Instant::now(),
        hide_at: None,
    });

    // Offload inference to the non-COM ASR thread and pump STA messages while waiting.
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    let sent = {
        if let Some(tx) = shared.asr_tx.lock().unwrap().as_ref() {
            tx.send(AsrJob::Transcribe {
                samples,
                reply: reply_tx,
            })
            .is_ok()
        } else {
            false
        }
    };
    let result = if !sent {
        Err(anyhow!("ASR worker unavailable"))
    } else {
        loop {
            match reply_rx.recv_timeout(Duration::from_millis(80)) {
                Ok(res) => break res,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    pump_sta_messages();
                    if shared.stopped.load(Ordering::Acquire) {
                        break Err(anyhow!("stopped"));
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    break Err(anyhow!("ASR worker disconnected"));
                }
            }
        }
    };

    match result {
        Ok(text) if !text.is_empty() => {
            let now = Instant::now();
            if foreground_window() != session.fg_window
                || !window_allowed(shared, session.fg_window, now, self_integrity)
            {
                shared.hide_hud(session.seq);
                return;
            }
            match inject_unicode_text(&text) {
                Ok(()) => {
                    shared
                        .sources
                        .push_voice_commit(session.fg_window, text, Instant::now());
                    shared.hide_hud(session.seq);
                }
                Err(_) => {
                    shared.show_toast(
                        VoiceHudPhase::InjectError,
                        session.seq,
                        session.fg_window,
                        session.anchor,
                        INJECT_ERROR_SHOW_MS,
                    );
                }
            }
        }
        Ok(_) => shared.hide_hud(session.seq),
        Err(_) => {
            if !detect_voice_status(&shared.data_dir).ready {
                shared.show_toast(
                    VoiceHudPhase::ModelMissing,
                    session.seq,
                    session.fg_window,
                    session.anchor,
                    MODEL_MISSING_SHOW_MS,
                );
            } else {
                shared.show_toast(
                    VoiceHudPhase::MicError,
                    session.seq,
                    session.fg_window,
                    session.anchor,
                    MIC_ERROR_SHOW_MS,
                );
            }
        }
    }
}
