use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use windows::Media::Ocr::OcrEngine;
use windows::Win32::Graphics::Gdi::{BitBlt, GdiFlush, GetDC, NOMIRRORBITMAP, ReleaseDC, SRCCOPY};
use windows::core::Error;

use crate::Result;
use crate::crop::{
    HeaderCropConfig, InputCropConfig, ManualCropOverride, Rect, WindowRect, hash_bgra,
};
use crate::hud::{HudShared, HudState, load_crop_override, spawn_hud};
use crate::input_watcher::{VisualSendClear, isolate_draft_changes};
use crate::ocr::{
    Band, BandDib, Ocr, WeChatCaptureMode, normalize_peer_name, preview_wechat_rects,
    virtual_screen_rect,
};
use crate::window::{DEFAULT_PROCESS, PerMonitorDpi, Window, foreground_wechat};

#[derive(Clone, Debug)]
pub struct WeChatWatchConfig {
    pub process: String,
    pub header_config: HeaderCropConfig,
    pub input_config: InputCropConfig,
    pub interval: Duration,
    pub enable_hud: bool,
    /// If set, overrides `enable_hud` before each sample.
    pub hud_enabled: Option<Arc<AtomicBool>>,
    pub crop_config: Option<PathBuf>,
    /// When true, track only header context (`peer_name`) and HUD geometry without running input OCR.
    pub header_only: bool,
}

impl Default for WeChatWatchConfig {
    fn default() -> Self {
        Self {
            process: DEFAULT_PROCESS.to_owned(),
            header_config: HeaderCropConfig::default(),
            input_config: InputCropConfig::default(),
            interval: Duration::from_millis(250),
            enable_hud: false,
            hud_enabled: None,
            crop_config: None,
            header_only: false,
        }
    }
}

impl WeChatWatchConfig {
    fn wants_hud(&self) -> bool {
        self.hud_enabled
            .as_ref()
            .map_or(self.enable_hud, |flag| flag.load(Ordering::Relaxed))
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
pub struct WeChatCommitEvent {
    pub text: String,
    pub origin: &'static str,
    pub deleted_chars: usize,
    pub backspace_like_chars: usize,
    pub reason: &'static str,
    pub session_id: u64,
    pub ocr_ms: u128,
    pub context: WeChatContext,
}

#[derive(PartialEq, Eq, Serialize, Clone, Debug)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum WeChatWatchEvent {
    Context(WeChatContext),
    Commit(WeChatCommitEvent),
}

#[derive(PartialEq, Eq, Serialize, Clone, Debug)]
pub struct WeChatWatchRecord {
    pub timestamp_ms: u128,
    #[serde(flatten)]
    pub event: WeChatWatchEvent,
}

struct RecognizedDraft {
    text: String,
    ocr_ms: u128,
}

struct WeChatSample {
    timestamp_ms: u128,
    context: WeChatContext,
    commit: Option<RecognizedDraft>,
}

#[derive(Default)]
struct HeaderOnlyTracker {
    header_key: Option<(u32, usize, WindowRect, u32, Rect)>,
    last_header_hash: Option<u64>,
    header_peer: Option<String>,
}

impl HeaderOnlyTracker {
    fn sample(
        &mut self,
        window: Window,
        (position, dpi): (WindowRect, u32),
        header: &Band,
        timestamp_ms: u128,
        recognize_header: impl FnOnce(&Band) -> Result<String>,
    ) -> Result<WeChatSample> {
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
            self.header_peer = normalize_peer_name(&recognize_header(header)?);
            self.last_header_hash = Some(header_hash);
        }

