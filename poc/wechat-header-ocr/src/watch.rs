use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::Result;
use crate::crop::{HeaderCropConfig, Rect, WindowRect, hash_bgra};
use crate::ocr::{Band, Ocr, normalize_peer_name};
use crate::window::{DEFAULT_PROCESS, PerMonitorDpi, Window, foreground_wechat};

#[derive(Clone, Debug)]
pub struct WeChatWatchConfig {
    pub process: String,
    pub interval: Duration,
    pub header_config: HeaderCropConfig,
}

impl Default for WeChatWatchConfig {
    fn default() -> Self {
        Self {
            process: DEFAULT_PROCESS.to_owned(),
            interval: Duration::from_millis(250),
            header_config: HeaderCropConfig::default(),
        }
    }
}

#[derive(PartialEq, Eq, Serialize, Clone, Debug)]
pub struct WeChatContext {
    pub window_id: u64,
    pub process_id: u32,
    pub process_name: String,
    pub window_title: &'static str,
    pub peer_name: Option<String>,
    pub file_name: Option<String>,
    pub tab_title: Option<String>,
    pub session_label: String,
    pub access: &'static str,
}

impl WeChatContext {
    fn new(window: Window, peer_name: Option<String>) -> Self {
        let session_label = peer_name.as_deref().unwrap_or("[App-Session]").to_owned();
        Self {
            window_id: window.hwnd.0 as u64,
            process_id: window.pid,
            process_name: window.process_name,
            window_title: "微信",
            peer_name,
            file_name: None,
            tab_title: None,
            session_label,
            access: "normal",
        }
    }
}

#[derive(PartialEq, Eq, Serialize, Clone, Debug)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum WeChatWatchEvent {
    Context(WeChatContext),
}

#[derive(PartialEq, Eq, Serialize, Clone, Debug)]
pub struct WeChatWatchRecord {
    pub timestamp_ms: u128,
    #[serde(flatten)]
    pub event: WeChatWatchEvent,
}

fn is_transient_header_status(name: &str) -> bool {
    let trimmed =
        name.trim_end_matches(|ch: char| ch.is_whitespace() || matches!(ch, '.' | '…' | '。'));
    matches!(trimmed, "对方正在输入" | "对方正在讲话")
        || trimmed.eq_ignore_ascii_case("typing")
        || trimmed.eq_ignore_ascii_case("speaking")
}

#[derive(Default)]
struct HeaderOnlyTracker {
    header_key: Option<(u32, usize, WindowRect, u32, Rect)>,
    last_header_hash: Option<u64>,
    header_peer: Option<String>,
    empty_samples: u8,
}

impl HeaderOnlyTracker {
    fn sample_window(
        &mut self,
        ocr: &Ocr,
        config: &WeChatWatchConfig,
    ) -> Result<Option<(u128, WeChatContext)>> {
        let Some(window) = foreground_wechat(&config.process) else {
            return Ok(None);
        };
        let Some(geometry) = window.foreground_geometry() else {
            return Ok(None);
        };
        let Some(header) = ocr.capture(&window, config.header_config)? else {
            return Ok(None);
        };
        if window.foreground_geometry() != Some(geometry) {
            return Ok(None);
        }

        let timestamp_ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
        let context = self.sample(window, geometry, &header, |band| ocr.recognize_header(band))?;
        Ok(Some((timestamp_ms, context)))
    }

