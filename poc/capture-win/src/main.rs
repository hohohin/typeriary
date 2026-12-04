#[cfg(windows)]
use serde::Serialize;
#[cfg(windows)]
use std::{
    env, fs,
    io::{self, Write},
    path::PathBuf,
    thread,
    time::Duration,
};
#[cfg(windows)]
use typeriary_poc_capture_win::{
    adapter::Adapters,
    core::{Access, CapturedCommit, ContextSnapshot, FocusInspection, InputSensor, SensorError},
    diff::CommitEngine,
    win_sensor::{SensorMode, WindowsSensor},
};

#[cfg(windows)]
const USAGE: &str = "+Usage:
  typeriary-poc-capture-win --live [--adapters FILE] [--delay-ms N]
  typeriary-poc-capture-win --inspect-focus [--watch] [--adapters FILE] [--delay-ms N]";

#[cfg(windows)]
struct Options {
    mode: SensorMode,
    watch: bool,
    adapters: Option<PathBuf>,
    delay: Duration,
}

#[cfg(windows)]
impl Options {
    fn parse() -> Result<Option<Self>, SensorError> {
        let mut args = env::args_os().skip(1);
        let mut mode = None;
        let mut watch = false;
        let mut adapters = None;
        let mut delay = Duration::ZERO;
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
                _ => return Err(usage_error("unknown argument or multiple modes")),
            }
        }
        let mode = mode.ok_or_else(|| usage_error("select --live or --inspect-focus"))?;
        if watch && matches!(mode, SensorMode::Live) {
            return Err(usage_error("--watch is only used with --inspect-focus"));
        }
        Ok(Some(Self {
            mode,
            watch,
            adapters,
            delay,
        }))
    }
}

#[cfg(windows)]
fn usage_error(message: &str) -> SensorError {
    io::Error::new(io::ErrorKind::InvalidInput, format!("{message}\n{USAGE}")).into()
}

#[cfg(windows)]
#[derive(Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
enum Output<'a> {
    Context(&'a ContextSnapshot),
    Commit(&'a CapturedCommit),
    Focus {
        context: &'a ContextSnapshot,
        inspection: Option<&'a FocusInspection>,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_password: Option<bool>,
    },
}

#[cfg(windows)]
fn print(output: Output<'_>, stdout: &mut impl Write) -> Result<(), SensorError> {
    let mut line = serde_json::to_vec(&output)?;
    line.push(b'\n');
    stdout.write_all(&line)?;
    stdout.flush()?;
    Ok(())
}

#[cfg(windows)]
fn run() -> Result<(), SensorError> {
    let Some(options) = Options::parse()? else {
        println!("{USAGE}");
        return Ok(());
    };
    let adapters = match options.adapters {
        Some(path) => Adapters::from_json(&fs::read_to_string(path)?)?,
        None => Adapters::built_in()?,
    };
    thread::sleep(options.delay);
    let sensor = WindowsSensor::start(options.mode, adapters)?;
    let mut stdout = io::stdout().lock();
    let mut previous_context = None;
    let mut previous_inspection = None;
    let mut engine = CommitEngine::new(Duration::from_secs(2), Duration::from_secs(300));

    loop {
        let Some(event) = sensor.recv_timeout(Duration::from_secs(1))? else {
            continue;
        };
        let changed = previous_context.as_ref() != Some(&event.context);
        match options.mode {
            SensorMode::Inspect => {
                if changed || previous_inspection != event.inspection {
                    print(
                        Output::Focus {
                            context: &event.context,
                            inspection: event.inspection.as_ref(),
                            is_password: (event.context.access == Access::BlockedPassword)
                                .then_some(true),
                        },
                        &mut stdout,
                    )?;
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
                    print(Output::Commit(&commit), &mut stdout)?;
                }
                if let Some(context) = next_context {
                    print(Output::Context(&context), &mut stdout)?;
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
