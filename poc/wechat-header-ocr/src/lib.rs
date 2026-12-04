pub mod crop;
pub mod hud;
pub mod input_watcher;
pub mod ocr;
pub mod window;

mod watch;

pub use watch::{
    WeChatCommitEvent, WeChatContext, WeChatWatchConfig, WeChatWatchEvent, WeChatWatchRecord,
    run_watch_loop,
};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
