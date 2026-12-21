mod cli;

use std::{
    env,
    io::{self, Write},
    path::Path,
    process::ExitCode,
    time::Duration,
};

use anyhow::{Context, Result};
use serde::Serialize;
use typeriary::{
    compile::{CompileRange, CompileSettings, compile_memories_in_range},
    config::{GuiConfig, open_vault},
    daemon,
    doctor::run_doctor,
    mcp,
    store::MemoryStore,
};
use typeriary_poc_privacy_gateway::{
    compiler::SessionDiff,
    gateway::{InferenceBackend, MockBackend, OpenAiCompatBackend},
    queue::Queue,
    vault::Vault,
};

use cli::{
    Cli, Command, CompileOptions, GuiOptions, HELP, HudOptions, ReportFormat, RimeAction,
    VoiceAction,
};

fn main() -> ExitCode {
    let cli =
        Cli::parse(env::args_os().skip(1)).inspect_err(|_| eprintln!("Use --help for usage."));
    match cli.and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("typeriary: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let data_dir = cli.data_dir();
    let mut output = io::stdout().lock();
    match cli.command {
        Command::Help => write!(output, "{HELP}")?,
        Command::GenerateVaultKey => {
            writeln!(output, "{}", hex::encode(Vault::generate_key().as_ref()))?
        }
        Command::Daemon(options) => {
            drop(output);
            daemon::run(&data_dir, options)?;
        }
        Command::Gui(options) => {
            drop(output);
            run_gui(&data_dir, options)?;
        }
        Command::ImportNdjson(path) => {
            let mut store = MemoryStore::open(&data_dir)?;
            let stats = store.import_ndjson(&path)?;
            writeln!(output, "{}", serde_json::to_string_pretty(&stats)?)?;
        }
        Command::Stats => {
            let stats = MemoryStore::open(&data_dir)?.stats()?;
            if cli.json {
                return write_json(&mut output, &stats, true);
            }
            writeln!(output, "Stored commits: {}", stats.raw_commits)?;
            writeln!(output, "Active commits: {}", stats.active_commits)?;
            writeln!(output, "Contacts: {}", stats.peers.len())?;
            for app in stats.by_app {
                writeln!(
                    output,
                    "{}: {} active / {} stored",
                    app.app, app.active_count, app.raw_count
                )?;
            }
        }
        Command::Recall(options) => {
            let commits = MemoryStore::open(&data_dir)?.recall(
                &options.query,
                options.peer.as_deref(),
                options.app.as_deref(),
                options.limit,
            )?;
            if cli.json {
                return write_json(&mut output, &commits, true);
            }
            if commits.is_empty() {
                writeln!(output, "No matching memories.")?;
            }
            for commit in commits {
                writeln!(
                    output,
                    "{} ms | {} | {} | {}\n{}\n",
                    commit.timestamp_ms,
                    commit.app,
                    commit.peer_name.as_deref().unwrap_or("—"),
                    commit.window_title,
                    commit.text
                )?;
            }
        }
        Command::Compile(options) => run_compile(&data_dir, &options, &mut output)?,
        Command::Doctor => {
            let report = run_doctor(&data_dir);
            if cli.json {
                write_json(&mut output, &report, true)?;
            } else {
                for check in &report.checks {
                    writeln!(
                        output,
                        "{:?}  {}  {}",
                        check.status, check.name, check.summary
                    )?;
                    if let Some(fix) = &check.remediation {
                        writeln!(output, "    {fix}")?;
                    }
                }
            }
            anyhow::ensure!(report.ok, "doctor found a failed check");
        }
        Command::Mcp => {
            drop(output);
            mcp::run_stdio(&data_dir)?;
        }
        Command::Rime(action) => write_json(&mut output, &run_rime(&data_dir, action)?, cli.json)?,
        Command::Voice(action) => write_json(&mut output, &run_voice(&data_dir, action)?, cli.json)?,
        Command::VaultList => write_json(
            &mut output,
            &open_vault(&data_dir)?.list_entities()?,
            cli.json,
        )?,
        Command::VaultRegister {
            kind,
            canonical,
            aliases,
        } => {
            let token = open_vault(&data_dir)?.register(
                kind.context("missing entity kind")?,
                &canonical,
                &aliases.iter().map(String::as_str).collect::<Vec<_>>(),
            )?;
            if cli.json {
                write_json(&mut output, &token, true)?;
            } else {
                writeln!(output, "{token}")?;
            }
        }
        Command::VaultForget(selector) => write_json(
            &mut output,
            &open_vault(&data_dir)?.forget(&selector)?,
            cli.json,
        )?,
        Command::ConfigShow => {
            write_json(&mut output, &GuiConfig::load(&data_dir)?.public(), cli.json)?
        }
        Command::ConfigSet(update) => {
            let config = GuiConfig::load(&data_dir)?.updated(*update)?;
            config.save(&data_dir)?;
            write_json(&mut output, &config.public(), cli.json)?;
        }
        Command::MemoryDelete(id) => write_json(
            &mut output,
            &MemoryStore::open(&data_dir)?.delete_commit(id)?,
            cli.json,
        )?,
        Command::MemoryPurge(days) => write_json(
            &mut output,
            &MemoryStore::open(&data_dir)?
                .purge_older_than_days(days.context("missing retention period")?)?,
            cli.json,
        )?,
        Command::Hud(options) => {
            drop(output);
            run_hud(&data_dir, options)?;
        }
    }
    Ok(())
}

fn write_json(output: &mut impl Write, value: &impl Serialize, compact: bool) -> Result<()> {
    if compact {
        serde_json::to_writer(&mut *output, value)?;
    } else {
        serde_json::to_writer_pretty(&mut *output, value)?;
    }
    writeln!(output)?;
    Ok(())
}

#[cfg(windows)]
fn run_rime_setup_job(
    dir: &Path,
    action: typeriary::rime_setup::RimeSetupAction,
) -> Result<serde_json::Value> {
    use typeriary::rime_setup::RimeInstallManager;
    let manager = RimeInstallManager::default();
    manager.start(action, vec![], GuiConfig::load(dir)?.rime_fuzzy)?;
    loop {
        let state = manager.state();
        if !state.running {
            if let Some(error) = state.error {
                anyhow::bail!("{error}");
            }
            return Ok(serde_json::to_value(state)?);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(windows)]
fn run_rime(dir: &Path, action: RimeAction) -> Result<serde_json::Value> {
    use typeriary::rime_setup::{self, RimeSetupAction};
    Ok(match action {
        RimeAction::Status => {
            serde_json::to_value(rime_setup::detect_rime_status(&Default::default()))?
        }
        RimeAction::Deploy => serde_json::to_value(rime_setup::deploy_plugin(
            &[],
            &GuiConfig::load(dir)?.rime_fuzzy,
        )?)?,
        RimeAction::Uninstall => serde_json::to_value(rime_setup::uninstall_plugin()?)?,
        RimeAction::InstallIce => run_rime_setup_job(dir, RimeSetupAction::InstallRimeIce)?,
        RimeAction::InstallGrammar => run_rime_setup_job(dir, RimeSetupAction::InstallGrammar)?,
    })
}

#[cfg(not(windows))]
fn run_rime(_: &Path, _: RimeAction) -> Result<serde_json::Value> {
    anyhow::bail!("rime commands are available only on Windows")
}

#[cfg(windows)]
fn run_voice(dir: &Path, action: VoiceAction) -> Result<serde_json::Value> {
    use typeriary::voice_asr::{self, LocalAsrEngine};
    Ok(match action {
        VoiceAction::Status => serde_json::to_value(voice_asr::detect_voice_status(dir))?,
        VoiceAction::Install => {
            let status = voice_asr::install_voice_assets(dir, &|line| {
                eprintln!("{line}");
            })?;
            serde_json::to_value(status)?
        }
        VoiceAction::Check => serde_json::to_value(LocalAsrEngine::self_check(dir)?)?,
    })
}

#[cfg(not(windows))]
fn run_voice(_: &Path, _: VoiceAction) -> Result<serde_json::Value> {
    anyhow::bail!("voice commands are available only on Windows")
}

#[cfg(windows)]
fn run_gui(data_dir: &Path, options: GuiOptions) -> Result<()> {
    typeriary::gui_window::run(data_dir, options.no_daemon, options.browser)
}

#[cfg(not(windows))]
fn run_gui(_: &Path, options: GuiOptions) -> Result<()> {
    let _ = (options.no_daemon, options.browser);
    anyhow::bail!("gui is available only on Windows")
}

fn run_compile(data_dir: &Path, options: &CompileOptions, output: &mut impl Write) -> Result<()> {
    let range = CompileRange::resolve(options.range, options.since_ms, options.until_ms)?;
    let remote = &options.remote;
    let loaded_config = if options.use_config && remote.endpoint.is_none() {
        Some(GuiConfig::load(data_dir)?)
    } else {
        None
    };
    let backend: Box<dyn InferenceBackend> = match (&remote.endpoint, &remote.model) {
        (Some(endpoint), Some(model)) => Box::new(OpenAiCompatBackend::new(
            endpoint,
            remote.api_key.as_ref().map(|key| key.as_str()),
            model,
            remote.timeout.unwrap_or(Duration::from_secs(30)),
            remote.health_url.as_deref(),
        )?),
        _ => match &loaded_config {
            Some(cfg) => cfg.analysis_backend()?,
            None => Box::new(MockBackend::default()),
        },
    };
    let custom_prompt = loaded_config
        .as_ref()
        .and_then(|cfg| cfg.prompts.for_perspective(options.perspective));
    let lease_ms = loaded_config
        .as_ref()
        .map(|cfg| cfg.timeout_secs.saturating_add(60).saturating_mul(1000) as i64);
    let store = MemoryStore::open(data_dir)?;
    let mut vault = open_vault(data_dir)?;
    let mut queue =
        Queue::open(data_dir.join("queue.sqlite3")).context("open compilation queue")?;
    let report = compile_memories_in_range(
        &store,
        &mut vault,
        &mut queue,
        backend.as_ref(),
        CompileSettings {
            perspective: options.perspective,
            range,
            register_peers: options.register_peers,
            custom_prompt,
            lease_ms,
        },
        |diff| {
            if options.audit {
                write_audit(&mut io::stderr().lock(), diff)?;
            }
            Ok(())
        },
    )?;
    match options.format {
        ReportFormat::Markdown => write!(output, "{}", report.report_markdown)?,
        ReportFormat::Json => writeln!(output, "{}", report.report_json)?,
    }
    Ok(())
}

fn write_audit(output: &mut impl Write, diff: &[SessionDiff]) -> Result<()> {
    writeln!(output, "Outbound Privacy Diff (local)")?;
    writeln!(
        output,
        "session\tbytes\toriginal_span\tmasked_token\trule_source"
    )?;
    for row in diff {
        let hit = &row.hit;
        let original = if hit.rule_source.is_secret() {
            "[credential hidden]"
        } else {
            &hit.original_span
        };
        writeln!(
            output,
            "{}\t{}..{}\t{}\t{}\t{}",
            row.session_index,
            hit.start_byte,
            hit.end_byte,
            serde_json::to_string(original)?,
            hit.masked_token,
            serde_json::to_string(&hit.rule_source)?.trim_matches('"')
        )?;
    }
    Ok(())
}

#[cfg(windows)]
fn load_hud_recall_store(
    data_dir: &Path,
    limit: usize,
) -> Result<typeriary_poc_hud_win::recall_store::RecallStore> {
    use typeriary_poc_hud_win::recall_store::RecallStore;

    let memories = MemoryStore::open(data_dir)?.to_hud_recall_store(limit)?;
    Ok(if memories.is_empty() {
        RecallStore::from_memories(Vec::new())
    } else {
        memories
    })
}

#[cfg(windows)]
fn run_hud(data_dir: &Path, options: HudOptions) -> Result<()> {
    use typeriary_poc_hud_win::win_hud::run_daemon_with_store;

    let memories = load_hud_recall_store(data_dir, options.limit)?;
    run_daemon_with_store(&options.hotkey, memories).map_err(|error| anyhow::anyhow!("{error}"))
}

#[cfg(not(windows))]
fn run_hud(_: &Path, _: HudOptions) -> Result<()> {
    anyhow::bail!("hud is available only on Windows");
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn hud_with_empty_store_does_not_load_demo_personas() -> Result<()> {
        let dir = tempfile_scratch()?;
        let store = load_hud_recall_store(&dir.0, 200)?;
        assert!(store.is_empty());
        assert_eq!(store.len(), 0);
        Ok(())
    }

    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tempfile_scratch() -> Result<TempDir> {
        let unique = format!(
            "typeriary-main-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        );
        let path = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&path)?;
        Ok(TempDir(path))
    }
}
