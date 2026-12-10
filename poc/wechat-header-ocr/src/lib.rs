pub mod crop;
pub mod ocr;
pub mod window;

mod watch;

pub use watch::{
    WeChatContext, WeChatWatchConfig, WeChatWatchEvent, WeChatWatchRecord, run_watch_loop,
};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
