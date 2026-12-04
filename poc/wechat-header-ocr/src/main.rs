mod crop;
mod ocr;
mod probe;
mod window;

use std::env;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use windows::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::core::Error;

use crate::crop::{HeaderCropConfig, Rect, hash_bgra};
use crate::ocr::{Header, Ocr, normalize_peer_name};
use crate::window::{DEFAULT_PROCESS, Window, find_window};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const USAGE: &str = "typeriary-poc-wechat-ocr
  --probe-msaa [--process weixin.exe]
  --once [--process weixin.exe] [--left-ratio 0.30] [--height-dip 64] [--right-inset-dip 140]
  --watch-header [--process weixin.exe] [--interval-ms 400] [--out FILE]
  --help";

#[derive(PartialEq)]
enum Mode {
    Probe,
    Once,
    Watch,
}

struct Args {
    mode: Mode,
    process: String,
    config: HeaderCropConfig,
    interval: Duration,
    out: Option<PathBuf>,
}

fn parse_args(mode: &str, mut values: impl Iterator<Item = OsString>) -> Result<Args> {
    let mode = match mode {
        "--probe-msaa" => Mode::Probe,
        "--once" => Mode::Once,
        "--watch-header" => Mode::Watch,
        _ => return Err(format!("Unknown mode {mode:?}\n{USAGE}").into()),
    };
    let mut args = Args {
        mode,
        process: DEFAULT_PROCESS.to_owned(),
        config: HeaderCropConfig::default(),
        interval: Duration::from_millis(400),
        out: None,
    };
    let mut seen = Vec::new();
    while let Some(flag) = values.next() {
        let flag = flag
            .into_string()
            .map_err(|_| "Option names must be Unicode")?;
        if seen.contains(&flag) {
            return Err(format!("Duplicate option {flag}").into());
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
            "--left-ratio" if args.mode == Mode::Once => {
                let ratio = as_text()?.parse()?;
                if !(0.0..1.0).contains(&ratio) {
                    return Err("--left-ratio must be at least 0 and less than 1".into());
                }
                args.config.left_ratio = ratio;
            }
            "--height-dip" if args.mode == Mode::Once => {
                args.config.height_dip = as_text()?.parse()?;
                if args.config.height_dip == 0 {
                    return Err("--height-dip must be positive".into());
                }
            }
            "--right-inset-dip" if args.mode == Mode::Once => {
                args.config.right_inset_dip = as_text()?.parse()?
            }
            "--interval-ms" if args.mode == Mode::Watch => {
                let ms = as_text()?.parse()?;
                if ms == 0 {
                    return Err("--interval-ms must be positive".into());
                }
                args.interval = Duration::from_millis(ms);
            }
            "--out" if args.mode == Mode::Watch => args.out = Some(PathBuf::from(value)),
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
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    writer.write_all(&line)?;
    writer.flush()?;
    Ok(())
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

fn read_header(ocr: &Ocr, window: Window, header: &Header) -> Result<HeaderRecord> {
    let width = header.rect.width().ok_or("Invalid OCR width")?;
    let height = header.rect.height().ok_or("Invalid OCR height")?;
    let timestamp_ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let started = Instant::now();
    let raw_ocr = ocr.recognize(&header.pixels, width, height)?;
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

#[derive(PartialEq)]
struct FrameKey {
    pid: u32,
    window_id: usize,
    width: i32,
    height: i32,
    hash: u64,
}

fn watch(args: Args) -> Result<()> {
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
    // GetWindowRect and the window DC must use physical coordinates on every monitor.
    if unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
        .0
        .is_null()
    {
        return Err(Error::from_win32().into());
    }
    match args.mode {
        Mode::Probe => probe::run(&args.process),
        Mode::Once => once(&args.process, args.config),
        Mode::Watch => watch(args),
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
        let mut second = open_output(&path).unwrap();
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
