mod probe;

use std::env;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use typeriary_poc_wechat_ocr::crop::{
    HeaderCropConfig, InputCropConfig, LeftAnchor, ManualCropOverride, Rect, hash_bgra,
};
use typeriary_poc_wechat_ocr::hud::{Hud, HudState, load_crop_override, spawn_hud};
use typeriary_poc_wechat_ocr::input_watcher::measure_input_ink;
use typeriary_poc_wechat_ocr::ocr::{
    Band, HeaderLayoutMode, Ocr, WeChatCaptureMode, mean_luma, normalize_peer_name,
    preview_wechat_rects,
};
use typeriary_poc_wechat_ocr::window::{PerMonitorDpi, Window, find_window, foreground_wechat};
use typeriary_poc_wechat_ocr::{Result, WeChatWatchConfig, run_watch_loop};
use windows::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE};

const USAGE: &str = "typeriary-poc-wechat-ocr
  --probe-msaa [--process weixin.exe]
  --once [--process weixin.exe] [--left-ratio R | --left-dip N] [--height-dip 72]
         [--right-inset-dip N] [--header-max-width-dip 380] [--delay-ms 0]
  --inspect-input [--process weixin.exe] [--left-ratio R | --left-dip N] [--height-dip 72]
                  [--right-inset-dip N] [--input-height-dip 96] [--input-bottom-inset-dip 44]
                  [--header-max-width-dip 380] [--crop-config FILE] [--delay-ms 0]
  --watch-header [--process weixin.exe] [--interval-ms 400] [--out FILE]
  --watch-wechat [--process weixin.exe] [--interval-ms 250] [--left-ratio R | --left-dip N]
                 [--height-dip 72] [--right-inset-dip N] [--input-height-dip 96]
                 [--input-bottom-inset-dip 44] [--header-max-width-dip 380]
                 [--hud] [--crop-config FILE] [--out FILE] [--quiet]
  --preview-hud [--process weixin.exe] [--crop-config FILE] [--header-max-width-dip 380]
  --help

The left edge defaults to automatic splitter detection with a 305 DIP fallback.
Use --header-max-width-dip 0 to remove the automatic title width cap.";

#[derive(PartialEq)]
enum Mode {
    Probe,
    Once,
    InspectInput,
    WatchHeader,
    WatchWeChat,
    PreviewHud,
}

struct Args {
    mode: Mode,
    process: String,
    config: HeaderCropConfig,
    input_config: InputCropConfig,
    delay_ms: u64,
    interval: Duration,
    out: Option<PathBuf>,
    quiet: bool,
    hud: bool,
    crop_config: Option<PathBuf>,
}

impl Args {
    fn manual_override(&self) -> Option<ManualCropOverride> {
        self.crop_config.as_deref().and_then(load_crop_override)
    }

    fn start_hud(&self, manual_override: Option<ManualCropOverride>) -> Result<Hud> {
        spawn_hud(Arc::new(Mutex::new(HudState::new(
            self.crop_config.clone(),
            manual_override,
        ))))
    }
}

