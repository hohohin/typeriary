#![cfg_attr(windows, windows_subsystem = "windows")]

use std::{env, ffi::OsString, path::PathBuf, process::ExitCode};

use anyhow::{Result, anyhow, bail, ensure};

const HELP: &str = "Usage: typeriary-gui [--data-dir DIR] [--no-daemon] [--browser]

  --data-dir DIR  Use DIR for local data. Defaults to %USERPROFILE%\\.typeriary
                  or .typeriary.
  --no-daemon     Open without starting background capture.
  --browser       Open the control panel in the default browser.
  --help, -h      Show this help.";

#[derive(Debug, Default, PartialEq, Eq)]
struct Options {
    data_dir: Option<PathBuf>,
    no_daemon: bool,
    browser: bool,
}

impl Options {
    // None requests help instead of launching the control panel.
    fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Option<Self>> {
        let mut options = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("--help" | "-h") => return Ok(None),
                Some("--data-dir") => {
                    ensure!(
                        options.data_dir.is_none(),
                        "--data-dir was provided more than once"
                    );
                    let value = args
                        .next()
                        .filter(|value| {
                            !value.is_empty()
                                && !value
                                    .to_str()
                                    .is_some_and(|text| text.starts_with("--") || text == "-h")
                        })
                        .ok_or_else(|| anyhow!("--data-dir requires a value"))?;
                    options.data_dir = Some(value.into());
                }
                Some("--no-daemon") => {
                    ensure!(
                        !options.no_daemon,
                        "--no-daemon was provided more than once"
                    );
                    options.no_daemon = true;
                }
                Some("--browser") => {
                    ensure!(!options.browser, "--browser was provided more than once");
                    options.browser = true;
                }
                Some("--") => {
                    ensure!(
                        args.next().is_none(),
                        "typeriary-gui does not take positional arguments"
                    );
                    break;
                }
                Some(flag) if flag.starts_with('-') && flag != "-" => {
                    bail!("unknown option {}", flag.split('=').next().unwrap_or(flag));
                }
                _ => bail!("typeriary-gui does not take positional arguments"),
            }
        }
        Ok(Some(options))
    }
}

fn main() -> ExitCode {
    let options =
        Options::parse(env::args_os().skip(1)).map_err(|error| anyhow!("{error:#}\n\n{HELP}"));
    match options.and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            show_message(&format!("{error:#}"), true);
            ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn run(options: Option<Options>) -> Result<()> {
    let Some(options) = options else {
        show_message(HELP, false);
        return Ok(());
    };
    let data_dir = options.data_dir.unwrap_or_else(|| {
        env::var_os("USERPROFILE")
            .filter(|value| !value.is_empty())
            .map_or_else(
                || PathBuf::from(".typeriary"),
                |home| PathBuf::from(home).join(".typeriary"),
            )
    });
    typeriary::gui_window::run(&data_dir, options.no_daemon, options.browser)
}

#[cfg(not(windows))]
fn run(_: Option<Options>) -> Result<()> {
    bail!("typeriary-gui is available only on Windows")
}

#[cfg(windows)]
fn show_message(text: &str, error: bool) {
    use windows::{
        Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MessageBoxW},
        core::{PCWSTR, w},
    };

    let text: Vec<_> = text.encode_utf16().chain([0]).collect();
    let icon = if error {
        MB_ICONERROR
    } else {
        MB_ICONINFORMATION
    };
    // The string stays null-terminated and valid until the dialog closes.
    unsafe { MessageBoxW(None, PCWSTR(text.as_ptr()), w!("Typeriary"), MB_OK | icon) };
}

#[cfg(not(windows))]
fn show_message(text: &str, _: bool) {
    eprintln!("{text}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Option<Options>> {
        Options::parse(args.iter().map(OsString::from))
    }

    #[test]
    fn defaults_to_no_option_overrides() {
        assert_eq!(
            parse(&[]).unwrap(),
            Some(Options {
                data_dir: None,
                no_daemon: false,
                browser: false,
            })
        );
    }

    #[test]
    fn parses_options_in_any_order() {
        for args in [
            ["--data-dir", "测试 data", "--no-daemon", "--browser"],
            ["--browser", "--data-dir", "测试 data", "--no-daemon"],
            ["--browser", "--no-daemon", "--data-dir", "测试 data"],
        ] {
            assert_eq!(
                parse(&args).unwrap(),
                Some(Options {
                    data_dir: Some("测试 data".into()),
                    no_daemon: true,
                    browser: true,
                })
            );
        }
    }

    #[test]
    fn recognizes_help() {
        assert_eq!(parse(&["--help"]).unwrap(), None);
        assert_eq!(parse(&["--no-daemon", "-h"]).unwrap(), None);
    }

    #[test]
    fn rejects_invalid_arguments() {
        for (args, expected) in [
            (&["--bogus"][..], "unknown option --bogus"),
            (
                &["--browser", "extra"],
                "typeriary-gui does not take positional arguments",
            ),
            (
                &["--", "--browser"],
                "typeriary-gui does not take positional arguments",
            ),
            (&["--data-dir"], "--data-dir requires a value"),
            (&["--data-dir", ""], "--data-dir requires a value"),
            (&["--data-dir", "--browser"], "--data-dir requires a value"),
            (&["--data-dir", "-h"], "--data-dir requires a value"),
            (
                &["--data-dir", "first", "--browser", "--data-dir", "second"],
                "--data-dir was provided more than once",
            ),
            (
                &["--no-daemon", "--no-daemon"],
                "--no-daemon was provided more than once",
            ),
            (
                &["--browser", "--browser"],
                "--browser was provided more than once",
            ),
        ] {
            let error = parse(args).unwrap_err();
            assert_eq!(error.to_string(), expected, "{args:?}");
        }
    }
}
