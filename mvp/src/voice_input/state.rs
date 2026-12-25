use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::translate_hud::ease_out_cubic;
use crate::voice_asr::MAX_AUDIO_SECONDS;

pub const VK_LMENU_CODE: u16 = 0xA4;
pub const VK_RMENU_CODE: u16 = 0xA5;
pub const VK_ESCAPE_CODE: u16 = 0x1B;

pub const WAVEFORM_BARS: usize = 7;
pub const MAX_HOLD_DURATION: Duration = Duration::from_secs(MAX_AUDIO_SECONDS as u64);
pub const COUNTDOWN_WARNING_SECS: usize = 10;
pub const ASR_IDLE_UNLOAD: Duration = Duration::from_secs(10 * 60);

const WIDTH_ANIM_MS: f32 = 140.0;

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

    #[allow(dead_code)]
    pub fn active_elapsed(&self, now: Instant) -> Option<Duration> {
        match self.state {
            HoldState::Active { started_at, .. } => Some(now.saturating_duration_since(started_at)),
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
    pub fn is_countdown_warning(self, elapsed: Duration) -> bool {
        self == Self::Listening
            && elapsed.as_secs() >= MAX_AUDIO_SECONDS.saturating_sub(COUNTDOWN_WARNING_SECS) as u64
    }

    pub fn label(self, elapsed: Duration) -> String {
        match self {
            Self::Hidden => String::new(),
            Self::Listening => {
                if self.is_countdown_warning(elapsed) {
                    let remaining = MAX_AUDIO_SECONDS
                        .saturating_sub(elapsed.as_secs() as usize)
                        .max(1);
                    format!("聆听中 · 剩 {remaining}s")
                } else {
                    let secs = elapsed.as_secs();
                    format!("聆听中 · {}:{:02}", secs / 60, secs % 60)
                }
            }
            Self::Transcribing => "识别中…".into(),
            Self::ModelMissing => "请先在控制台安装语音模型".into(),
            Self::MicError => "无法访问麦克风".into(),
            Self::NoSpeech => "未检测到语音".into(),
            Self::InjectError => "无法向当前输入框上屏".into(),
        }
    }

    pub fn width_template(self) -> Option<&'static str> {
        match self {
            Self::Listening => Some("聆听中 · 0:00"),
            _ => None,
        }
    }

    pub fn is_error(self) -> bool {
        matches!(
            self,
            Self::ModelMissing | Self::MicError | Self::InjectError
        )
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct VoiceWidthAnim {
    from: i32,
    to: i32,
    current: i32,
    started: Option<Instant>,
}

impl VoiceWidthAnim {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snap(&mut self, width: i32) {
        self.from = width;
        self.to = width;
        self.current = width;
        self.started = None;
    }

    pub fn set_target(&mut self, target: i32, now: Instant, animations_enabled: bool) {
        if !animations_enabled || self.current == 0 {
            self.snap(target);
            return;
        }
        if target == self.to {
            return;
        }
        self.from = self.current;
        self.to = target;
        self.started = Some(now);
    }

    pub fn sample(&mut self, now: Instant) -> (i32, bool) {
        let Some(started) = self.started else {
            return (self.to, false);
        };
        let elapsed_ms = now.saturating_duration_since(started).as_secs_f32() * 1000.0;
        let t = (elapsed_ms / WIDTH_ANIM_MS).clamp(0.0, 1.0);
        if t >= 1.0 {
            self.current = self.to;
            self.from = self.to;
            self.started = None;
            return (self.to, false);
        }
        let eased = ease_out_cubic(t);
        self.current = (self.from as f32 + (self.to - self.from) as f32 * eased).round() as i32;
        (self.current, true)
    }

    pub fn is_animating(&self) -> bool {
        self.started.is_some()
    }
}

#[cfg(any(windows, test))]
pub(super) enum AsrJob {
    Warm,
    Unload,
    Transcribe {
        samples: zeroize::Zeroizing<Vec<f32>>,
        reply: SyncSender<Result<String>>,
    },
    Shutdown,
}

#[cfg(any(windows, test))]
pub(super) trait AsrBackend {
    fn is_loaded(&self) -> bool;
    fn warm(&mut self) -> Result<()>;
    fn unload(&mut self);
    fn transcribe(&mut self, samples: &[f32]) -> Result<String>;
}

#[cfg(any(windows, test))]
pub(super) fn run_asr_loop_with<E: AsrBackend>(
    rx: Receiver<AsrJob>,
    idle_timeout: Duration,
    mut engine: E,
) {
    loop {
        let job = if engine.is_loaded() {
            match rx.recv_timeout(idle_timeout) {
                Ok(job) => job,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    engine.unload();
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(job) => job,
                Err(_) => break,
            }
        };
        match job {
            AsrJob::Warm => {
                let _ = engine.warm();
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use std::thread;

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
        for combo_vk in [
            0x09u16, /* Tab */
            0x73,    /* F4 */
            0x20,    /* Space */
        ] {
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

    #[test]
    fn listening_phase_shows_countdown_in_last_ten_seconds() {
        assert!(!VoiceHudPhase::Listening.is_countdown_warning(Duration::from_secs(0)));
        assert_eq!(
            VoiceHudPhase::Listening.label(Duration::from_secs(0)),
            "聆听中 · 0:00"
        );
        assert!(!VoiceHudPhase::Listening.is_countdown_warning(Duration::from_secs(49)));
        assert_eq!(
            VoiceHudPhase::Listening.label(Duration::from_secs(49)),
            "聆听中 · 0:49"
        );
        assert!(VoiceHudPhase::Listening.is_countdown_warning(Duration::from_secs(50)));
        assert_eq!(
            VoiceHudPhase::Listening.label(Duration::from_secs(50)),
            "聆听中 · 剩 10s"
        );
        assert_eq!(
            VoiceHudPhase::Listening.label(Duration::from_secs(59)),
            "聆听中 · 剩 1s"
        );
        assert_eq!(
            VoiceHudPhase::Listening.label(Duration::from_secs(60)),
            "聆听中 · 剩 1s"
        );
        assert_eq!(
            VoiceHudPhase::Listening.width_template(),
            Some("聆听中 · 0:00")
        );
        assert_eq!(VoiceHudPhase::Transcribing.width_template(), None);
    }

    #[test]
    fn voice_width_anim_eases_retargets_and_respects_reduced_motion() {
        let t0 = Instant::now();
        let mut anim = VoiceWidthAnim::new();
        anim.set_target(184, t0, true);
        assert_eq!(anim.sample(t0), (184, false));

        // Reduced motion jumps instantly.
        anim.set_target(260, t0, false);
        assert_eq!(anim.sample(t0), (260, false));
        assert!(!anim.is_animating());

        // Animated ease-out advances past linear midpoint.
        anim.snap(180);
        anim.set_target(280, t0, true);
        assert!(anim.is_animating());
        let (mid, running) = anim.sample(t0 + Duration::from_millis(70));
        assert!(running);
        assert!(mid > 230 && mid < 280);

        // Mid-animation retargeting starts from the current interpolated width.
        let t1 = t0 + Duration::from_millis(70);
        anim.set_target(220, t1, true);
        let (retarget_start, running) = anim.sample(t1);
        assert!(running);
        assert_eq!(retarget_start, mid);

        let (done, running) = anim.sample(t1 + Duration::from_millis(160));
        assert!(!running);
        assert_eq!(done, 220);
    }

    #[test]
    fn asr_loop_warms_unloads_on_idle_reloads_and_shuts_down() {
        struct MockAsr {
            loaded: bool,
            warms: Arc<AtomicUsize>,
            unloads: Arc<AtomicUsize>,
            events: Arc<Mutex<Vec<&'static str>>>,
        }
        impl AsrBackend for MockAsr {
            fn is_loaded(&self) -> bool {
                self.loaded
            }
            fn warm(&mut self) -> Result<()> {
                self.loaded = true;
                self.warms.fetch_add(1, Ordering::SeqCst);
                self.events.lock().unwrap().push("warm");
                Ok(())
            }
            fn unload(&mut self) {
                if self.loaded {
                    self.loaded = false;
                    self.unloads.fetch_add(1, Ordering::SeqCst);
                    self.events.lock().unwrap().push("unload");
                }
            }
            fn transcribe(&mut self, _samples: &[f32]) -> Result<String> {
                if !self.loaded {
                    self.warm()?;
                }
                self.events.lock().unwrap().push("transcribe");
                Ok("ok".into())
            }
        }

        let warms = Arc::new(AtomicUsize::new(0));
        let unloads = Arc::new(AtomicUsize::new(0));
        let events = Arc::new(Mutex::new(Vec::new()));
        let mock = MockAsr {
            loaded: false,
            warms: Arc::clone(&warms),
            unloads: Arc::clone(&unloads),
            events: Arc::clone(&events),
        };
        let (tx, rx) = mpsc::sync_channel(8);
        let handle = thread::spawn(move || {
            run_asr_loop_with(rx, Duration::from_millis(40), mock);
        });

        tx.send(AsrJob::Warm).unwrap();
        thread::sleep(Duration::from_millis(120));
        assert_eq!(warms.load(Ordering::SeqCst), 1);
        assert_eq!(unloads.load(Ordering::SeqCst), 1);

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(AsrJob::Transcribe {
            samples: zeroize::Zeroizing::new(vec![0.0; 160]),
            reply: reply_tx,
        })
        .unwrap();
        assert_eq!(
            reply_rx
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .unwrap(),
            "ok"
        );
        assert_eq!(warms.load(Ordering::SeqCst), 2);

        tx.send(AsrJob::Shutdown).unwrap();
        handle.join().unwrap();
        assert_eq!(unloads.load(Ordering::SeqCst), 2);
        assert_eq!(
            *events.lock().unwrap(),
            vec!["warm", "unload", "warm", "transcribe", "unload"]
        );
    }
}
