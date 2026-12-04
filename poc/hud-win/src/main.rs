use std::process::ExitCode;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("typeriary-poc-hud-win: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(windows)]
    return typeriary_poc_hud_win::win_hud::run(std::env::args().skip(1));

    #[cfg(not(windows))]
    Err("The native HUD requires Windows 10/11".into())
}