    fn sample(
        &mut self,
        window: Window,
        (position, dpi): (WindowRect, u32),
        header: &Band,
        recognize_header: impl FnOnce(&Band) -> Result<String>,
    ) -> Result<WeChatContext> {
        let header_key = (
            window.pid,
            window.hwnd.0 as usize,
            position,
            dpi,
            header.rect,
        );
        if self.header_key != Some(header_key) {
            self.reset();
            self.header_key = Some(header_key);
        }

        let header_hash = hash_bgra(&header.pixels);
        if self.last_header_hash != Some(header_hash) {
            let recognized = normalize_peer_name(&recognize_header(header)?);
            if let Some(name) = recognized {
                self.empty_samples = 0;
                if !is_transient_header_status(&name) {
                    self.header_peer = Some(name);
                }
            } else {
                // Clear stale peer after 2 consecutive empty header views (e.g. blank chat or emoji-only title).
                self.empty_samples = self.empty_samples.saturating_add(1);
                if self.empty_samples >= 2 {
                    self.header_peer = None;
                }
            }
            self.last_header_hash = Some(header_hash);
        } else if self.empty_samples == 1 {
            // Confirming the same blank header frame on the next tick clears the previous peer.
            self.empty_samples = 2;
            self.header_peer = None;
        }

        Ok(WeChatContext::new(window, self.header_peer.clone()))
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Watches the foreground WeChat main window and delivers header context records on the calling thread.
/// Use a thread that permits WinRT multithreaded apartment initialization for OCR.
/// Setting `stop` ends the loop after in-flight work, and callback errors are returned.
pub fn run_watch_loop(
    config: WeChatWatchConfig,
    stop: Arc<AtomicBool>,
    mut on_event: impl FnMut(WeChatWatchRecord) -> Result<()>,
) -> Result<()> {
    if stop.load(Ordering::Relaxed) {
        return Ok(());
    }

    let _dpi = PerMonitorDpi::enter()?;
    let ocr = Ocr::new()?;
    let mut tracker = HeaderOnlyTracker::default();
    let mut last_context = None;
    let mut last_error = None;
    while !stop.load(Ordering::Relaxed) {
        let started = Instant::now();
        let sample = tracker.sample_window(&ocr, &config);
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match sample {
            Ok(Some((timestamp_ms, context))) => {
                if last_context.as_ref() != Some(&context) {
                    on_event(WeChatWatchRecord {
                        timestamp_ms,
                        event: WeChatWatchEvent::Context(context.clone()),
                    })?;
                    last_context = Some(context);
                }
                last_error = None;
            }
            Ok(None) => {
                tracker.reset();
                last_context = None;
                last_error = None;
            }
            Err(error) => {
                tracker.reset();
                last_context = None;
                let error = error.to_string();
                if last_error.as_deref() != Some(error.as_str()) {
                    eprintln!("WeChat watch: {error}");
                    last_error = Some(error);
                }
            }
        }
        while !stop.load(Ordering::Relaxed) {
            let remaining = config.interval.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break;
            }
            // An atomic flag cannot wake a sleeping thread. Bound the delay between checks.
            thread::sleep(remaining.min(Duration::from_millis(50)));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_config_defaults_to_header_only_watch() {
        let config = WeChatWatchConfig::default();
        assert_eq!(config.process, DEFAULT_PROCESS);
        assert_eq!(config.interval, Duration::from_millis(250));
        assert_eq!(config.header_config.height_dip, 72);
    }

    #[test]
    fn header_only_samples_deduplicate_titles_and_clear_context_on_reset() {
        let mut tracker = HeaderOnlyTracker::default();
        let position = WindowRect {
            bounds: Rect {
                left: 0,
                top: 0,
                right: 800,
                bottom: 600,
            },
            minimized: false,
        };
        let mut header = Band {
            rect: Rect {
                left: 305,
                top: 10,
                right: 307,
                bottom: 11,
            },
            pixels: vec![0, 0, 0, 255, 255, 255, 255, 255],
        };
        let sample = |tracker: &mut HeaderOnlyTracker, dpi, header: &Band, title: Option<&str>| {
            let window = Window {
                hwnd: Default::default(),
                pid: 42,
                process_name: DEFAULT_PROCESS.to_owned(),
                class_name: String::new(),
            };
            let context = tracker
                .sample(window, (position, dpi), header, |_| {
                    Ok(title.expect("unchanged headers must skip OCR").to_owned())
                })
                .unwrap();
            context.peer_name
        };

        let first = sample(&mut tracker, 96, &header, Some("  张 三  "));
        assert_eq!(first.as_deref(), Some("张三"));
        assert_eq!(sample(&mut tracker, 96, &header, None), first);

        header.pixels[0] = 255;
        let changed = sample(&mut tracker, 96, &header, Some("李四"));
        assert_eq!(changed.as_deref(), Some("李四"));
        assert_eq!(sample(&mut tracker, 96, &header, None), changed);

        let resized = sample(&mut tracker, 144, &header, Some("王五"));
        assert_eq!(resized.as_deref(), Some("王五"));

        tracker.reset();
        assert!(tracker.header_key.is_none());
        assert!(tracker.last_header_hash.is_none());
        assert!(tracker.header_peer.is_none());
        assert_eq!(sample(&mut tracker, 144, &header, Some("  ")), None);
        assert_eq!(sample(&mut tracker, 144, &header, None), None);
    }

    #[test]
    fn transient_typing_header_status_preserves_known_peer() {
        let mut tracker = HeaderOnlyTracker::default();
        let position = WindowRect {
            bounds: Rect {
                left: 0,
                top: 0,
                right: 900,
                bottom: 700,
            },
            minimized: false,
        };
        let mut header = Band {
            rect: Rect {
                left: 305,
                top: 10,
                right: 307,
                bottom: 11,
            },
            pixels: vec![0, 0, 0, 255, 255, 255, 255, 255],
        };
        let sample = |tracker: &mut HeaderOnlyTracker, header: &Band, text: &str| {
            let window = Window {
                hwnd: Default::default(),
                pid: 42,
                process_name: DEFAULT_PROCESS.to_owned(),
                class_name: String::new(),
            };
            tracker
                .sample(window, (position, 96), header, |_| Ok(text.to_owned()))
                .unwrap()
                .peer_name
        };

        assert_eq!(
            sample(&mut tracker, &header, "张三").as_deref(),
            Some("张三")
        );
        header.pixels[0] ^= 1;
        assert_eq!(
            sample(&mut tracker, &header, "对方正在输入...").as_deref(),
            Some("张三")
        );
        header.pixels[0] ^= 2;
        assert_eq!(
            sample(&mut tracker, &header, "Typing…").as_deref(),
            Some("张三")
        );
        header.pixels[0] ^= 4;
        assert_eq!(sample(&mut tracker, &header, "  ").as_deref(), Some("张三"));
        header.pixels[0] ^= 8;
        assert_eq!(
            sample(&mut tracker, &header, "李四").as_deref(),
            Some("李四")
        );
    }

    #[test]
    fn stopped_watch_returns_without_emitting_events() {
        run_watch_loop(
            WeChatWatchConfig::default(),
            Arc::new(AtomicBool::new(true)),
            |_| {
                panic!("a stopped watch must not emit an event");
            },
        )
        .unwrap();
    }
}
