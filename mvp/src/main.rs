mod cli;

use std::{
    env,
    io::{self, Write},
    path::Path,
    process::ExitCode,
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use typeriary::{compile::compile_memories, daemon, store::MemoryStore};
use typeriary_poc_privacy_gateway::{
    compiler::SessionDiff,
    gateway::{InferenceBackend, MockBackend, OpenAiCompatBackend},
    queue::Queue,
    vault::Vault,
};
use zeroize::Zeroizing;

use cli::{Cli, Command, CompileOptions, GuiOptions, HELP, HudOptions, ReportFormat};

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
        Command::Hud(options) => {
            drop(output);
            run_hud(&data_dir, options)?;
        }
    }
    Ok(())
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
    let encoded = Zeroizing::new(env::var("TYPERIARY_VAULT_KEY").map_err(|error| match error {
        env::VarError::NotPresent => anyhow!(
            "TYPERIARY_VAULT_KEY is required. Use generate-vault-key to create a key for a new vault."
        ),
        env::VarError::NotUnicode(_) => anyhow!("TYPERIARY_VAULT_KEY must contain 64 hex digits"),
    })?);
    let mut key = Zeroizing::new([0u8; 32]);
    hex::decode_to_slice(encoded.as_bytes(), key.as_mut())
        .map_err(|_| anyhow!("TYPERIARY_VAULT_KEY must contain 64 hex digits"))?;
    let remote = &options.remote;
    let backend: Box<dyn InferenceBackend> = match (&remote.endpoint, &remote.model) {
        (Some(endpoint), Some(model)) => Box::new(OpenAiCompatBackend::new(
            endpoint,
            remote.api_key.as_ref().map(|key| key.as_str()),
            model,
            remote.timeout.unwrap_or(Duration::from_secs(30)),
            remote.health_url.as_deref(),
        )?),
        _ => Box::new(MockBackend::default()),
    };
    let store = MemoryStore::open(data_dir)?;
    let mut vault =
        Vault::open(data_dir.join("vault.sqlite3"), &key).context("open local vault")?;
    let mut queue =
        Queue::open(data_dir.join("queue.sqlite3")).context("open compilation queue")?;
    let report = compile_memories(
        &store,
        &mut vault,
        &mut queue,
        backend.as_ref(),
        options.perspective,
        options.register_peers,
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
fn run_hud(data_dir: &Path, options: HudOptions) -> Result<()> {
    use typeriary_poc_hud_win::{recall_store::RecallStore, win_hud::run_daemon_with_store};

    let mut memories = MemoryStore::open(data_dir)?.to_hud_recall_store(options.limit)?;
    if memories.is_empty() {
        eprintln!("No active memories yet. The /recall HUD will use sample memories.");
        memories = RecallStore::default();
    }
    run_daemon_with_store(&options.hotkey, memories).map_err(|error| anyhow!("{error}"))
}

#[cfg(not(windows))]
fn run_hud(_: &Path, _: HudOptions) -> Result<()> {
    anyhow::bail!("hud is available only on Windows");
}