fn parse_args(mode: &str, mut values: impl Iterator<Item = OsString>) -> Result<Args> {
    let mode = match mode {
        "--probe-msaa" => Mode::Probe,
        "--once" => Mode::Once,
        "--inspect-input" => Mode::InspectInput,
        "--watch-header" => Mode::WatchHeader,
        "--watch-wechat" => Mode::WatchWeChat,
        "--preview-hud" => Mode::PreviewHud,
        _ => return Err(format!("Unknown mode {mode:?}\n{USAGE}").into()),
    };
    let watch_wechat = mode == Mode::WatchWeChat;
    let input_options = matches!(
        mode,
        Mode::InspectInput | Mode::WatchWeChat | Mode::PreviewHud
    );
    let crop_options = mode == Mode::Once || input_options;
    let delay_options = matches!(mode, Mode::Once | Mode::InspectInput);
    let watch_options = matches!(mode, Mode::WatchHeader | Mode::WatchWeChat);
    let defaults = WeChatWatchConfig::default();
    let mut args = Args {
        mode,
        process: defaults.process,
        config: defaults.header_config,
        input_config: defaults.input_config,
        delay_ms: 0,
        interval: if watch_wechat {
            defaults.interval
        } else {
            Duration::from_millis(400)
        },
        out: None,
        quiet: false,
        hud: defaults.enable_hud,
        crop_config: defaults.crop_config,
    };
    let mut seen = Vec::new();
    while let Some(flag) = values.next() {
        let flag = flag
            .into_string()
            .map_err(|_| "Option names must be Unicode")?;
        if seen.contains(&flag) {
            return Err(format!("Duplicate option {flag}").into());
        }
        if matches!(flag.as_str(), "--quiet" | "--hud") && watch_wechat {
            if flag == "--hud" {
                args.hud = true;
            } else {
                args.quiet = true;
            }
            seen.push(flag);
            continue;
        }
        let value = values
            .next()
            .ok_or_else(|| format!("Missing value for {flag}"))?;
        if value.is_empty() || value.to_str().is_some_and(|value| value.starts_with("--")) {
            return Err(format!("Missing value for {flag}").into());
        }
        let as_text = || value.to_str().ok_or("Option value must be Unicode");
        match flag.as_str() {
            "--process" => {
                let process = as_text()?;
                if process.trim() != process
                    || !process.to_ascii_lowercase().ends_with(".exe")
                    || process.contains(['\\', '/', ':'])
                {
                    return Err(
                        "--process expects an executable basename such as weixin.exe".into(),
                    );
                }
                args.process = process.to_owned();
            }
            "--left-ratio" | "--left-dip" if crop_options => {
                if !matches!(args.config.left, LeftAnchor::AutoSplitter { .. }) {
                    return Err("--left-ratio and --left-dip are mutually exclusive".into());
                }
                let left = if flag == "--left-ratio" {
                    let ratio = as_text()?.parse()?;
                    if !(0.0..1.0).contains(&ratio) {
                        return Err("--left-ratio must be at least 0 and less than 1".into());
                    }
                    LeftAnchor::Ratio(ratio)
                } else {
                    let dip = as_text()?.parse()?;
                    if dip == 0 {
                        return Err("--left-dip must be positive".into());
                    }
                    LeftAnchor::FixedDip(dip)
                };
                args.config.left = left;
                args.input_config.left = left;
            }
            "--height-dip" if crop_options => {
                args.config.height_dip = as_text()?.parse()?;
                if args.config.height_dip == 0 {
                    return Err("--height-dip must be positive".into());
                }
            }
            "--right-inset-dip" if crop_options => {
                args.config.right_inset_dip = Some(as_text()?.parse()?)
            }
            "--header-max-width-dip" if crop_options => {
                args.config.max_width_dip = as_text()?.parse()?
            }
            "--crop-config" if input_options => args.crop_config = Some(PathBuf::from(value)),
            "--input-height-dip" if input_options => {
                args.input_config.height_dip = as_text()?.parse()?;
                if args.input_config.height_dip == 0 {
                    return Err("--input-height-dip must be positive".into());
                }
            }
            "--input-bottom-inset-dip" if input_options => {
                args.input_config.bottom_inset_dip = as_text()?.parse()?
            }
            "--delay-ms" if delay_options => args.delay_ms = as_text()?.parse()?,
            "--interval-ms" if watch_options => {
                let ms = as_text()?.parse()?;
                if ms == 0 {
                    return Err("--interval-ms must be positive".into());
                }
                args.interval = Duration::from_millis(ms);
            }
            "--out" if watch_options => args.out = Some(PathBuf::from(value)),
            _ => return Err(format!("Unexpected option {flag}\n{USAGE}").into()),
        }
        seen.push(flag);
    }
    Ok(args)
}

pub(crate) fn write_json_line(
    writer: &mut (impl Write + ?Sized),
    record: &impl Serialize,
) -> Result<()> {
    write_flushed_line(writer, &json_line(record)?)?;
    Ok(())
}

fn json_line(record: &impl Serialize) -> serde_json::Result<Vec<u8>> {
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    Ok(line)
}