        Ok(WeChatSample {
            timestamp_ms,
            context: WeChatContext::new(window, self.header_peer.clone()),
            commit: None,
        })
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

#[derive(Default)]
struct WeChatTracker {
    frame_key: Option<(u32, usize, WindowRect, u32, Rect, Rect)>,
    visual: VisualSendClear,
    header_only: HeaderOnlyTracker,
    hud: Option<HudShared>,
    manual_override: Option<ManualCropOverride>,
}

impl WeChatTracker {
    fn sample(&mut self, ocr: &Ocr, config: &WeChatWatchConfig) -> Result<Option<WeChatSample>> {
        let Some(window) = foreground_wechat(&config.process) else {
            self.hide_hud();
            return Ok(None);
        };
        let manual_override = self.hud.as_ref().map_or(self.manual_override, |hud| {
            hud.lock().unwrap().manual_override
        });
        if config.header_only {
            return self.sample_header_only(ocr, config, window, manual_override);
        }
        let Some(frame) = ocr.capture_wechat(
            &window,
            config.header_config,
            config.input_config,
            WeChatCaptureMode::Watch,
            manual_override,
        )?
        else {
            self.hide_hud();
            return Ok(None);
        };
        let (position, dpi) = frame.geometry;
        if let Some(hud) = &self.hud {
            let mut state = hud.lock().unwrap();
            if !state.publish(
                window.hwnd,
                (position, dpi, frame.header.rect, frame.input_rect),
                manual_override,
            ) {
                return Ok(None);
            }
        }
        // Retain the send baseline only while both physical crop regions are the same.
        let frame_key = (
            window.pid,
            window.hwnd.0 as usize,
            position,
            dpi,
            frame.header.rect,
            frame.input_rect,
        );
        if self.frame_key != Some(frame_key) {
            self.visual.reset();
            self.frame_key = Some(frame_key);
        }

        let timestamp_ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
        let header_hash = hash_bgra(&frame.header.pixels);
        let recognized_peer = if self.visual.header_changed(header_hash) {
            normalize_peer_name(&ocr.recognize_header(&frame.header)?)
        } else {
            None
        };
        let clear = self
            .visual
            .observe(header_hash, recognized_peer, frame.input, dpi);
        let (peer_name, commit) = if let Some(clear) = clear {
            let isolated = isolate_draft_changes(&clear.draft, &clear.baseline, dpi);
            let started = Instant::now();
            let text = ocr.recognize_input(isolated)?;
            let ocr_ms = started.elapsed().as_millis();
            (
                clear.peer_name,
                text.map(|text| RecognizedDraft { text, ocr_ms }),
            )
        } else {
            (self.visual.peer_name().map(str::to_owned), None)
        };
        Ok(Some(WeChatSample {
            timestamp_ms,
            context: WeChatContext::new(window, peer_name),
            commit,
        }))
    }

    fn sample_header_only(
        &mut self,
        ocr: &Ocr,
        config: &WeChatWatchConfig,
        window: Window,
        manual_override: Option<ManualCropOverride>,
    ) -> Result<Option<WeChatSample>> {
        let Some(geometry @ (position, dpi)) = window.foreground_geometry() else {
            self.hide_hud();
            return Ok(None);
        };
        let header = match manual_override {
            Some(cfg) => cfg
                .compute_rects(position, dpi)
                .and_then(|(header, _)| header.intersect(virtual_screen_rect()))
                .map(capture_manual_header)
                .transpose()?,
            None => ocr.capture(&window, config.header_config)?,
        };
        let Some(header) = header else {
            self.hide_hud();
            return Ok(None);
        };

        if let Some(hud) = &self.hud {
            let preview = preview_wechat_rects(
                &window,
                config.header_config,
                config.input_config,
                manual_override,
            )?;
            let mut state = hud.lock().unwrap();
            if state.manual_override != manual_override {
                return Ok(None);
            }
            if let Some((_, _, _, input_rect)) = preview.filter(|&(position, dpi, rect, _)| {
                (position, dpi) == geometry && rect == header.rect
            }) {
                state.publish(
                    window.hwnd,
                    (position, dpi, header.rect, input_rect),
                    manual_override,
                );
            } else {
                state.visible = false;
            }
        }
        if window.foreground_geometry() != Some(geometry) {
            self.hide_hud();
            return Ok(None);
        }

        let timestamp_ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
        let sample = self
            .header_only
            .sample(window, geometry, &header, timestamp_ms, |band| {
                ocr.recognize_header(band)
            })?;
        Ok(Some(sample))
    }

