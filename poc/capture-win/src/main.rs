#[cfg(any(windows, test))]
mod output;

#[cfg(windows)]
use output::{NdjsonWriter, Output, OutputEvent};
#[cfg(windows)]
use std::{
    env,
    ffi::OsString,
    fs, io,
    path::PathBuf,
    thread,
    time::{Duration, SystemTime},
};
#[cfg(windows)]
use typeriary_poc_capture_win::{
    adapter::Adapters,
    core::{Access, InputSensor, SensorError},
    diff::CommitEngine,
    win_sensor::{SensorMode, WindowsSensor},
};

#[cfg(windows)]
const USAGE: &str = "Usage:
  typeriary-poc-capture-win --live [--adapters FILE] [--delay-ms N] [--out FILE [--quiet]]
  typeriary-poc-capture-win --inspect-focus [--watch] [--adapters FILE] [--delay-ms N] [--out FILE [--quiet]]

  --out FILE  Append UTF-8 NDJSON to FILE and create any missing parent directories.
  --quiet     Write only to FILE. Requires --out.";

#[cfg(windows)]
struct Options {
    mode: SensorMode,
    watch: bool,
    adapters: Option<PathBuf>,
    delay: Duration,
    out: Option<PathBuf>,
    quiet: bool,
}

#[cfg(windows)]
impl Options {
    fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Option<Self>, SensorError> {
        let mut mode = None;
        let mut watch = false;
        let mut adapters = None;
        let mut delay = Duration::ZERO;
        let mut out = None;
        let mut quiet = false;
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("--help" | "-h") => return Ok(None),
                Some("--live") if mode.is_none() => mode = Some(SensorMode::Live),
                Some("--inspect-focus") if mode.is_none() => mode = Some(SensorMode::Inspect),
                Some("--watch") => watch = true,
                Some("--adapters") => {
                    adapters = Some(
                        args.next()
                            .ok_or_else(|| usage_error("--adapters requires a file"))?
                            .into(),
                    );
                }
                Some("--delay-ms") => {
                    let millis = args
                        .next()
                        .and_then(|value| value.to_str()?.parse::<u64>().ok())
                        .ok_or_else(|| usage_error("--delay-ms requires an unsigned integer"))?;
                    delay = Duration::from_millis(millis);
                }
                Some("--out") => {
                    out = Some(
                        args.next()
                            .filter(|path| {
                                !path.is_empty() && !path.as_encoded_bytes().starts_with(b"-")
                            })
                            .ok_or_else(|| usage_error("--out requires a file"))?
                            .into(),
                    );
                }
                Some("--quiet") => quiet = true,
                _ => return Err(usage_error("unknown argument or multiple modes")),
            }
        }
        let mode = mode.ok_or_else(|| usage_error("select --live or --inspect-focus"))?;
        if watch && matches!(mode, SensorMode::Live) {
            return Err(usage_error("--watch is only used with --inspect-focus"));
        }
        if quiet && out.is_none() {
            return Err(usage_error("--quiet requires --out"));
        }
        Ok(Some(Self {
            mode,
            watch,
            adapters,
            delay,
            out,
            quiet,
        }))
    }
}

#[cfg(windows)]
fn usage_error(message: &str) -> SensorError {
    io::Error::new(io::ErrorKind::InvalidInput, format!("{message}\n{USAGE}")).into()
}

#[cfg(windows)]
fn run() -> Result<(), SensorError> {
    let Some(options) = Options::parse(env::args_os().skip(1))? else {
        println!("{USAGE}");
        return Ok(());
    };
    let adapters = match options.adapters {
        Some(path) => Adapters::from_json(&fs::read_to_string(path)?)?,
        None => Adapters::built_in()?,
    };
    let mut output = NdjsonWriter::open(
        options.out.as_deref(),
        (!options.quiet).then(|| io::stdout().lock()),
    )?;
    thread::sleep(options.delay);
    let sensor = WindowsSensor::start(options.mode, adapters)?;
    let mut previous_context = None;
    let mut previous_inspection = None;
    let mut engine = CommitEngine::new(Duration::from_secs(2), Duration::from_secs(300));

    loop {
        let Some(event) = sensor.recv_timeout(Duration::from_secs(1))? else {
            continue;
        };
        let received_at = SystemTime::now();
        let changed = previous_context.as_ref() != Some(&event.context);
        match options.mode {
            SensorMode::Inspect => {
                if changed || previous_inspection != event.inspection {
                    output.write(Output::new(
                        OutputEvent::Focus {
                            context: &event.context,
                            inspection: event.inspection.as_ref(),
                            is_password: (event.context.access == Access::BlockedPassword)
                                .then_some(true),
                        },
                        received_at,
                    ))?;
                }
                if !options.watch {
                    return Ok(());
                }
                previous_inspection = event.inspection;
                previous_context = Some(event.context);
            }
            SensorMode::Live => {
                let next_context = changed.then(|| event.context.clone());
                if let Some(commit) = engine.ingest(event) {
                    output.write(Output::new(OutputEvent::Commit(&commit), received_at))?;
                }
                if let Some(context) = next_context {
                    output.write(Output::new(OutputEvent::Context(&context), received_at))?;
                    previous_context = Some(context);
                }
            }
        }
    }
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("Live capture and focus inspection require Windows 10 or 11.");
    std::process::ExitCode::FAILURE
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Option<Options>, SensorError> {
        Options::parse(args.iter().map(OsString::from))
    }

    #[test]
    fn parses_optional_output_in_both_modes() {
        let live = parse(&["--live"]).unwrap().unwrap();
        assert!(matches!(live.mode, SensorMode::Live));
        assert!(live.out.is_none());
        assert!(!live.quiet);

        let live = parse(&["--live", "--out", "log files/live.ndjson"])
            .unwrap()
            .unwrap();
        assert_eq!(live.out, Some(PathBuf::from("log files/live.ndjson")));
        assert!(!live.quiet);

        let inspect = parse(&[
            "--inspect-focus",
            "--watch",
            "--quiet",
            "--out",
            "focus.ndjson",
        ])
        .unwrap()
        .unwrap();
        assert!(matches!(inspect.mode, SensorMode::Inspect));
        assert!(inspect.watch);
        assert_eq!(inspect.out, Some(PathBuf::from("focus.ndjson")));
        assert!(inspect.quiet);
    }

    #[test]
    fn rejects_invalid_output_arguments() {
        for (args, message) in [
            (&["--live", "--quiet"][..], "--quiet requires --out"),
            (&["--inspect-focus", "--quiet"], "--quiet requires --out"),
            (&["--live", "--out"], "--out requires a file"),
            (&["--live", "--out", ""], "--out requires a file"),
            (&["--live", "--out", "--quiet"], "--out requires a file"),
        ] {
            let Err(error) = parse(args) else {
                panic!("accepted invalid arguments: {args:?}");
            };
            assert_eq!(error.to_string(), format!("{message}\n{USAGE}"));
        }
    }
}