fn write_flushed_line(writer: &mut (impl Write + ?Sized), line: &[u8]) -> io::Result<()> {
    writer.write_all(line)?;
    writer.flush()
}

fn open_output(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .open(path)
}

#[derive(Serialize)]
struct HeaderRecord {
    timestamp_ms: u128,
    process_name: String,
    window_id: usize,
    peer_name: Option<String>,
    raw_ocr: String,
    ocr_ms: u128,
    crop_rect: Rect,
}

fn read_header(ocr: &Ocr, window: Window, header: &Band) -> Result<HeaderRecord> {
    let timestamp_ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let started = Instant::now();
    let raw_ocr = ocr.recognize_header(header)?;
    let ocr_ms = started.elapsed().as_millis();
    Ok(HeaderRecord {
        timestamp_ms,
        process_name: window.process_name,
        window_id: window.hwnd.0 as usize,
        peer_name: normalize_peer_name(&raw_ocr),
        raw_ocr,
        ocr_ms,
        crop_rect: header.rect,
    })
}

fn once(process: &str, config: HeaderCropConfig) -> Result<()> {
    let window = find_window(process, true)?
        .ok_or_else(|| format!("No visible WeChat Qt main window for {process}"))?;
    let ocr = Ocr::new()?;
    let header = ocr
        .capture(&window, config)?
        .ok_or("Header crop unavailable")?;
    write_json_line(
        &mut io::stdout().lock(),
        &read_header(&ocr, window, &header)?,
    )
}

#[derive(Serialize)]
struct InputInspection {
    window_rect: Rect,
    dpi: u32,
    is_foreground: bool,
    header_rect: Rect,
    input_rect: Rect,
    header_layout_mode: HeaderLayoutMode,
    detected_input_card: Option<Rect>,
    detected_splitter_dip: Option<u32>,
    detected_right_splitter_dip: Option<u32>,
    effective_left_dip: u32,
    effective_right_dip: u32,
    header_mean_luma: u8,
    input_mean_luma: u8,
    header_ocr: String,
    input_ink_pixels: usize,
    input_ink_span_x: usize,
    input_has_text: bool,
    input_ocr: String,
}

fn inspect_input(args: Args) -> Result<()> {
    let window = find_window(&args.process, true)?
        .ok_or_else(|| format!("No visible WeChat Qt main window for {}", args.process))?;
    let ocr = Ocr::new()?;
    let frame = ocr
        .capture_wechat(
            &window,
            args.config,
            args.input_config,
            WeChatCaptureMode::Inspect,
            args.manual_override(),
        )?
        .ok_or("Header or input crop unavailable")?;
    let is_foreground = window.is_foreground();
    let (position, dpi) = frame.geometry;
    let input = frame.input;
    let ink = measure_input_ink(&input.pixels, input.width, input.height, dpi);
    let record = InputInspection {
        window_rect: position.bounds,
        dpi,
        is_foreground,
        header_rect: frame.header.rect,
        input_rect: frame.input_rect,
        header_layout_mode: frame.header_layout_mode,
        detected_input_card: frame.detected_input_card,
        detected_splitter_dip: frame.detected_splitter_dip,
        detected_right_splitter_dip: frame.detected_right_splitter_dip,
        effective_left_dip: frame.effective_left_dip,
        effective_right_dip: frame.effective_right_dip,
        header_mean_luma: mean_luma(&frame.header.pixels),
        input_mean_luma: mean_luma(&input.pixels),
        header_ocr: ocr.recognize_header(&frame.header)?,
        input_ink_pixels: ink.ink_pixels,
        input_ink_span_x: ink.span_x,
        input_has_text: ink.has_change,
        input_ocr: ocr.recognize(&input.pixels, input.width, input.height)?,
    };
    write_json_line(&mut io::stdout().lock(), &record)
}

#[derive(PartialEq)]
struct FrameKey {
    pid: u32,
    window_id: usize,
    width: i32,
    height: i32,
    hash: u64,
}

