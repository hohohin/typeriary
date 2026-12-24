mod state;

#[cfg(windows)]
mod hook;
#[cfg(windows)]
mod hud;
#[cfg(windows)]
mod worker;

pub use state::{
    ASR_IDLE_UNLOAD, AltHoldMachine, COUNTDOWN_WARNING_SECS, HoldAction, KeyDisposition,
    MAX_HOLD_DURATION, VK_ESCAPE_CODE, VK_LMENU_CODE, VK_RMENU_CODE, VoiceHudPhase,
    VoiceWidthAnim, WAVEFORM_BARS, WaveformHistory,
};

#[cfg(windows)]
pub(crate) use hud::active_voice_hud_rect;
#[cfg(windows)]
pub use worker::VoiceCoordinator;
