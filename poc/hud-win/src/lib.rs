pub mod inject;
pub mod layout;
pub mod recall_store;

#[cfg(windows)]
mod win_anchor;
#[cfg(windows)]
pub mod win_clipboard;
#[cfg(windows)]
pub mod win_hud;
