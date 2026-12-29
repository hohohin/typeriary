use std::time::{SystemTime, UNIX_EPOCH};

pub mod app_icon;
pub mod compile;
pub mod config;
pub mod daemon;
pub mod doctor;
pub mod download;
pub mod gui_server;
#[cfg(windows)]
pub mod gui_window;
pub mod inference;
pub mod keystore;
pub mod local_llm;
pub mod mcp;
pub mod net_util;
pub mod rime;
pub mod rime_context;
#[cfg(windows)]
pub mod rime_pipe;
pub mod rime_setup;
#[cfg(windows)]
pub(crate) mod selection_fallback;
pub mod store;
pub mod theme;
pub mod translate;
#[cfg(windows)]
pub mod translate_hud;
pub mod updater;
pub mod voice_asr;
pub mod voice_input;

#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod test_support;

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
