use std::time::{Duration, Instant};

use crate::voice_asr::MAX_AUDIO_SECONDS;

pub const VK_LMENU_CODE: u16 = 0xA4;
pub const VK_RMENU_CODE: u16 = 0xA5;
pub const VK_ESCAPE_CODE: u16 = 0x1B;

pub const WAVEFORM_BARS: usize = 7;
const MAX_HOLD_DURATION: Duration = Duration::from_secs(MAX_AUDIO_SECONDS as u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyDisposition {
    PassThrough,
    Swallow,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HoldAction {
    None,
    Precheck { seq: u64, vk: u16, fg_hwnd: u64 },
    ArmTimer { seq: u64, delay_ms: u64 },
    CancelTimer,
    ActivateVoice { seq: u64, vk: u16, fg_hwnd: u64 },
    StopVoice { seq: u64, cancel: bool },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HoldState {
    Idle,
    Pending {
        seq: u64,
        vk: u16,
        fg_hwnd: u64,
        down_at: Instant,
        approved: bool,
    },
    Active {
        seq: u64,
        vk: u16,
        fg_hwnd: u64,
        started_at: Instant,
    },
    Cancelled {
        vk: u16,
    },
}

pub struct AltHoldMachine {
    state: HoldState,
    next_seq: u64,
}

impl Default for AltHoldMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl AltHoldMachine {
    pub fn new() -> Self {
        Self {
            state: HoldState::Idle,
            next_seq: 1,
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(self.state, HoldState::Active { .. })
    }

    pub fn on_alt_down(
        &mut self,
        vk: u16,
        fg_hwnd: u64,
        other_mods_down: bool,
        mouse_down: bool,
        now: Instant,
    ) -> (KeyDisposition, HoldAction) {
        if vk != VK_RMENU_CODE {
            return (KeyDisposition::PassThrough, HoldAction::None);
        }
        match self.state {
            HoldState::Active { vk: active_vk, .. } if vk == active_vk => {
                (KeyDisposition::Swallow, HoldAction::None)
            }
            HoldState::Pending { vk: pending_vk, .. } if vk == pending_vk => {
                (KeyDisposition::PassThrough, HoldAction::None)
            }
            HoldState::Pending { vk: pending_vk, .. } => {
                self.state = HoldState::Cancelled { vk: pending_vk };
                (KeyDisposition::PassThrough, HoldAction::CancelTimer)
            }
            HoldState::Idle => {
                if other_mods_down || mouse_down {
                    self.state = HoldState::Cancelled { vk };
                    (KeyDisposition::PassThrough, HoldAction::None)
                } else {
                    let seq = self.next_seq;
                    self.next_seq = self.next_seq.wrapping_add(1).max(1);
                    self.state = HoldState::Pending {
                        seq,
                        vk,
                        fg_hwnd,
                        down_at: now,
                        approved: false,
                    };
                    (
                        KeyDisposition::PassThrough,
                        HoldAction::Precheck { seq, vk, fg_hwnd },
                    )
                }
            }
            HoldState::Active { .. } | HoldState::Cancelled { .. } => {
                (KeyDisposition::PassThrough, HoldAction::None)
            }
        }
    }

    pub fn on_precheck_result(
        &mut self,
        seq: u64,
        allowed: bool,
        hold_ms: u64,
        now: Instant,
    ) -> HoldAction {
        let HoldState::Pending {
            seq: cur,
            vk,
            down_at,
            approved,
            ..
        } = &mut self.state
        else {
            return HoldAction::None;
        };
        if *cur != seq {
            return HoldAction::None;
        }
        if !allowed {
            let vk = *vk;
            self.state = HoldState::Cancelled { vk };
            return HoldAction::None;
        }
        *approved = true;
        let elapsed_ms = now.saturating_duration_since(*down_at).as_millis() as u64;
        HoldAction::ArmTimer {
            seq,
            delay_ms: hold_ms.saturating_sub(elapsed_ms),
        }
    }

    pub fn on_other_key_down(&mut self, vk: u16) -> (KeyDisposition, HoldAction) {
        match self.state {
            HoldState::Pending { vk: pending_vk, .. } => {
                self.state = HoldState::Cancelled { vk: pending_vk };
                (KeyDisposition::PassThrough, HoldAction::CancelTimer)
            }
            HoldState::Active { seq, .. } if vk == VK_ESCAPE_CODE => {
                self.state = HoldState::Idle;
                (
                    KeyDisposition::Swallow,
                    HoldAction::StopVoice { seq, cancel: true },
                )
            }
            _ => (KeyDisposition::PassThrough, HoldAction::None),
        }
    }

    pub fn on_hold_timer(
        &mut self,
        seq: u64,
        cur_fg_hwnd: u64,
        alt_still_down: bool,
        mouse_down: bool,
        now: Instant,
    ) -> HoldAction {
        let HoldState::Pending {
            seq: cur,
            vk,
            fg_hwnd,
            approved,
            ..
        } = self.state
        else {
            return HoldAction::None;
        };
        if cur != seq {
            return HoldAction::None;
        }
        if approved && cur_fg_hwnd == fg_hwnd && alt_still_down && !mouse_down {
            self.state = HoldState::Active {
                seq,
                vk,
                fg_hwnd,
                started_at: now,
            };
            HoldAction::ActivateVoice { seq, vk, fg_hwnd }
        } else {
            self.state = if alt_still_down {
                HoldState::Cancelled { vk }
            } else {
                HoldState::Idle
            };
            HoldAction::None
        }
    }

    pub fn on_alt_up(&mut self, vk: u16) -> (KeyDisposition, HoldAction) {
        match self.state {
            HoldState::Active {
                seq, vk: active_vk, ..
            } if vk == active_vk => {
                self.state = HoldState::Idle;
                (
                    KeyDisposition::Swallow,
                    HoldAction::StopVoice { seq, cancel: false },
                )
            }
            HoldState::Pending { vk: pending_vk, .. } if vk == pending_vk => {
                self.state = HoldState::Idle;
                (KeyDisposition::PassThrough, HoldAction::CancelTimer)
            }
            HoldState::Cancelled { vk: cancelled_vk } if vk == cancelled_vk => {
                self.state = HoldState::Idle;
                (KeyDisposition::PassThrough, HoldAction::None)
            }
            _ => (KeyDisposition::PassThrough, HoldAction::None),
        }
    }

    pub fn on_session_ended(&mut self, seq: u64) -> HoldAction {
        match self.state {
            HoldState::Active {
                seq: active_seq, ..
            } if active_seq == seq => {
                self.state = HoldState::Idle;
                HoldAction::CancelTimer
            }
            _ => HoldAction::None,
        }
    }

    pub fn active_elapsed(&self, now: Instant) -> Option<Duration> {
        match self.state {
            HoldState::Active { started_at, .. } => {
                Some(now.saturating_duration_since(started_at))
            }
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct WaveformHistory {
    bars: [f32; WAVEFORM_BARS],
    phase: f32,
}

impl Default for WaveformHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl WaveformHistory {
    pub fn new() -> Self {
        Self {
            bars: [0.14; WAVEFORM_BARS],
            phase: 0.0,
        }
    }

    pub fn update(&mut self, peak: f32, listening: bool, reduced_motion: bool) {
        const WEIGHTS: [f32; WAVEFORM_BARS] = [0.42, 0.72, 0.96, 1.0, 0.96, 0.72, 0.42];
        let clamped = peak.clamp(0.0, 1.0);
        // Boost typical speech levels (0.04..0.35) gently so bars feel responsive.
        let shaped = (clamped * 2.6).sqrt().clamp(0.0, 1.0);
        self.phase = (self.phase + 0.24) % std::f32::consts::TAU;
        for (i, bar) in self.bars.iter_mut().enumerate() {
            let base = if listening {
                let ripple = if reduced_motion {
                    0.0
                } else {
                    0.06 * (self.phase + i as f32 * 0.85).sin().abs()
                };
                (0.14 + shaped * 0.86 * WEIGHTS[i] + ripple).clamp(0.12, 1.0)
            } else if reduced_motion {
                0.22 * WEIGHTS[i] + 0.10
            } else {
                0.16 + 0.14 * (self.phase + i as f32 * 0.65).sin().abs()
            };
            let rate = if base > *bar { 0.55 } else { 0.18 };
            *bar += (base - *bar) * rate;
        }
    }

    pub fn bars(&self) -> &[f32; WAVEFORM_BARS] {
        &self.bars
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VoiceHudPhase {
    Hidden,
    Listening,
    Transcribing,
    ModelMissing,
    MicError,
    NoSpeech,
    InjectError,
}

impl VoiceHudPhase {
    pub fn label(self, elapsed: Duration) -> String {
        match self {
            Self::Hidden => String::new(),
            Self::Listening => {
                let secs = elapsed.as_secs();
                format!("聆听中 · {}:{:02}", secs / 60, secs % 60)
            }
            Self::Transcribing => "识别中…".into(),
            Self::ModelMissing => "请先在控制台安装语音模型".into(),
            Self::MicError => "无法访问麦克风".into(),
            Self::NoSpeech => "未检测到语音".into(),
            Self::InjectError => "无法向当前输入框上屏".into(),
        }
    }

    pub fn is_error(self) -> bool {
        matches!(self, Self::ModelMissing | Self::MicError | Self::InjectError)
    }
}

#[cfg(windows)]
pub(crate) fn active_voice_hud_rect() -> Option<windows::Win32::Foundation::RECT> {
    win::active_voice_hud_rect()
}

#[cfg(windows)]
pub use win::VoiceCoordinator;

#[cfg(windows)]
mod win {
    use std::{
        cell::RefCell,
        mem::size_of,
        path::PathBuf,
        sync::{
            Arc, Mutex, OnceLock,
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
            Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
            Graphics::Gdi::{
                DT_LEFT, DT_SINGLELINE, DT_VCENTER, GetDC, GdiFlush, HDC,
                MONITOR_DEFAULTTONEAREST, MonitorFromPoint, MonitorFromRect, MonitorFromWindow,
                ReleaseDC, SetBkMode, SetTextColor, TRANSPARENT,
            },
            System::{
                Com::{
                    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance,
                    CoInitializeEx, CoUninitialize,
                },
                LibraryLoader::GetModuleHandleW,
                Threading::GetCurrentThreadId,
            },
            UI::{
                HiDpi::{
                    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, GetDpiForWindow,
                    MDT_EFFECTIVE_DPI, SetThreadDpiAwarenessContext,
                },
                Input::KeyboardAndMouse::{
                    GetAsyncKeyState, GetKeyboardLayout, INPUT, INPUT_0, INPUT_KEYBOARD,
                    KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
                    KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MapVirtualKeyW, SendInput, VIRTUAL_KEY,
                    VK_CONTROL, VK_LBUTTON, VK_LMENU, VK_LWIN, VK_MBUTTON, VK_MENU, VK_NONAME,
                    VK_RBUTTON, VK_RMENU, VK_RWIN, VK_SHIFT,
                },
                TextServices::{
                    CLSID_TF_InputProcessorProfiles, GUID_TFCAT_TIP_KEYBOARD,
                    ITfInputProcessorProfileMgr, TF_INPUTPROCESSORPROFILE,
                    TF_PROFILETYPE_INPUTPROCESSOR,
                },
                WindowsAndMessaging::{
                    CREATESTRUCTW, CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow,
                    DispatchMessageW, FindWindowW, GWLP_USERDATA, GetMessageW, GetWindowLongPtrW,
                    GetWindowRect, GetWindowThreadProcessId, HHOOK, HTCLIENT, IDC_ARROW, IsWindow,
                    IsWindowVisible, KBDLLHOOKSTRUCT, KillTimer, LLKHF_INJECTED, LoadCursorW,
                    MA_NOACTIVATE, MSG, PM_NOREMOVE, PM_REMOVE, PeekMessageW, PostMessageW,
                    PostQuitMessage, PostThreadMessageW, RegisterClassW,
                    SPI_GETCLIENTAREAANIMATION, SPI_GETTHREADLOCALINPUTSETTINGS, SW_HIDE, SetTimer,
                    SetWindowLongPtrW, SetWindowsHookExW, ShowWindow, SystemParametersInfoW,
                    TranslateMessage, UnhookWindowsHookEx, UnregisterClassW, WH_KEYBOARD_LL,
                    WM_APP, WM_CLOSE, WM_CREATE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_KEYUP,
                    WM_MOUSEACTIVATE, WM_NCHITTEST, WM_QUIT, WM_SETTINGCHANGE, WM_SYSCOLORCHANGE,
                    WM_SYSKEYDOWN, WM_SYSKEYUP, WM_THEMECHANGED, WM_TIMER, WNDCLASSW,
                    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
                    WS_EX_TRANSPARENT, WS_POPUP,
                },
            },
        },
        core::{BOOL, GUID, PCWSTR, w},
    };

    use super::{
        AltHoldMachine, HoldAction, KeyDisposition, MAX_HOLD_DURATION, VK_RMENU_CODE,
        VoiceHudPhase, WAVEFORM_BARS, WaveformHistory,
    };
    use crate::{
        config::GuiConfig,
        rime_pipe::{
            EXCLUDED_PROCESSES, HIGH_INTEGRITY, RimeContextSources, WindowKey,
            current_process_integrity, foreground_window, gui_thread_info,
            process_identity_for_pid,
        },
        translate_hud::{
            CLASS as TRANSLATE_BAR_CLASS, DibSurface, FontCache, SurfaceCache, ThemePalette,
            avoid_obstacles, caret_rect, clamp_position, default_placement, draw_text,
            position_window, rect, scaled, select_font, text_width, weasel_candidate_windows,
            work_area,
        },
        theme::ThemeRegistry,
        voice_asr::{LocalAsrEngine, MicRecorder, audio_has_speech, detect_voice_status},
    };

    const VOICE_HUD_CLASS: PCWSTR = w!("TyperiaryVoiceHud");
    const VOICE_INJECT_TAG: usize = 0x5459_5643;
    const CLSID_WEASEL_TIP: GUID = GUID::from_u128(0xa3f4cded_b1e9_41ee_9ca6_7b4d0de6cb0a);
    const WEASEL_LANGIDS: [u16; 5] = [0x0804, 0x0404, 0x0C04, 0x1004, 0x1404];

    const TIMER_HOLD: usize = 1;
    const TIMER_TICK: usize = 2;
    const TIMER_TOAST: usize = 3;
    const TICK_MS: u32 = 33;
    const WORKER_QUEUE_CAP: usize = 64;

    const WM_VOICE_PRECHECK_RESULT: u32 = WM_APP + 10;
    const WM_VOICE_HUD_STATE: u32 = WM_APP + 11;
    const WM_VOICE_THEME_REFRESH: u32 = WM_APP + 12;
    const WM_VOICE_SYNC_HOOK: u32 = WM_APP + 13;
    const WM_VOICE_ARM_HOLD: u32 = WM_APP + 14;
    const WM_VOICE_CANCEL_HOLD: u32 = WM_APP + 15;
    const WM_VOICE_HOLD_FIRED: u32 = WM_APP + 16;
    const WM_VOICE_SESSION_ENDED: u32 = WM_APP + 17;

    const HUD_HEIGHT_DIP: i32 = 38;
    const HUD_MIN_WIDTH_DIP: i32 = 184;
    const HUD_MAX_WIDTH_DIP: i32 = 300;
    const POD_MARGIN_DIP: i32 = 4;
    const POD_PAD_DIP: i32 = 3;
    const BADGE_SIZE_DIP: i32 = 24;
    const BAR_WIDTH_DIP: f32 = 2.5;
    const BAR_GAP_DIP: f32 = 3.0;
    const BAR_MIN_H_DIP: f32 = 4.0;
    const BAR_MAX_H_DIP: f32 = 18.0;
    const POD_TEXT_GAP_DIP: i32 = 10;
    const RIGHT_PAD_DIP: i32 = 14;
    const MODEL_MISSING_SHOW_MS: u64 = 2200;
    const MIC_ERROR_SHOW_MS: u64 = 2000;
    const NO_SPEECH_SHOW_MS: u64 = 1100;
    const INJECT_ERROR_SHOW_MS: u64 = 1800;

    static ACTIVE_VOICE_HUD_RECT: OnceLock<Mutex<Option<RECT>>> = OnceLock::new();

    pub(crate) fn active_voice_hud_rect() -> Option<RECT> {
        *ACTIVE_VOICE_HUD_RECT
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap()
    }

    fn set_active_voice_hud_rect(bounds: Option<RECT>) {
        *ACTIVE_VOICE_HUD_RECT
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap() = bounds;
    }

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

    struct Shared {
        config: Arc<Mutex<GuiConfig>>,
        theme_registry: Arc<Mutex<ThemeRegistry>>,
        data_dir: PathBuf,
        sources: RimeContextSources,
        guard: LocalPrivacyGuard,
        asr_tx: Mutex<Option<SyncSender<AsrJob>>>,
        enabled: AtomicBool,
        hold_ms: AtomicU64,
        stopped: AtomicBool,
        stop_requested_seq: AtomicU64,
        latest_peak_bits: Arc<AtomicU64>,
        hud_state: Mutex<HudSnapshot>,
        worker_tx: Mutex<Option<SyncSender<WorkerMsg>>>,
        hud_hwnd: AtomicU64,
        hook_tid: AtomicU32,
        hook_active: AtomicBool,
    }

    enum AsrJob {
        Warm,
        Unload,
        Transcribe {
            samples: zeroize::Zeroizing<Vec<f32>>,
            reply: SyncSender<Result<String>>,
        },
        Shutdown,
    }

    #[derive(Clone, Debug)]
    struct HudSnapshot {
        phase: VoiceHudPhase,
        seq: u64,
        target: WindowKey,
        anchor: Option<RECT>,
        started_at: Instant,
        hide_at: Option<Instant>,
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

    enum WorkerMsg {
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
        WarmEngine,
        UnloadEngine,
        Shutdown,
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

            let asr_data_dir = data_dir.clone();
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
                    shutdown_threads(&shared, None, Some(ui_thread), Some(worker_thread), Some(asr_thread));
                    return Err(error);
                }
                Err(_) => {
                    shutdown_threads(&shared, None, Some(ui_thread), Some(worker_thread), Some(asr_thread));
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
                    if initial_enabled && detect_voice_status(&data_dir).ready {
                        shared.send_asr(AsrJob::Warm);
                    }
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
                    Err(anyhow!("voice key hook thread exited before initialization"))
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
                if enabled {
                    self.shared.send_worker(WorkerMsg::WarmEngine);
                } else {
                    self.shared.send_worker(WorkerMsg::UnloadEngine);
                }
            }
        }

        pub fn unload_engine(&self) {
            self.shared.send_asr(AsrJob::Unload);
        }

        pub fn reload_engine(&self) {
            if self.shared.enabled.load(Ordering::Acquire) {
                self.shared.send_worker(WorkerMsg::WarmEngine);
            }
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

    impl Shared {
        fn send_worker(&self, msg: WorkerMsg) {
            if let Some(tx) = self.worker_tx.lock().unwrap().as_ref() {
                let _ = tx.try_send(msg);
            }
        }

        fn send_asr(&self, job: AsrJob) {
            if let Some(tx) = self.asr_tx.lock().unwrap().as_ref() {
                let _ = tx.try_send(job);
            }
        }

        fn post_hud(&self, msg: u32, wp: usize, lp: isize) {
            let raw = self.hud_hwnd.load(Ordering::Acquire);
            if raw != 0 {
                let _ = unsafe {
                    PostMessageW(Some(HWND(raw as usize as _)), msg, WPARAM(wp), LPARAM(lp))
                };
            }
        }

        fn post_hook(&self, msg: u32, wp: usize, lp: isize) {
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

        fn peak(&self) -> f32 {
            f32::from_bits(self.latest_peak_bits.load(Ordering::Relaxed) as u32)
        }

        fn hold_ms(&self) -> u64 {
            self.hold_ms.load(Ordering::Acquire)
        }

        fn current_palette(&self) -> ThemePalette {
            let (theme_id, color_mode) = {
                let cfg = self.config.lock().unwrap();
                (cfg.ui_theme.clone(), cfg.ui_color_mode)
            };
            let registry = self.theme_registry.lock().unwrap();
            ThemePalette::for_registry(&registry, &theme_id, color_mode)
        }
    }

    struct HookContext {
        shared: Arc<Shared>,
        machine: AltHoldMachine,
        pending_seq: u64,
        hook: Option<HHOOK>,
    }

    thread_local! {
        static HOOK_CTX: RefCell<Option<*mut HookContext>> = const { RefCell::new(None) };
    }

    fn sync_hook_install(ctx: &mut HookContext) {
        let should_install =
            ctx.shared.enabled.load(Ordering::Acquire) && !ctx.shared.stopped.load(Ordering::Acquire);
        if should_install && ctx.hook.is_none() {
            if let Ok(hook) = unsafe {
                SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), None, 0)
            } {
                ctx.hook = Some(hook);
            }
        } else if !should_install
            && !ctx.machine.is_active()
            && let Some(hook) = ctx.hook.take()
        {
            let _ = unsafe { UnhookWindowsHookEx(hook) };
        }
    }

    fn key_down(vk: VIRTUAL_KEY) -> bool {
        unsafe { GetAsyncKeyState(i32::from(vk.0)) < 0 }
    }

    fn other_modifiers_down() -> bool {
        key_down(VK_CONTROL)
            || key_down(VK_SHIFT)
            || key_down(VK_LWIN)
            || key_down(VK_RWIN)
            || key_down(VK_LMENU)
    }

    fn any_mouse_button_down() -> bool {
        key_down(VK_LBUTTON) || key_down(VK_RBUTTON) || key_down(VK_MBUTTON)
    }

    fn dispatch_hold_action(ctx: &mut HookContext, action: HoldAction) {
        ctx.shared
            .hook_active
            .store(ctx.machine.is_active(), Ordering::Release);
        match action {
            HoldAction::None => {}
            HoldAction::Precheck {
                seq,
                vk: _,
                fg_hwnd,
            } => {
                let mut pid = 0u32;
                if fg_hwnd != 0 {
                    unsafe {
                        GetWindowThreadProcessId(HWND(fg_hwnd as usize as _), Some(&mut pid));
                    }
                }
                ctx.shared.send_worker(WorkerMsg::Precheck {
                    seq,
                    fg_window: (fg_hwnd, pid),
                });
            }
            HoldAction::ArmTimer { seq, delay_ms } => {
                ctx.pending_seq = seq;
                ctx.shared
                    .post_hud(WM_VOICE_ARM_HOLD, seq as usize, delay_ms.max(1) as isize);
            }
            HoldAction::CancelTimer => {
                ctx.shared.post_hud(WM_VOICE_CANCEL_HOLD, 0, 0);
            }
            HoldAction::ActivateVoice { seq, vk, fg_hwnd } => {
                ctx.shared.post_hud(WM_VOICE_CANCEL_HOLD, 0, 0);
                let mut pid = 0u32;
                if fg_hwnd != 0 {
                    unsafe {
                        GetWindowThreadProcessId(HWND(fg_hwnd as usize as _), Some(&mut pid));
                    }
                }
                ctx.shared.send_worker(WorkerMsg::Activate {
                    seq,
                    vk,
                    fg_window: (fg_hwnd, pid),
                });
            }
            HoldAction::StopVoice { seq, cancel } => {
                ctx.shared.post_hud(WM_VOICE_CANCEL_HOLD, 0, 0);
                ctx.shared.stop_requested_seq.store(seq, Ordering::Release);
                ctx.shared.send_worker(WorkerMsg::Stop { seq, cancel });
                sync_hook_install(ctx);
            }
        }
    }

    unsafe extern "system" fn low_level_keyboard_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code >= 0 && lparam.0 != 0 {
            let kbd = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            if (kbd.flags.0 & LLKHF_INJECTED.0) == 0 && kbd.dwExtraInfo != VOICE_INJECT_TAG {
                let vk = kbd.vkCode as u16;
                let msg = wparam.0 as u32;
                let is_down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
                let is_up = matches!(msg, WM_KEYUP | WM_SYSKEYUP);
                let is_alt = vk == VK_RMENU_CODE;
                let swallow = HOOK_CTX.with(|slot| {
                    let Some(ptr) = *slot.borrow() else {
                        return false;
                    };
                    let ctx = unsafe { &mut *ptr };
                    if !is_alt && !ctx.shared.hook_active.load(Ordering::Relaxed) {
                        // Fast path: skip all state work on normal typing keys when idle.
                        if is_down {
                            let (_, action) = ctx.machine.on_other_key_down(vk);
                            dispatch_hold_action(ctx, action);
                        }
                        return false;
                    }
                    if !ctx.shared.enabled.load(Ordering::Acquire) {
                        if ctx.machine.is_active() && is_alt && is_up {
                            let (disp, action) = ctx.machine.on_alt_up(vk);
                            dispatch_hold_action(ctx, action);
                            return disp == KeyDisposition::Swallow;
                        }
                        return false;
                    }
                    let (disp, action) = if is_alt {
                        if is_down {
                            let fg = foreground_window().0;
                            ctx.machine.on_alt_down(
                                vk,
                                fg,
                                other_modifiers_down(),
                                any_mouse_button_down(),
                                Instant::now(),
                            )
                        } else if is_up {
                            ctx.machine.on_alt_up(vk)
                        } else {
                            (KeyDisposition::PassThrough, HoldAction::None)
                        }
                    } else if is_down {
                        ctx.machine.on_other_key_down(vk)
                    } else {
                        (KeyDisposition::PassThrough, HoldAction::None)
                    };
                    dispatch_hold_action(ctx, action);
                    disp == KeyDisposition::Swallow
                });
                if swallow {
                    return LRESULT(1);
                }
            }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    fn key_hook_loop(shared: Arc<Shared>, ready: SyncSender<Result<u32>>) {
        // Force creation of the thread message queue before reporting readiness.
        let mut msg = MSG::default();
        unsafe {
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        }
        let tid = unsafe { GetCurrentThreadId() };
        let mut ctx = Box::new(HookContext {
            shared: Arc::clone(&shared),
            machine: AltHoldMachine::new(),
            pending_seq: 0,
            hook: None,
        });
        HOOK_CTX.with(|slot| {
            *slot.borrow_mut() = Some(&mut *ctx as *mut HookContext);
        });
        let _clear_tls = ClearHookTls;
        sync_hook_install(&mut ctx);

        if ready.send(Ok(tid)).is_ok() {
            unsafe {
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    match msg.message {
                        WM_VOICE_SYNC_HOOK => {
                            sync_hook_install(&mut ctx);
                        }
                        WM_VOICE_PRECHECK_RESULT => {
                            let seq = msg.wParam.0 as u64;
                            let allowed = msg.lParam.0 != 0;
                            let hold_ms = ctx.shared.hold_ms();
                            let action = ctx.machine.on_precheck_result(
                                seq,
                                allowed,
                                hold_ms,
                                Instant::now(),
                            );
                            dispatch_hold_action(&mut ctx, action);
                        }
                        WM_VOICE_HOLD_FIRED => {
                            let seq = msg.wParam.0 as u64;
                            if seq == ctx.pending_seq {
                                let cur_fg = foreground_window().0;
                                let alt_down = key_down(VK_RMENU);
                                let action = ctx.machine.on_hold_timer(
                                    seq,
                                    cur_fg,
                                    alt_down,
                                    any_mouse_button_down() || other_modifiers_down(),
                                    Instant::now(),
                                );
                                dispatch_hold_action(&mut ctx, action);
                            }
                        }
                        WM_VOICE_SESSION_ENDED => {
                            let seq = msg.wParam.0 as u64;
                            let action = ctx.machine.on_session_ended(seq);
                            dispatch_hold_action(&mut ctx, action);
                            sync_hook_install(&mut ctx);
                        }
                        _ => {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                }
            }
        }
        if let Some(hook) = ctx.hook.take() {
            let _ = unsafe { UnhookWindowsHookEx(hook) };
        }
        ctx.shared.hook_active.store(false, Ordering::Release);
    }

    struct HudUiState {
        shared: Arc<Shared>,
        palette: ThemePalette,
        surface_cache: SurfaceCache,
        font_cache: FontCache,
        waveform: WaveformHistory,
        last_rect: Option<RECT>,
        last_dpi: u32,
        last_seq: u64,
        last_phase: VoiceHudPhase,
        tick_timer_on: bool,
        toast_timer_on: bool,
        reduced_motion: bool,
        pending_hold_seq: u64,
    }

    fn system_reduced_motion() -> bool {
        let mut animation = BOOL(1);
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                Some((&raw mut animation).cast()),
                Default::default(),
            )
        }
        .is_ok();
        ok && !animation.as_bool()
    }

    fn ui_hud_loop(shared: Arc<Shared>, ready: SyncSender<Result<usize>>) {
        let _ = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let run = || -> Result<()> {
            let instance = HINSTANCE(unsafe { GetModuleHandleW(PCWSTR::null())? }.0);
            let class = WNDCLASSW {
                lpfnWndProc: Some(voice_hud_proc),
                hInstance: instance,
                lpszClassName: VOICE_HUD_CLASS,
                hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
                ..Default::default()
            };
            if unsafe { RegisterClassW(&class) } == 0 {
                return Err(windows::core::Error::from_thread())
                    .context("无法注册语音输入浮窗类");
            }
            let _unregister = UnregisterOnDrop {
                name: VOICE_HUD_CLASS,
                instance,
            };

            let palette = shared.current_palette();
            let mut ui = Box::new(HudUiState {
                shared: Arc::clone(&shared),
                palette,
                surface_cache: SurfaceCache::default(),
                font_cache: FontCache::default(),
                waveform: WaveformHistory::new(),
                last_rect: None,
                last_dpi: 96,
                last_seq: 0,
                last_phase: VoiceHudPhase::Hidden,
                tick_timer_on: false,
                toast_timer_on: false,
                reduced_motion: system_reduced_motion(),
                pending_hold_seq: 0,
            });

            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_TOPMOST
                        | WS_EX_TOOLWINDOW
                        | WS_EX_NOACTIVATE
                        | WS_EX_LAYERED
                        | WS_EX_TRANSPARENT,
                    VOICE_HUD_CLASS,
                    w!("语音输入"),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    None,
                    None,
                    Some(instance),
                    Some((&mut *ui as *mut HudUiState).cast()),
                )
            }
            .context("无法创建语音输入浮窗")?;
            let _destroy = DestroyOnDrop(hwnd);

            if ready.send(Ok(hwnd.0 as usize)).is_ok() {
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

    struct UnregisterOnDrop {
        name: PCWSTR,
        instance: HINSTANCE,
    }
    impl Drop for UnregisterOnDrop {
        fn drop(&mut self) {
            let _ = unsafe { UnregisterClassW(self.name, Some(self.instance)) };
        }
    }
    struct DestroyOnDrop(HWND);
    impl Drop for DestroyOnDrop {
        fn drop(&mut self) {
            if unsafe { IsWindow(Some(self.0)) }.as_bool() {
                let _ = unsafe { DestroyWindow(self.0) };
            }
        }
    }
    struct ClearHookTls;
    impl Drop for ClearHookTls {
        fn drop(&mut self) {
            HOOK_CTX.with(|slot| {
                *slot.borrow_mut() = None;
            });
        }
    }

    fn sync_hud_timers(hwnd: HWND, ui: &mut HudUiState, snapshot: &HudSnapshot) {
        let want_tick = matches!(
            snapshot.phase,
            VoiceHudPhase::Listening | VoiceHudPhase::Transcribing
        );
        if want_tick && !ui.tick_timer_on {
            if unsafe { SetTimer(Some(hwnd), TIMER_TICK, TICK_MS, None) } != 0 {
                ui.tick_timer_on = true;
            }
        } else if !want_tick && ui.tick_timer_on {
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_TICK) };
            ui.tick_timer_on = false;
        }
        if !want_tick && let Some(hide_at) = snapshot.hide_at {
            let ms = hide_at
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(16, u32::MAX as u128) as u32;
            if unsafe { SetTimer(Some(hwnd), TIMER_TOAST, ms, None) } != 0 {
                ui.toast_timer_on = true;
            }
        } else if ui.toast_timer_on {
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_TOAST) };
            ui.toast_timer_on = false;
        }
    }

    unsafe extern "system" fn voice_hud_proc(
        hwnd: HWND,
        msg: u32,
        wp: WPARAM,
        lp: LPARAM,
    ) -> LRESULT {
        if msg == WM_CREATE {
            let create = unsafe { &*(lp.0 as *const CREATESTRUCTW) };
            unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize) };
            return LRESULT(0);
        }
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut HudUiState };
        let Some(ui) = (unsafe { ptr.as_mut() }) else {
            return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
        };
        match msg {
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_NCHITTEST => LRESULT(HTCLIENT as isize),
            WM_ERASEBKGND => LRESULT(1),
            WM_VOICE_THEME_REFRESH
            | WM_SETTINGCHANGE
            | WM_SYSCOLORCHANGE
            | WM_THEMECHANGED => {
                // Uses in-memory ThemeRegistry; never hits disk on system broadcasts.
                ui.palette = ui.shared.current_palette();
                ui.reduced_motion = system_reduced_motion();
                if ui.last_phase != VoiceHudPhase::Hidden {
                    update_voice_hud(hwnd, ui);
                }
                LRESULT(0)
            }
            WM_VOICE_ARM_HOLD => {
                ui.pending_hold_seq = wp.0 as u64;
                let delay_ms = (lp.0 as u64).max(1) as u32;
                let _ = unsafe { KillTimer(Some(hwnd), TIMER_HOLD) };
                let _ = unsafe { SetTimer(Some(hwnd), TIMER_HOLD, delay_ms, None) };
                LRESULT(0)
            }
            WM_VOICE_CANCEL_HOLD => {
                let _ = unsafe { KillTimer(Some(hwnd), TIMER_HOLD) };
                LRESULT(0)
            }
            WM_VOICE_HUD_STATE => {
                let snapshot = ui.shared.hud_state.lock().unwrap().clone();
                if !matches!(
                    snapshot.phase,
                    VoiceHudPhase::Listening | VoiceHudPhase::Transcribing
                ) && snapshot.seq != 0
                {
                    ui.shared
                        .post_hook(WM_VOICE_SESSION_ENDED, snapshot.seq as usize, 0);
                }
                sync_hud_timers(hwnd, ui, &snapshot);
                update_voice_hud(hwnd, ui);
                LRESULT(0)
            }
            WM_TIMER if wp.0 == TIMER_HOLD => {
                let _ = unsafe { KillTimer(Some(hwnd), TIMER_HOLD) };
                ui.shared
                    .post_hook(WM_VOICE_HOLD_FIRED, ui.pending_hold_seq as usize, 0);
                LRESULT(0)
            }
            WM_TIMER if wp.0 == TIMER_TOAST => {
                let _ = unsafe { KillTimer(Some(hwnd), TIMER_TOAST) };
                ui.toast_timer_on = false;
                let mut guard = ui.shared.hud_state.lock().unwrap();
                if guard.hide_at.is_some_and(|at| Instant::now() >= at) {
                    guard.phase = VoiceHudPhase::Hidden;
                    guard.hide_at = None;
                }
                let snapshot = guard.clone();
                drop(guard);
                sync_hud_timers(hwnd, ui, &snapshot);
                update_voice_hud(hwnd, ui);
                LRESULT(0)
            }
            WM_TIMER if wp.0 == TIMER_TICK => {
                let snapshot = {
                    let mut guard = ui.shared.hud_state.lock().unwrap();
                    if guard.hide_at.is_some_and(|at| Instant::now() >= at) {
                        guard.phase = VoiceHudPhase::Hidden;
                        guard.hide_at = None;
                    }
                    guard.clone()
                };
                sync_hud_timers(hwnd, ui, &snapshot);
                update_voice_hud(hwnd, ui);
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = unsafe { DestroyWindow(hwnd) };
                LRESULT(0)
            }
            WM_DESTROY => {
                let _ = unsafe { KillTimer(Some(hwnd), TIMER_HOLD) };
                let _ = unsafe { KillTimer(Some(hwnd), TIMER_TICK) };
                let _ = unsafe { KillTimer(Some(hwnd), TIMER_TOAST) };
                ui.tick_timer_on = false;
                ui.toast_timer_on = false;
                ui.surface_cache.clear();
                set_active_voice_hud_rect(None);
                unsafe { PostQuitMessage(0) };
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        }
    }

    fn update_voice_hud(hwnd: HWND, ui: &mut HudUiState) {
        let snapshot = ui.shared.hud_state.lock().unwrap().clone();
        if snapshot.phase == VoiceHudPhase::Hidden {
            if ui.last_rect.take().is_some() {
                set_active_voice_hud_rect(None);
                let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
            }
            ui.last_phase = VoiceHudPhase::Hidden;
            return;
        }
        let now = Instant::now();
        let listening = snapshot.phase == VoiceHudPhase::Listening;
        if snapshot.seq != ui.last_seq {
            ui.waveform = WaveformHistory::new();
            ui.last_seq = snapshot.seq;
        }
        ui.waveform
            .update(ui.shared.peak(), listening, ui.reduced_motion);
        let label = snapshot
            .phase
            .label(now.saturating_duration_since(snapshot.started_at));
        let (bounds, dpi) = place_voice_hud(hwnd, &snapshot, &label, Some(&mut ui.font_cache));
        let screen = unsafe { GetDC(None) };
        if screen.is_invalid() {
            return;
        }
        let w = (bounds.right - bounds.left).max(1);
        let h = (bounds.bottom - bounds.top).max(1);
        if let Some(surface) = ui.surface_cache.acquire(screen, w, h, dpi) {
            paint_voice_hud_cached(
                surface,
                snapshot.phase,
                &label,
                ui.waveform.bars(),
                dpi,
                ui.palette,
                Some(&mut ui.font_cache),
            );
            let _ = unsafe { GdiFlush() };
            surface.commit_layered(
                hwnd,
                POINT {
                    x: bounds.left,
                    y: bounds.top,
                },
            );
        }
        unsafe { ReleaseDC(None, screen) };
        let show = ui.last_rect.is_none();
        let moved = ui.last_rect != Some(bounds);
        if show || moved || ui.last_dpi != dpi {
            if position_window(hwnd, bounds, None, show).is_ok() {
                ui.last_rect = Some(bounds);
                ui.last_dpi = dpi;
                set_active_voice_hud_rect(Some(bounds));
            }
        } else {
            set_active_voice_hud_rect(Some(bounds));
        }
        ui.last_phase = snapshot.phase;
    }

    fn measure_voice_hud(
        dc: HDC,
        label: &str,
        dpi: u32,
        font_cache: Option<&mut FontCache>,
    ) -> (i32, i32) {
        let px = |v: i32| scaled(v, dpi);
        let _font = select_font(dc, 13, dpi, font_cache);
        let bars_w = ((WAVEFORM_BARS as f32) * BAR_WIDTH_DIP
            + (WAVEFORM_BARS.saturating_sub(1) as f32) * BAR_GAP_DIP)
            * (dpi as f32 / 96.0);
        let pod_w = px(POD_PAD_DIP) * 2
            + px(BADGE_SIZE_DIP)
            + px(6)
            + bars_w.ceil() as i32
            + px(4);
        let width = px(POD_MARGIN_DIP)
            + pod_w
            + px(POD_TEXT_GAP_DIP)
            + text_width(dc, label)
            + px(RIGHT_PAD_DIP);
        (
            width.clamp(px(HUD_MIN_WIDTH_DIP), px(HUD_MAX_WIDTH_DIP)),
            px(HUD_HEIGHT_DIP),
        )
    }

    fn place_voice_hud(
        hwnd: HWND,
        snapshot: &HudSnapshot,
        label: &str,
        font_cache: Option<&mut FontCache>,
    ) -> (RECT, u32) {
        let target_hwnd = HWND(snapshot.target.0 as usize as _);
        let mut target_rect = RECT::default();
        let has_target = unsafe { GetWindowRect(target_hwnd, &mut target_rect) }.is_ok();
        let caret = if has_target {
            gui_thread_info(snapshot.target)
                .and_then(|info| caret_rect(info, target_rect, target_hwnd))
        } else {
            None
        };
        let input = caret.or(snapshot.anchor);
        let monitor = unsafe {
            if let Some(r) = input {
                MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST)
            } else if has_target {
                MonitorFromRect(&target_rect, MONITOR_DEFAULTTONEAREST)
            } else {
                MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTONEAREST)
            }
        };
        let work = work_area(monitor).unwrap_or(rect(0, 0, 1920, 1080));
        let (mut dpi, mut dpi_y) = (96u32, 96u32);
        unsafe {
            if MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) == monitor {
                dpi = GetDpiForWindow(hwnd).max(96);
            } else {
                let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
            }
        }
        let dc = unsafe { GetDC(Some(hwnd)) };
        let size = if !dc.is_invalid() {
            let measured = measure_voice_hud(dc, label, dpi, font_cache);
            unsafe { ReleaseDC(Some(hwnd), dc) };
            measured
        } else {
            (scaled(HUD_MIN_WIDTH_DIP, dpi), scaled(HUD_HEIGHT_DIP, dpi))
        };
        let base_target = if has_target { target_rect } else { work };
        let gap = scaled(8, dpi);
        let bar = default_placement(base_target, input, work, size, gap, scaled(110, dpi));
        let mut obstacles: Vec<RECT> = weasel_candidate_windows(work)
            .into_iter()
            .map(|w| w.rect)
            .collect();
        if let Some(translate_rect) = visible_translate_bar_rect(work) {
            obstacles.push(translate_rect);
        }
        let placed = if obstacles.is_empty() {
            clamp_position((bar.left, bar.top), size, work)
        } else {
            avoid_obstacles(bar, &obstacles, input, work, gap)
        };
        (placed, dpi)
    }

    #[cfg(test)]
    pub(crate) fn paint_voice_hud(
        surface: &mut DibSurface,
        phase: VoiceHudPhase,
        label: &str,
        bars: &[f32; WAVEFORM_BARS],
        dpi: u32,
        palette: ThemePalette,
    ) {
        paint_voice_hud_cached(surface, phase, label, bars, dpi, palette, None);
    }

    fn paint_voice_hud_cached(
        surface: &mut DibSurface,
        phase: VoiceHudPhase,
        label: &str,
        bars: &[f32; WAVEFORM_BARS],
        dpi: u32,
        palette: ThemePalette,
        font_cache: Option<&mut FontCache>,
    ) {
        let w = surface.width;
        let h = surface.height;
        let full = rect(0, 0, w, h);
        let px = |v: i32| scaled(v, dpi);
        let scale_f = dpi as f32 / 96.0;

        surface.fill_rect(full, palette.surface);

        let pod_margin = px(POD_MARGIN_DIP);
        let pod_pad = px(POD_PAD_DIP);
        let badge_d = px(BADGE_SIZE_DIP);
        let bar_w = BAR_WIDTH_DIP * scale_f;
        let bar_gap = BAR_GAP_DIP * scale_f;
        let bars_total_w =
            WAVEFORM_BARS as f32 * bar_w + (WAVEFORM_BARS.saturating_sub(1) as f32) * bar_gap;
        let pod_left = pod_margin;
        let pod_top = pod_margin;
        let pod_bottom = (h - pod_margin).max(pod_top + badge_d);
        let pod_right = pod_left + pod_pad * 2 + badge_d + px(6) + bars_total_w.ceil() as i32 + px(4);
        let pod_rect = rect(pod_left, pod_top, pod_right.min(w - pod_margin), pod_bottom);
        let pod_r = (pod_rect.bottom - pod_rect.top) as f32 / 2.0;
        let pod_stroke = palette.high_contrast.then_some(palette.border);
        surface.aa_round_rect(pod_rect, pod_r, Some(palette.pod_bg), pod_stroke);

        let badge_cx = (pod_left + pod_pad) as f32 + badge_d as f32 / 2.0;
        let badge_cy = (pod_top + pod_bottom) as f32 / 2.0;
        let (badge_bg, badge_fg) = if phase == VoiceHudPhase::Listening {
            (palette.accent, palette.on_accent)
        } else if phase.is_error() {
            (
                palette.status_error,
                crate::translate_hud::readable_text(COLORREF(0x00FF_FFFF), palette.status_error),
            )
        } else {
            (
                palette.status_loading,
                crate::translate_hud::readable_text(COLORREF(0x00FF_FFFF), palette.status_loading),
            )
        };
        surface.aa_circle((badge_cx, badge_cy), badge_d as f32 / 2.0, badge_bg, 1.0);
        paint_mic_icon(surface, badge_cx, badge_cy, badge_d as f32, badge_fg);

        let bars_start_x = (pod_left + pod_pad + badge_d + px(6)) as f32;
        let bar_color = if phase == VoiceHudPhase::Listening && !palette.high_contrast {
            palette.accent
        } else if phase.is_error() && !palette.high_contrast {
            palette.status_error
        } else {
            palette.pod_btn_fg
        };
        let min_h = BAR_MIN_H_DIP * scale_f;
        let max_h = (BAR_MAX_H_DIP * scale_f).min((pod_bottom - pod_top - px(4)).max(1) as f32);
        for (i, &level) in bars.iter().enumerate() {
            let level = if phase.is_error() || phase == VoiceHudPhase::NoSpeech {
                0.15
            } else {
                level.clamp(0.0, 1.0)
            };
            let bh = min_h + (max_h - min_h) * level;
            let bx = bars_start_x + i as f32 * (bar_w + bar_gap);
            let bar_rect = rect(
                bx.round() as i32,
                (badge_cy - bh / 2.0).round() as i32,
                (bx + bar_w).round() as i32,
                (badge_cy + bh / 2.0).round() as i32,
            );
            surface.aa_round_rect(bar_rect, bar_w / 2.0, Some(bar_color), None);
        }

        let text_left = pod_rect.right + px(POD_TEXT_GAP_DIP);
        let text_right = (w - px(RIGHT_PAD_DIP)).max(text_left);
        if text_right > text_left && !label.is_empty() {
            let _font = select_font(surface.dc, 13, dpi, font_cache);
            unsafe {
                let _ = SetBkMode(surface.dc, TRANSPARENT);
                let _ = SetTextColor(surface.dc, palette.text_primary);
            }
            let mut text_area = rect(text_left, 0, text_right, h);
            draw_text(
                surface.dc,
                label,
                &mut text_area,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER,
            );
        }

        let radius = h as f32 / 2.0;
        let border_w = 1.25 * scale_f.max(1.0);
        surface.apply_capsule_mask(full, radius, border_w, palette.border);
    }

    fn paint_mic_icon(
        surface: &mut DibSurface,
        cx: f32,
        cy: f32,
        size: f32,
        color: COLORREF,
    ) {
        let s = size / 24.0;
        let pt = |x: f32, y: f32| (cx + (x - 12.0) * s, cy + (y - 12.0) * s);
        let cap = rect(
            (cx - 2.6 * s).round() as i32,
            (cy - 6.8 * s).round() as i32,
            (cx + 2.6 * s).round() as i32,
            (cy + 1.2 * s).round() as i32,
        );
        surface.aa_round_rect(cap, 2.6 * s, Some(color), None);
        let stroke = (1.55 * s).max(1.1);
        let cradle_cy = cy - 0.8 * s;
        let r = 4.8 * s;
        let steps = 8usize;
        let mut prev = (cx + r, cradle_cy);
        for i in 1..=steps {
            let angle = std::f32::consts::PI * (i as f32 / steps as f32);
            let next = (cx + r * angle.cos(), cradle_cy + r * angle.sin());
            surface.aa_segment(prev, next, stroke, color);
            prev = next;
        }
        surface.aa_segment(pt(12.0, 16.0), pt(12.0, 18.8), stroke, color);
        surface.aa_segment(pt(9.0, 18.8), pt(15.0, 18.8), stroke, color);
    }

    fn visible_translate_bar_rect(work: RECT) -> Option<RECT> {
        let hwnd = unsafe { FindWindowW(TRANSLATE_BAR_CLASS, None) }.ok()?;
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return None;
        }
        let mut r = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut r) }.ok()?;
        (r.right > r.left
            && r.bottom > r.top
            && r.left < work.right
            && r.right > work.left
            && r.top < work.bottom
            && r.bottom > work.top)
            .then_some(r)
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
            ensure!(sent == batch.len(), "无法向当前输入框发送文本（{sent}/{}）", batch.len());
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

    fn window_allowed(
        shared: &Shared,
        window: WindowKey,
        now: Instant,
        self_integrity: u32,
    ) -> bool {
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

    fn asr_loop(data_dir: PathBuf, rx: Receiver<AsrJob>) {
        let mut engine = LocalAsrEngine::new(data_dir);
        while let Ok(job) = rx.recv() {
            match job {
                AsrJob::Warm => {
                    let _ = engine.ensure_loaded();
                }
                AsrJob::Unload => {
                    engine.unload();
                }
                AsrJob::Transcribe { samples, reply } => {
                    let result = engine.transcribe(&samples);
                    drop(samples);
                    let _ = reply.send(result);
                }
                AsrJob::Shutdown => {
                    engine.unload();
                    break;
                }
            }
        }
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
                        let anchor = if allowed {
                            let r = gui_thread_info(fg_window).and_then(|info| {
                                let mut bounds = RECT::default();
                                unsafe {
                                    GetWindowRect(HWND(fg_window.0 as usize as _), &mut bounds)
                                }
                                .ok()?;
                                caret_rect(info, bounds, HWND(fg_window.0 as usize as _))
                            });
                            last_anchor = Some((fg_window, r));
                            r
                        } else {
                            None
                        };
                        let _ = anchor;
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
                        let recorder = match MicRecorder::start(Arc::clone(&shared.latest_peak_bits))
                        {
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
                    WorkerMsg::WarmEngine => {
                        if shared.enabled.load(Ordering::Acquire)
                            && detect_voice_status(&shared.data_dir).ready
                        {
                            shared.send_asr(AsrJob::Warm);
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

    fn finish_session(
        shared: &Shared,
        session: ActiveSession,
        cancel: bool,
        self_integrity: u32,
    ) {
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

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::translate_hud::{ThemePalette, rect};
        use windows::Win32::Graphics::Gdi::GetDC;

        impl DibSurface {
            fn new_test(width: i32, height: i32) -> Self {
                let screen = unsafe { GetDC(None) };
                let surface = Self::compatible(screen, width, height);
                unsafe { ReleaseDC(None, screen) };
                surface.expect("create DIB surface")
            }
        }

        #[test]
        fn voice_hud_renders_capsule_across_dpis_states_and_palettes() {
            let palettes = [
                ThemePalette::from_hud_rgb(
                    crate::theme::ThemeRegistry::builtins_only().hud_rgb_for(
                        crate::theme::DEFAULT_UI_THEME,
                        crate::theme::UiColorMode::Light,
                    ),
                ),
                ThemePalette::from_hud_rgb(
                    crate::theme::ThemeRegistry::builtins_only().hud_rgb_for(
                        crate::theme::DEFAULT_UI_THEME,
                        crate::theme::UiColorMode::Dark,
                    ),
                ),
                ThemePalette::high_contrast(
                    crate::translate_hud::rgb(0, 0, 0),
                    crate::translate_hud::rgb(255, 255, 255),
                    crate::translate_hud::rgb(255, 255, 0),
                    crate::translate_hud::rgb(0, 0, 0),
                    crate::translate_hud::rgb(192, 192, 192),
                ),
            ];
            let bars = [0.22, 0.48, 0.76, 0.94, 0.72, 0.46, 0.24];
            for dpi in [96u32, 144, 192] {
                for phase in [
                    VoiceHudPhase::Listening,
                    VoiceHudPhase::Transcribing,
                    VoiceHudPhase::ModelMissing,
                    VoiceHudPhase::MicError,
                    VoiceHudPhase::NoSpeech,
                    VoiceHudPhase::InjectError,
                ] {
                    let label = phase.label(Duration::from_secs(12));
                    let w = scaled(HUD_MIN_WIDTH_DIP + 40, dpi);
                    let h = scaled(HUD_HEIGHT_DIP, dpi);
                    for palette in palettes {
                        let mut surface = DibSurface::new_test(w, h);
                        paint_voice_hud(&mut surface, phase, &label, &bars, dpi, palette);
                        let pixels = surface.pixels_mut();
                        // Capsule corners must be completely transparent.
                        assert_eq!(pixels[0] >> 24, 0);
                        assert_eq!(pixels[(w - 1) as usize] >> 24, 0);
                        assert_eq!(pixels[((h - 1) * w) as usize] >> 24, 0);
                        assert_eq!(pixels[(h * w - 1) as usize] >> 24, 0);
                        // Interior must contain opaque ink pixels.
                        assert!(pixels[(h / 2 * w + w / 2) as usize] >> 24 == 255);
                    }
                }
            }
        }

        #[test]
        fn voice_hud_avoids_weasel_and_translate_rects() {
            let work = rect(0, 0, 1920, 1080);
            let target = rect(100, 100, 1200, 900);
            let caret = rect(300, 500, 302, 520);
            let size = (200, 38);
            let bar = default_placement(target, Some(caret), work, size, 8, 110);
            let obstacles = [
                bar,
                rect(bar.left, bar.top + 46, bar.right, bar.bottom + 46),
            ];
            let placed = avoid_obstacles(bar, &obstacles, Some(caret), work, 8);
            assert!(placed.left >= work.left && placed.right <= work.right);
            assert!(placed.top >= work.top && placed.bottom <= work.bottom);
            for obs in obstacles {
                let overlap_w = (placed.right.min(obs.right) - placed.left.max(obs.left)).max(0);
                let overlap_h = (placed.bottom.min(obs.bottom) - placed.top.max(obs.top)).max(0);
                assert_eq!(overlap_w * overlap_h, 0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_alt_tap_passes_through_without_triggering_voice() {
        let mut m = AltHoldMachine::new();
        let t0 = Instant::now();
        assert_eq!(
            m.on_alt_down(VK_RMENU_CODE, 100, false, false, t0),
            (
                KeyDisposition::PassThrough,
                HoldAction::Precheck {
                    seq: 1,
                    vk: VK_RMENU_CODE,
                    fg_hwnd: 100
                }
            )
        );
        assert_eq!(
            m.on_precheck_result(1, true, 350, t0 + Duration::from_millis(10)),
            HoldAction::ArmTimer {
                seq: 1,
                delay_ms: 340
            }
        );
        assert_eq!(
            m.on_alt_up(VK_RMENU_CODE),
            (KeyDisposition::PassThrough, HoldAction::CancelTimer)
        );
        assert_eq!(
            m.on_hold_timer(1, 100, false, false, t0 + Duration::from_millis(400)),
            HoldAction::None
        );
    }

    #[test]
    fn combo_keys_and_modifiers_cancel_alt_hold() {
        let t0 = Instant::now();
        for combo_vk in [0x09u16 /* Tab */, 0x73 /* F4 */, 0x20 /* Space */] {
            let mut m = AltHoldMachine::new();
            m.on_alt_down(VK_RMENU_CODE, 1, false, false, t0);
            assert_eq!(
                m.on_other_key_down(combo_vk),
                (KeyDisposition::PassThrough, HoldAction::CancelTimer)
            );
            assert_eq!(
                m.on_alt_up(VK_RMENU_CODE),
                (KeyDisposition::PassThrough, HoldAction::None)
            );
        }
        let mut m = AltHoldMachine::new();
        assert_eq!(
            m.on_alt_down(VK_RMENU_CODE, 1, true, false, t0),
            (KeyDisposition::PassThrough, HoldAction::None)
        );
        assert_eq!(
            m.on_alt_up(VK_RMENU_CODE),
            (KeyDisposition::PassThrough, HoldAction::None)
        );
        let mut m = AltHoldMachine::new();
        m.on_alt_down(VK_RMENU_CODE, 1, false, false, t0);
        m.on_precheck_result(1, true, 350, t0);
        assert_eq!(
            m.on_hold_timer(1, 1, true, true, t0 + Duration::from_millis(350)),
            HoldAction::None
        );
    }

    #[test]
    fn pure_right_alt_hold_activates_swallows_repeats_and_stops() {
        let t0 = Instant::now();
        let vk = VK_RMENU_CODE;
        let mut m = AltHoldMachine::new();
        let (_, pre) = m.on_alt_down(vk, 42, false, false, t0);
        assert_eq!(
            pre,
            HoldAction::Precheck {
                seq: 1,
                vk,
                fg_hwnd: 42
            }
        );
        assert_eq!(
            m.on_precheck_result(1, true, 350, t0 + Duration::from_millis(20)),
            HoldAction::ArmTimer {
                seq: 1,
                delay_ms: 330
            }
        );
        assert_eq!(
            m.on_hold_timer(1, 42, true, false, t0 + Duration::from_millis(350)),
            HoldAction::ActivateVoice {
                seq: 1,
                vk,
                fg_hwnd: 42
            }
        );
        assert_eq!(
            m.on_alt_down(vk, 42, false, false, t0 + Duration::from_millis(450)),
            (KeyDisposition::Swallow, HoldAction::None)
        );
        assert_eq!(
            m.on_alt_up(vk),
            (
                KeyDisposition::Swallow,
                HoldAction::StopVoice {
                    seq: 1,
                    cancel: false
                }
            )
        );
    }

    #[test]
    fn left_alt_is_ignored_and_cancels_pending_right_alt() {
        let t0 = Instant::now();
        let mut m = AltHoldMachine::new();
        assert_eq!(
            m.on_alt_down(VK_LMENU_CODE, 42, false, false, t0),
            (KeyDisposition::PassThrough, HoldAction::None)
        );
        assert_eq!(
            m.on_alt_up(VK_LMENU_CODE),
            (KeyDisposition::PassThrough, HoldAction::None)
        );
        assert!(!m.is_active());

        let (_, pre) = m.on_alt_down(VK_RMENU_CODE, 42, false, false, t0);
        assert_eq!(
            pre,
            HoldAction::Precheck {
                seq: 1,
                vk: VK_RMENU_CODE,
                fg_hwnd: 42
            }
        );
        m.on_precheck_result(1, true, 350, t0);
        assert_eq!(
            m.on_other_key_down(VK_LMENU_CODE),
            (KeyDisposition::PassThrough, HoldAction::CancelTimer)
        );
        assert_eq!(
            m.on_hold_timer(1, 42, true, false, t0 + Duration::from_millis(350)),
            HoldAction::None
        );
    }

    #[test]
    fn zero_and_extended_hold_thresholds_arm_timer_cleanly() {
        let t0 = Instant::now();
        let mut m = AltHoldMachine::new();
        m.on_alt_down(VK_RMENU_CODE, 42, false, false, t0);
        assert_eq!(
            m.on_precheck_result(1, true, 0, t0 + Duration::from_millis(12)),
            HoldAction::ArmTimer {
                seq: 1,
                delay_ms: 0
            }
        );
        assert_eq!(
            m.on_hold_timer(1, 42, true, false, t0 + Duration::from_millis(12)),
            HoldAction::ActivateVoice {
                seq: 1,
                vk: VK_RMENU_CODE,
                fg_hwnd: 42
            }
        );

        let mut m = AltHoldMachine::new();
        m.on_alt_down(VK_RMENU_CODE, 42, false, false, t0);
        assert_eq!(
            m.on_precheck_result(1, true, 5000, t0 + Duration::from_millis(25)),
            HoldAction::ArmTimer {
                seq: 1,
                delay_ms: 4975
            }
        );
    }

    #[test]
    fn precheck_rejection_and_focus_switch_abort_activation() {
        let t0 = Instant::now();
        let mut m = AltHoldMachine::new();
        m.on_alt_down(VK_RMENU_CODE, 10, false, false, t0);
        assert_eq!(
            m.on_precheck_result(1, false, 350, t0 + Duration::from_millis(5)),
            HoldAction::None
        );
        assert_eq!(
            m.on_hold_timer(1, 10, true, false, t0 + Duration::from_millis(350)),
            HoldAction::None
        );

        let mut m = AltHoldMachine::new();
        m.on_alt_down(VK_RMENU_CODE, 10, false, false, t0);
        m.on_precheck_result(1, true, 350, t0);
        assert_eq!(
            m.on_hold_timer(1, 99, true, false, t0 + Duration::from_millis(350)),
            HoldAction::None
        );
    }

    #[test]
    fn esc_and_session_ended_stop_active_session() {
        let t0 = Instant::now();
        let mut m = AltHoldMachine::new();
        m.on_alt_down(VK_RMENU_CODE, 10, false, false, t0);
        m.on_precheck_result(1, true, 350, t0);
        m.on_hold_timer(1, 10, true, false, t0 + Duration::from_millis(350));
        assert_eq!(
            m.on_other_key_down(VK_ESCAPE_CODE),
            (
                KeyDisposition::Swallow,
                HoldAction::StopVoice {
                    seq: 1,
                    cancel: true
                }
            )
        );
        assert!(!m.is_active());

        let mut m = AltHoldMachine::new();
        m.on_alt_down(VK_RMENU_CODE, 10, false, false, t0);
        m.on_precheck_result(1, true, 350, t0);
        m.on_hold_timer(1, 10, true, false, t0 + Duration::from_millis(350));
        assert_eq!(m.on_session_ended(1), HoldAction::CancelTimer);
        assert!(!m.is_active());
    }
}