fn watch_header(args: Args) -> Result<()> {
    let ocr = Ocr::new()?;
    let mut out = args.out.as_deref().map(open_output).transpose()?;
    let mut last_frame = None;
    let mut last_peer = None;
    let mut last_error = None;
    loop {
        let started = Instant::now();
        let record = (|| -> Result<_> {
            let Some(window) = find_window(&args.process, true)? else {
                last_frame = None;
                return Ok(None);
            };
            let Some(header) = ocr.capture(&window, args.config)? else {
                last_frame = None;
                return Ok(None);
            };
            let key = FrameKey {
                pid: window.pid,
                window_id: window.hwnd.0 as usize,
                width: header.rect.width().ok_or("Invalid frame width")?,
                height: header.rect.height().ok_or("Invalid frame height")?,
                hash: hash_bgra(&header.pixels),
            };
            if last_frame.as_ref() == Some(&key) {
                return Ok(None);
            }
            let record = read_header(&ocr, window, &header)?;
            last_frame = Some(key);
            Ok((record.peer_name.is_some() && record.peer_name != last_peer).then_some(record))
        })();
        match record {
            Ok(Some(record)) => {
                match &mut out {
                    Some(file) => write_json_line(file, &record)?,
                    None => write_json_line(&mut io::stdout().lock(), &record)?,
                }
                last_peer = record.peer_name;
                last_error = None;
            }
            Ok(None) => last_error = None,
            Err(error) => {
                let error = error.to_string();
                if last_error.as_deref() != Some(error.as_str()) {
                    eprintln!("Header watch: {error}");
                    last_error = Some(error);
                }
            }
        }
        thread::sleep(args.interval.saturating_sub(started.elapsed()));
    }
}

fn watch_wechat(args: Args) -> Result<()> {
    let mut out = args.out.as_deref().map(open_output).transpose()?;
    let config = WeChatWatchConfig {
        process: args.process,
        header_config: args.config,
        input_config: args.input_config,
        interval: args.interval,
        enable_hud: args.hud,
        hud_enabled: None,
        crop_config: args.crop_config,
        header_only: false,
    };
    run_watch_loop(config, Arc::new(AtomicBool::new(false)), |record| {
        let line = json_line(&record)?;
        if let Some(file) = &mut out {
            write_flushed_line(file, &line)?;
        }
        if !args.quiet {
            write_flushed_line(&mut io::stdout().lock(), &line)?;
        }
        Ok(())
    })
}

fn preview_hud(args: Args) -> Result<()> {
    let mut hud = args.start_hud(args.manual_override())?;
    let interval = Duration::from_millis(100);
    loop {
        let started = Instant::now();
        hud.check()?;
        let window = foreground_wechat(&args.process);
        let manual_override = hud.shared.lock().unwrap().manual_override;
        let frame = match window {
            Some(window) => {
                preview_wechat_rects(&window, args.config, args.input_config, manual_override)?
                    .map(|rects| (window.hwnd, rects))
            }
            None => None,
        };
        {
            let mut state = hud.shared.lock().unwrap();
            if let Some((window, rects)) = frame {
                state.publish(window, rects, manual_override);
            } else if state.manual_override == manual_override {
                state.visible = false;
            }
        }
        thread::sleep(interval.saturating_sub(started.elapsed()));
    }
}