    fn reset(&mut self) {
        self.frame_key = None;
        self.visual.reset();
        self.header_only.reset();
    }

    fn hide_hud(&self) {
        if let Some(hud) = &self.hud {
            hud.lock().unwrap().visible = false;
        }
    }
}

// Read the exact manual crop without capturing an input frame.
fn capture_manual_header(rect: Rect) -> Result<Band> {
    let width = rect.width().ok_or("Invalid crop width")?;
    let height = rect.height().ok_or("Invalid crop height")?;
    let max_dimension = OcrEngine::MaxImageDimension()?;
    if width as u32 > max_dimension || height as u32 > max_dimension {
        return Err("Crop exceeds the Windows OCR image dimension limit".into());
    }

    let mut dib = BandDib::new(None, width, height)?;
    dib.pixels_mut().fill(0);
    let source = unsafe { GetDC(None) };
    if source.is_invalid() {
        return Err(Error::from_win32().into());
    }
    unsafe {
        let copied = BitBlt(
            dib.dc,
            0,
            0,
            width,
            height,
            Some(source),
            rect.left,
            rect.top,
            SRCCOPY | NOMIRRORBITMAP,
        )
        .and_then(|()| GdiFlush().ok());
        ReleaseDC(None, source);
        copied?;
    }
    let mut pixels = dib.pixels_mut().to_vec();
    // BI_RGB leaves the fourth channel undefined.
    for pixel in pixels.chunks_exact_mut(4) {
        pixel[3] = 255;
    }
    Ok(Band { rect, pixels })
}

/// Watches the foreground WeChat main window and delivers records on the calling thread.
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
    let manual_override = config.crop_config.as_deref().and_then(load_crop_override);
    let mut hud = None;
    let mut tracker = WeChatTracker {
        manual_override,
        ..Default::default()
    };
    let mut last_context = None;
    let mut last_error = None;
    // Keep the process ID prefix for shared NDJSON files and share the sequence across watchers.
    static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
    let session_prefix = u64::from(std::process::id()) << 32;
    let mut session_id = session_prefix;
    while !stop.load(Ordering::Relaxed) {
        let want_hud = config.wants_hud();
        if want_hud && hud.is_none() {
            let active_hud = spawn_hud(Arc::new(Mutex::new(HudState::new(
                config.crop_config.clone(),
                tracker.manual_override,
            ))))?;
            tracker.hud = Some(Arc::clone(&active_hud.shared));
            hud = Some(active_hud);
        } else if !want_hud && let Some(active_hud) = hud.take() {
            tracker.manual_override = active_hud.shared.lock().unwrap().manual_override;
            tracker.hud = None;
            drop(active_hud);
        }
        let started = Instant::now();
        if let Some(hud) = &mut hud {
            hud.check()?;
        }
        let sample = tracker.sample(&ocr, &config);
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match sample {
            Ok(Some(sample)) => {
                if last_context.as_ref() != Some(&sample.context) {
                    on_event(WeChatWatchRecord {
                        timestamp_ms: sample.timestamp_ms,
                        event: WeChatWatchEvent::Context(sample.context.clone()),
                    })?;
                    session_id = session_prefix + NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
                }
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if let Some(commit) = sample.commit {
                    on_event(WeChatWatchRecord {
                        timestamp_ms: sample.timestamp_ms,
                        event: WeChatWatchEvent::Commit(WeChatCommitEvent {
                            text: commit.text,
                            origin: "VisualOcr",
                            deleted_chars: 0,
                            backspace_like_chars: 0,
                            reason: "SendClear",
                            session_id,
                            ocr_ms: commit.ocr_ms,
                            context: sample.context.clone(),
                        }),
                    })?;
                }
                last_context = Some(sample.context);
                last_error = None;
            }
            Ok(None) => {
                tracker.reset();
                last_context = None;
                last_error = None;
            }
            Err(error) => {
                tracker.hide_hud();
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
    fn watch_config_defaults_to_full_capture_with_hud_off() {
        let config = WeChatWatchConfig::default();
        assert_eq!(config.process, DEFAULT_PROCESS);
        assert_eq!(config.interval, Duration::from_millis(250));
        assert_eq!(config.header_config.height_dip, 72);
        assert_eq!(config.input_config.height_dip, 96);
        assert!(!config.enable_hud);
        assert!(config.hud_enabled.is_none());
        assert!(config.crop_config.is_none());
        assert!(!config.header_only);
    }

    #[test]
    fn header_only_samples_deduplicate_titles_and_clear_context_on_reset() {
        let mut tracker = WeChatTracker::default();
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
        let sample = |tracker: &mut WeChatTracker, dpi, header: &Band, title: Option<&str>| {
            let window = Window {
                hwnd: Default::default(),
                pid: 42,
                process_name: DEFAULT_PROCESS.to_owned(),
                class_name: String::new(),
            };
            let sample = tracker
                .header_only
                .sample(window, (position, dpi), header, 0, |_| {
                    Ok(title.expect("unchanged headers must skip OCR").to_owned())
                })
                .unwrap();
            assert!(sample.commit.is_none());
            sample.context.peer_name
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
        assert!(tracker.header_only.header_key.is_none());
        assert!(tracker.header_only.last_header_hash.is_none());
        assert!(tracker.header_only.header_peer.is_none());
        assert_eq!(sample(&mut tracker, 144, &header, Some("  ")), None);
        assert_eq!(sample(&mut tracker, 144, &header, None), None);
    }

    #[test]
    fn watch_config_reads_live_hud_flag_or_falls_back_to_static_setting() {
        let mut config = WeChatWatchConfig::default();
        assert!(!config.wants_hud());
        config.enable_hud = true;
        assert!(config.wants_hud());

        let flag = Arc::new(AtomicBool::new(false));
        config.hud_enabled = Some(Arc::clone(&flag));
        assert!(!config.wants_hud());
        config.enable_hud = false;
        flag.store(true, Ordering::Relaxed);
        assert!(config.wants_hud());
        flag.store(false, Ordering::Relaxed);
        assert!(!config.wants_hud());
    }

    #[test]
    fn stopped_watch_returns_without_emitting_events() {
        let config = WeChatWatchConfig {
            enable_hud: true,
            ..WeChatWatchConfig::default()
        };
        run_watch_loop(config, Arc::new(AtomicBool::new(true)), |_| {
            panic!("a stopped watch must not emit an event");
        })
        .unwrap();
    }

    #[test]
    fn stopped_watch_with_live_hud_enabled_returns_without_emitting_events() {
        let config = WeChatWatchConfig {
            hud_enabled: Some(Arc::new(AtomicBool::new(true))),
            ..WeChatWatchConfig::default()
        };
        run_watch_loop(config, Arc::new(AtomicBool::new(true)), |_| {
            panic!("a stopped watch must not emit an event");
        })
        .unwrap();
    }

    #[test]
    fn stopped_header_only_watch_returns_without_emitting_events() {
        let config = WeChatWatchConfig {
            hud_enabled: Some(Arc::new(AtomicBool::new(true))),
            header_only: true,
            ..WeChatWatchConfig::default()
        };
        run_watch_loop(config, Arc::new(AtomicBool::new(true)), |_| {
            panic!("a stopped header-only watch must not emit an event");
        })
        .unwrap();
    }
}