fn run() -> Result<()> {
    let mut values = env::args_os().skip(1);
    let mode = match values.next() {
        Some(mode) => mode.into_string().map_err(|_| "Mode must be Unicode")?,
        None => return Err(USAGE.into()),
    };
    if mode == "--help" || mode == "-h" {
        println!("{USAGE}");
        return Ok(());
    }
    if mode == probe::WORKER_FLAG {
        let values = values
            .map(|value| {
                value
                    .into_string()
                    .map_err(|_| "Invalid probe worker argument")
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let [kind, hwnd, pid] = values.as_slice() else {
            return Err("Invalid probe worker arguments".into());
        };
        return probe::worker(kind, hwnd.parse()?, pid.parse()?);
    }

    let args = parse_args(&mode, values)?;
    // GetWindowRect and the desktop DC must use physical coordinates on every monitor.
    let _dpi = (args.mode != Mode::WatchWeChat)
        .then(PerMonitorDpi::enter)
        .transpose()?;
    if matches!(args.mode, Mode::Once | Mode::InspectInput) {
        thread::sleep(Duration::from_millis(args.delay_ms));
    }
    match args.mode {
        Mode::Probe => probe::run(&args.process),
        Mode::Once => once(&args.process, args.config),
        Mode::InspectInput => inspect_input(args),
        Mode::WatchHeader => watch_header(args),
        Mode::WatchWeChat => watch_wechat(args),
        Mode::PreviewHud => preview_hud(args),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::sync::Barrier;

    use super::*;
    use serde_json::{Value, json};
    use typeriary_poc_wechat_ocr::{
        WeChatCommitEvent, WeChatContext, WeChatWatchEvent, WeChatWatchRecord,
    };

    #[test]
    fn wechat_mode_parses_defaults_and_overrides() {
        let defaults = parse_args("--watch-wechat", std::iter::empty()).unwrap();
        assert_eq!(defaults.interval, Duration::from_millis(250));
        assert_eq!(
            defaults.config.left,
            LeftAnchor::AutoSplitter { fallback_dip: 305 }
        );
        assert_eq!(defaults.input_config.left, defaults.config.left);
        assert_eq!(defaults.config.height_dip, 72);
        assert_eq!(defaults.input_config.height_dip, 96);
        assert_eq!(defaults.input_config.bottom_inset_dip, 44);
        assert_eq!(defaults.config.max_width_dip, 380);
        assert!(!defaults.quiet);
        assert!(!defaults.hud);
        assert!(defaults.crop_config.is_none());

        let args = parse_args(
            "--watch-wechat",
            [
                "--quiet",
                "--out",
                "capture-test.jsonl",
                "--left-ratio",
                "0.4",
                "--input-height-dip",
                "180",
            ]
            .map(OsString::from)
            .into_iter(),
        )
        .unwrap();
        assert!(args.quiet);
        assert_eq!(args.out.as_deref(), Some(Path::new("capture-test.jsonl")));
        assert_eq!(args.config.left, LeftAnchor::Ratio(0.4));
        assert_eq!(args.input_config.left, args.config.left);
        assert_eq!(args.input_config.height_dip, 180);
        let legacy = parse_args("--watch-header", std::iter::empty()).unwrap();
        assert_eq!(legacy.interval, Duration::from_millis(400));
    }

    #[test]
    fn hud_flags_and_crop_config_are_limited_to_their_modes() {
        let parse = |mode, values: &[&str]| parse_args(mode, values.iter().map(OsString::from));
        let watch = parse(
            "--watch-wechat",
            &["--hud", "--crop-config", "crop file.json"],
        )
        .unwrap();
        assert!(watch.hud);
        assert_eq!(
            watch.crop_config.as_deref(),
            Some(Path::new("crop file.json"))
        );
        let preview = parse(
            "--preview-hud",
            &["--process", "WeChat.exe", "--crop-config", "preview.json"],
        )
        .unwrap();
        assert!(preview.mode == Mode::PreviewHud);
        assert_eq!(preview.process, "WeChat.exe");
        assert_eq!(
            preview.crop_config.as_deref(),
            Some(Path::new("preview.json"))
        );
        let inspect = parse("--inspect-input", &["--crop-config", "preview.json"]).unwrap();
        assert_eq!(inspect.crop_config, preview.crop_config);
        for mode in [
            "--once",
            "--inspect-input",
            "--watch-header",
            "--preview-hud",
            "--probe-msaa",
        ] {
            assert!(parse(mode, &["--hud"]).is_err());
        }
        assert!(parse("--watch-wechat", &["--hud", "--hud"]).is_err());
        assert!(parse("--preview-hud", &["--out", "capture.jsonl"]).is_err());
        assert!(parse("--preview-hud", &["--crop-config"]).is_err());
        assert!(parse("--once", &["--crop-config", "preview.json"]).is_err());
    }

    #[test]
    fn header_max_width_accepts_zero_and_rejects_invalid_values() {
        for mode in [
            "--once",
            "--inspect-input",
            "--watch-wechat",
            "--preview-hud",
        ] {
            for (value, expected) in [("0", 0), ("342", 342)] {
                let args = parse_args(
                    mode,
                    ["--header-max-width-dip", value]
                        .map(OsString::from)
                        .into_iter(),
                )
                .unwrap();
                assert_eq!(args.config.max_width_dip, expected);
            }
            for value in ["-1", "1.5", "4294967296"] {
                assert!(
                    parse_args(
                        mode,
                        ["--header-max-width-dip", value]
                            .map(OsString::from)
                            .into_iter()
                    )
                    .is_err()
                );
            }
        }
    }

    #[test]
    fn inspect_input_accepts_header_and_input_crop_overrides() {
        let defaults = parse_args("--inspect-input", std::iter::empty()).unwrap();
        assert!(defaults.mode == Mode::InspectInput);
        assert_eq!(defaults.process, "weixin.exe");
        assert_eq!(defaults.config.height_dip, 72);
        assert_eq!(defaults.input_config.height_dip, 96);
        assert_eq!(defaults.input_config.bottom_inset_dip, 44);

        let args = parse_args(
            "--inspect-input",
            [
                "--process",
                "WeChat.exe",
                "--left-ratio",
                "0.4",
                "--height-dip",
                "72",
                "--right-inset-dip",
                "155",
                "--input-height-dip",
                "105",
                "--input-bottom-inset-dip",
                "62",
            ]
            .map(OsString::from)
            .into_iter(),
        )
        .unwrap();
        assert_eq!(args.process, "WeChat.exe");
        assert_eq!(args.config.left, LeftAnchor::Ratio(0.4));
        assert_eq!(args.config.height_dip, 72);
        assert_eq!(args.config.right_inset_dip, Some(155));
        assert_eq!(args.input_config.left, args.config.left);
        assert_eq!(args.input_config.height_dip, 105);
        assert_eq!(args.input_config.bottom_inset_dip, 62);

        for invalid in [["--out", "capture.jsonl"], ["--input-height-dip", "0"]] {
            assert!(
                parse_args("--inspect-input", invalid.map(OsString::from).into_iter()).is_err()
            );
        }
    }

    #[test]
    fn fixed_dip_override_is_positive_and_exclusive_in_crop_modes() {
        for mode in ["--once", "--inspect-input", "--watch-wechat"] {
            let args =
                parse_args(mode, ["--left-dip", "318"].map(OsString::from).into_iter()).unwrap();
            assert_eq!(args.config.left, LeftAnchor::FixedDip(318));
            assert_eq!(args.input_config.left, args.config.left);

            let Err(error) = parse_args(mode, ["--left-dip", "0"].map(OsString::from).into_iter())
            else {
                panic!("Accepted a zero left inset");
            };
            assert_eq!(error.to_string(), "--left-dip must be positive");

            for flags in [
                ["--left-dip", "318", "--left-ratio", "0.4"],
                ["--left-ratio", "0.4", "--left-dip", "318"],
            ] {
                let Err(error) = parse_args(mode, flags.map(OsString::from).into_iter()) else {
                    panic!("Accepted both left overrides");
                };
                assert_eq!(
                    error.to_string(),
                    "--left-ratio and --left-dip are mutually exclusive"
                );
            }
        }
        for mode in ["--watch-header", "--probe-msaa"] {
            assert!(
                parse_args(mode, ["--left-dip", "318"].map(OsString::from).into_iter()).is_err()
            );
        }
    }

    #[test]
    fn one_shot_modes_accept_unsigned_capture_delays() {
        for mode in ["--once", "--inspect-input"] {
            let defaults = parse_args(mode, std::iter::empty()).unwrap();
            assert_eq!(defaults.delay_ms, 0);
            for delay_ms in [0, 1250, u64::MAX] {
                let values = [
                    OsString::from("--delay-ms"),
                    OsString::from(delay_ms.to_string()),
                ];
                let args = parse_args(mode, values.into_iter()).unwrap();
                assert_eq!(args.delay_ms, delay_ms);
            }
        }
    }

    #[test]
    fn capture_delays_reject_invalid_values_and_other_modes() {
        for mode in ["--once", "--inspect-input"] {
            for value in ["-1", "1.5", "soon", "18446744073709551616"] {
                let values = ["--delay-ms", value].map(OsString::from);
                assert!(parse_args(mode, values.into_iter()).is_err());
            }
            assert!(parse_args(mode, std::iter::once(OsString::from("--delay-ms"))).is_err());
        }
        for mode in ["--watch-wechat", "--watch-header", "--probe-msaa"] {
            let values = ["--delay-ms", "1000"].map(OsString::from);
            assert!(parse_args(mode, values.into_iter()).is_err());
        }
    }

    #[test]
    fn wechat_records_match_the_shared_ndjson_schema() {
        let context = WeChatContext {
            window_id: 10,
            process_id: 42,
            process_name: "weixin.exe".into(),
            window_title: "微信",
            peer_name: Some("张三".into()),
            file_name: None,
            tab_title: None,
            session_label: "张三".into(),
            access: "normal",
        };
        let expected = json!({
            "window_id": 10, "process_id": 42, "process_name": "weixin.exe",
            "window_title": "微信", "peer_name": "张三", "file_name": null,
            "tab_title": null, "session_label": "张三", "access": "normal"
        });
        let output = |event| {
            let line = json_line(&WeChatWatchRecord {
                timestamp_ms: 123,
                event,
            })
            .unwrap();
            assert_eq!(line.split(|&byte| byte == b'\n').count(), 2);
            serde_json::from_slice::<Value>(&line).unwrap()
        };
        assert_eq!(
            output(WeChatWatchEvent::Context(context.clone())),
            json!({
                "timestamp_ms": 123, "type": "context", "data": expected,
            })
        );
        assert_eq!(
            output(WeChatWatchEvent::Commit(WeChatCommitEvent {
                text: "你好\nHello world".into(),
                origin: "VisualOcr",
                deleted_chars: 0,
                backspace_like_chars: 0,
                reason: "SendClear",
                session_id: 7,
                ocr_ms: 12,
                context,
            })),
            json!({
                "timestamp_ms": 123, "type": "commit", "data": {
                    "text": "你好\nHello world", "origin": "VisualOcr", "deleted_chars": 0,
                    "backspace_like_chars": 0, "reason": "SendClear", "session_id": 7,
                    "ocr_ms": 12, "context": expected,
                },
            })
        );
    }

    #[test]
    fn output_supports_concurrent_append_read_and_delete_sharing() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!(
                "share-test-{}-{}.ndjson",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
            ));
        let renamed = path.with_extension("renamed.ndjson");
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        struct Cleanup<'a>([&'a Path; 2]);
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                for path in self.0 {
                    let _ = fs::remove_file(path);
                }
            }
        }
        let _cleanup = Cleanup([&path, &renamed]);
        let mut first = open_output(&path).unwrap();
        // Match capture-win's OpenOptions so the test covers both writers sharing a file.
        let mut second = OpenOptions::new()
            .create(true)
            .append(true)
            .write(true)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
            .open(&path)
            .unwrap();
        let mut reader = BufReader::new(File::open(&path).unwrap());

        let barrier = Barrier::new(2);
        thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                for seq in 0..32 {
                    write_json_line(&mut second, &("张三", seq)).unwrap();
                }
            });
            barrier.wait();
            for seq in 0..32 {
                write_json_line(&mut first, &("Alice Morgan", seq)).unwrap();
            }
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            assert!(line.ends_with('\n'));
            serde_json::from_str::<(String, u32)>(&line).unwrap();
        });

        fs::rename(&path, &renamed).unwrap();
        write_json_line(&mut second, &("项目 Alpha 群 (8)", 0)).unwrap();
        let actual: std::collections::BTreeSet<(String, u32)> =
            BufReader::new(File::open(&renamed).unwrap())
                .lines()
                .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
                .collect();
        let mut expected = std::collections::BTreeSet::new();
        for seq in 0..32 {
            expected.insert(("张三".to_owned(), seq));
            expected.insert(("Alice Morgan".to_owned(), seq));
        }
        expected.insert(("项目 Alpha 群 (8)".to_owned(), 0));
        assert_eq!(actual, expected);
        assert_eq!(fs::read_to_string(&renamed).unwrap().lines().count(), 65);
    }
}
