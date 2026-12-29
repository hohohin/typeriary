use std::{
    collections::BTreeSet,
    env,
    ffi::{OsStr, OsString},
    io::BufRead,
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::Value;
use typeriary::{
    compile::CompileWindow,
    config::{BuiltinPreset, ConfigUpdate},
    daemon::DaemonOptions,
    local_llm::BackendKind,
};
use typeriary_poc_privacy_gateway::{compiler::Perspective, vault::EntityKind};
use zeroize::Zeroizing;

pub(crate) const HELP: &str = "Typeriary local capture and memory

Usage: typeriary [--data-dir DIR] <command> [options]

  generate-vault-key     Print a key for TYPERIARY_VAULT_KEY
  daemon                 Capture in the background on Windows (Ctrl+C to stop)
    [--ndjson-log FILE] [--disable-wechat]
  gui                    Open the Windows desktop control panel
    [--no-daemon] [--browser]
  import-ndjson FILE     Import a capture log into SQLite
  stats [--json]         Show stored and active commits, applications and peers
  recall [QUERY]         Search active memories. Provide a query, --peer or --app
    [--peer NAME] [--app APP] [--limit N] [--json]
  compile                Compile active memories through the privacy gateway
    [--perspective daily|weekly|handoff] [--audit] [--format markdown|json]
    [--range all|today|last_7_days] [--since-ms N] [--until-ms N] [--use-config]
    [--register-peers] [--endpoint URL --model MODEL
    [--api-key-stdin] [--health-url URL] [--timeout-secs N]]
  llm status|install|import|discover|unload
    [--preset qwen3.5-9b|qwen3.5-4b] [--backend cuda-13.5|cuda-12.4|vulkan|cpu]
    [--path PATH] [--llm-root DIR] [--json]
  hud                    Open the Windows /recall HUD (Ctrl+C to stop)
    [--hotkey CHORD] [--limit N]
  doctor [--json]
  rime status|deploy|uninstall|install-ice|install-grammar|setup-all [--no-grammar]|repair-weasel [--no-deploy] [--json]
  voice status|install|check [--json]
  vault list [--json]
  vault register --kind person|project CANONICAL [--alias A]... [--json]
  vault forget SELECTOR [--json]
  config show [--json]
  config set JSON_PATCH [--expected-revision N] [--json]
  memory delete ID [--json]
  memory purge --older-than-days N [--json]
  mcp                    Serve MCP requests over stdin/stdout

--data-dir DIR may also follow the command. Defaults to %USERPROFILE%\\.typeriary
or .typeriary. Recall defaults to 20 matches; HUD defaults to 200 memories and
Alt+Shift+Space. Compilation defaults to a daily Markdown report and uses an
offline mock unless --use-config or an explicit endpoint and model are provided.
Plaintext --api-key and plaintext api_key in config set patches are rejected;
use DPAPI-protected saved credentials or --api-key-stdin for temporary keys.
";

const MAX_API_KEY_STDIN_BYTES: usize = 4096;

pub(crate) const REMOVED_API_KEY_FLAG_ERROR: &str = "plaintext --api-key has been removed for security; save credentials via the GUI/DPAPI store or pass a temporary key via --api-key-stdin";
const REJECTED_CONFIG_API_KEY_ERROR: &str = "plaintext api_key cannot be set via CLI JSON patch; configure credentials in the GUI/DPAPI store (use clear_api_key: true to remove a saved key)";

pub(crate) struct Cli {
    pub json: bool,
    pub data_dir: Option<PathBuf>,
    pub command: Command,
}

impl Cli {
    pub fn data_dir(&self) -> PathBuf {
        self.data_dir.clone().unwrap_or_else(|| {
            env::var_os("USERPROFILE")
                .filter(|value| !value.is_empty())
                .map_or_else(
                    || PathBuf::from(".typeriary"),
                    |home| PathBuf::from(home).join(".typeriary"),
                )
        })
    }
}

pub(crate) enum Command {
    Help,
    GenerateVaultKey,
    Daemon(DaemonOptions),
    Gui(GuiOptions),
    ImportNdjson(PathBuf),
    Stats,
    Doctor,
    Llm(LlmOptions),
    Rime(RimeAction),
    Voice(VoiceAction),
    VaultList,
    VaultRegister {
        kind: Option<EntityKind>,
        canonical: String,
        aliases: Vec<String>,
    },
    VaultForget(String),
    ConfigShow,
    ConfigSet {
        update: Box<ConfigUpdate>,
        expected_revision: Option<u64>,
    },
    MemoryDelete(i64),
    MemoryPurge(Option<u64>),
    Mcp,
    Recall(RecallOptions),
    Compile(CompileOptions),
    Hud(HudOptions),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum LlmAction {
    #[default]
    Status,
    Install,
    Import,
    Discover,
    Unload,
}

#[derive(Default)]
pub(crate) struct LlmOptions {
    pub action: LlmAction,
    pub preset: Option<BuiltinPreset>,
    pub backend: Option<BackendKind>,
    pub path: Option<PathBuf>,
    pub llm_root: Option<PathBuf>,
}

pub(crate) enum RimeAction {
    Status,
    Deploy,
    Uninstall,
    InstallIce,
    InstallGrammar,
    SetupAll { include_grammar: bool },
    RepairWeasel { redeploy: bool },
}

pub(crate) enum VoiceAction {
    Status,
    Install,
    Check,
}

#[derive(Default)]
pub(crate) struct GuiOptions {
    pub no_daemon: bool,
    pub browser: bool,
}

pub(crate) struct RecallOptions {
    pub query: String,
    pub peer: Option<String>,
    pub app: Option<String>,
    pub limit: usize,
}

impl Default for RecallOptions {
    fn default() -> Self {
        Self {
            query: String::new(),
            peer: None,
            app: None,
            limit: 20,
        }
    }
}

pub(crate) struct HudOptions {
    pub hotkey: String,
    pub limit: usize,
}

impl Default for HudOptions {
    fn default() -> Self {
        Self {
            hotkey: "Alt+Shift+Space".into(),
            limit: 200,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ReportFormat {
    #[default]
    Markdown,
    Json,
}

#[derive(Default)]
pub(crate) struct CompileOptions {
    pub range: CompileWindow,
    pub since_ms: Option<u64>,
    pub until_ms: Option<u64>,
    pub use_config: bool,
    pub perspective: Perspective,
    pub format: ReportFormat,
    pub audit: bool,
    pub register_peers: bool,
    pub remote: RemoteOptions,
}

#[derive(Default)]
pub(crate) struct RemoteOptions {
    pub endpoint: Option<String>,
    pub model: Option<String>,
    pub api_key_stdin: bool,
    pub health_url: Option<String>,
    pub timeout: Option<Duration>,
}

impl Cli {
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self> {
        let mut args = args.into_iter().peekable();
        let mut json = false;
        let mut data_dir = None;
        let mut first = args.next();
        while first.as_deref() == Some(OsStr::new("--data-dir")) {
            set_data_dir(&mut data_dir, &mut args)?;
            first = args.next();
        }
        let name = first
            .as_deref()
            .map(OsStr::to_str)
            .unwrap_or(Some("--help"))
            .ok_or_else(|| anyhow!("command must be valid Unicode"))?;
        if is_removed_api_key_flag(name) {
            bail!("{REMOVED_API_KEY_FLAG_ERROR}");
        }
        let mut command = match name {
            "--help" | "-h" => Command::Help,
            "generate-vault-key" => Command::GenerateVaultKey,
            "daemon" => Command::Daemon(DaemonOptions::default()),
            "gui" => Command::Gui(GuiOptions::default()),
            "import-ndjson" => Command::ImportNdjson(PathBuf::new()),
            "stats" => Command::Stats,
            "doctor" => Command::Doctor,
            "mcp" => Command::Mcp,
            "llm" | "rime" | "voice" | "vault" | "config" | "memory" => {
                while args.peek().is_some_and(|v| v == "--data-dir") {
                    args.next();
                    set_data_dir(&mut data_dir, &mut args)?;
                }
                let sub = args.next();
                if sub
                    .as_deref()
                    .and_then(OsStr::to_str)
                    .is_some_and(is_removed_api_key_flag)
                {
                    bail!("{REMOVED_API_KEY_FLAG_ERROR}");
                }
                match (name, sub.as_deref().and_then(OsStr::to_str)) {
                    (_, Some("--help" | "-h")) => Command::Help,
                    ("llm", Some("status")) => Command::Llm(LlmOptions {
                        action: LlmAction::Status,
                        ..Default::default()
                    }),
                    ("llm", Some("install")) => Command::Llm(LlmOptions {
                        action: LlmAction::Install,
                        ..Default::default()
                    }),
                    ("llm", Some("import")) => Command::Llm(LlmOptions {
                        action: LlmAction::Import,
                        ..Default::default()
                    }),
                    ("llm", Some("discover")) => Command::Llm(LlmOptions {
                        action: LlmAction::Discover,
                        ..Default::default()
                    }),
                    ("llm", Some("unload")) => Command::Llm(LlmOptions {
                        action: LlmAction::Unload,
                        ..Default::default()
                    }),
                    ("rime", Some("status")) => Command::Rime(RimeAction::Status),
                    ("rime", Some("deploy")) => Command::Rime(RimeAction::Deploy),
                    ("rime", Some("uninstall")) => Command::Rime(RimeAction::Uninstall),
                    ("rime", Some("install-ice")) => Command::Rime(RimeAction::InstallIce),
                    ("rime", Some("install-grammar")) => Command::Rime(RimeAction::InstallGrammar),
                    ("rime", Some("setup-all")) => Command::Rime(RimeAction::SetupAll {
                        include_grammar: true,
                    }),
                    ("rime", Some("repair-weasel")) => {
                        Command::Rime(RimeAction::RepairWeasel { redeploy: true })
                    }
                    ("voice", Some("status")) => Command::Voice(VoiceAction::Status),
                    ("voice", Some("install")) => Command::Voice(VoiceAction::Install),
                    ("voice", Some("check")) => Command::Voice(VoiceAction::Check),
                    ("vault", Some("list")) => Command::VaultList,
                    ("vault", Some("register")) => Command::VaultRegister {
                        kind: None,
                        canonical: String::new(),
                        aliases: Vec::new(),
                    },
                    ("vault", Some("forget")) => Command::VaultForget(String::new()),
                    ("config", Some("show")) => Command::ConfigShow,
                    ("config", Some("set")) => Command::ConfigSet {
                        update: Box::default(),
                        expected_revision: None,
                    },
                    ("memory", Some("delete")) => Command::MemoryDelete(0),
                    ("memory", Some("purge")) => Command::MemoryPurge(None),
                    _ => bail!("{name} requires a valid subcommand"),
                }
            }
            "recall" => Command::Recall(RecallOptions::default()),
            "compile" => Command::Compile(CompileOptions::default()),
            "hud" => Command::Hud(HudOptions::default()),
            _ => bail!("unknown command or option"),
        };
        if matches!(command, Command::Help) {
            return Ok(Self {
                data_dir,
                command,
                json,
            });
        }
        let mut seen = BTreeSet::new();
        let mut positional = None;
        let mut options = true;
        while let Some(arg) = args.next() {
            if options && arg == "--" {
                options = false;
                continue;
            }
            let flag = arg
                .to_str()
                .filter(|arg| options && arg.starts_with('-') && *arg != "-");
            let Some(flag) = flag else {
                ensure!(
                    matches!(
                        command,
                        Command::ImportNdjson(_)
                            | Command::Recall(_)
                            | Command::VaultRegister { .. }
                            | Command::VaultForget(_)
                            | Command::ConfigSet { .. }
                            | Command::MemoryDelete(_)
                    ),
                    "{name} does not take positional arguments"
                );
                ensure!(
                    positional.is_none(),
                    "{name} takes one argument. Quote values that contain spaces."
                );
                positional = Some(arg);
                continue;
            };
            // Reject removed plaintext --api-key (and --api-key=...) immediately without echoing any value.
            if is_removed_api_key_flag(flag) {
                bail!("{REMOVED_API_KEY_FLAG_ERROR}");
            }
            if matches!(flag, "--help" | "-h") {
                return Ok(Self {
                    data_dir,
                    json,
                    command: Command::Help,
                });
            }
            ensure!(
                flag == "--alias" || seen.insert(flag.to_owned()),
                "option was provided more than once"
            );
            match (&mut command, flag) {
                (_, "--data-dir") => set_data_dir(&mut data_dir, &mut args)?,
                (
                    Command::Doctor
                    | Command::Stats
                    | Command::Recall(_)
                    | Command::VaultList
                    | Command::VaultRegister { .. }
                    | Command::VaultForget(_)
                    | Command::ConfigShow
                    | Command::ConfigSet { .. }
                    | Command::MemoryDelete(_)
                    | Command::MemoryPurge(_)
                    | Command::Llm(_)
                    | Command::Rime(_)
                    | Command::Voice(_),
                    "--json",
                ) => json = true,
                (Command::Llm(opts), "--preset") => {
                    opts.preset = Some(parse_preset(&text(&mut args, flag)?)?);
                }
                (Command::Llm(opts), "--backend") => {
                    ensure!(
                        opts.action == LlmAction::Install,
                        "--backend is only valid with `llm install`"
                    );
                    opts.backend = Some(parse_backend(&text(&mut args, flag)?)?);
                }
                (Command::Llm(opts), "--path") => {
                    ensure!(
                        opts.action == LlmAction::Import,
                        "--path is only valid with `llm import`"
                    );
                    opts.path = Some(value(&mut args, flag)?.into());
                }
                (Command::Llm(opts), "--llm-root") => {
                    opts.llm_root = Some(value(&mut args, flag)?.into());
                }
                (
                    Command::ConfigSet {
                        expected_revision, ..
                    },
                    "--expected-revision",
                ) => {
                    *expected_revision = Some(
                        text(&mut args, flag)?
                            .parse::<u64>()
                            .context("--expected-revision must be a non-negative integer")?,
                    );
                }
                (Command::VaultRegister { kind, .. }, "--kind") => {
                    *kind = Some(match text(&mut args, flag)?.as_str() {
                        "person" => EntityKind::Person,
                        "project" => EntityKind::Project,
                        _ => bail!("--kind must be person or project"),
                    })
                }
                (Command::VaultRegister { aliases, .. }, "--alias") => {
                    aliases.push(text(&mut args, flag)?)
                }
                (Command::MemoryPurge(days), "--older-than-days") => {
                    *days = Some(
                        text(&mut args, flag)?
                            .parse()
                            .context("invalid number of days")?,
                    )
                }
                (Command::Daemon(config), "--ndjson-log") => {
                    config.ndjson_log = Some(value(&mut args, flag)?.into())
                }
                (Command::Daemon(config), "--disable-wechat") => config.disable_wechat = true,
                (Command::Gui(config), "--no-daemon") => config.no_daemon = true,
                (Command::Gui(config), "--browser") => config.browser = true,
                (Command::Recall(config), "--peer") => config.peer = Some(text(&mut args, flag)?),
                (Command::Recall(config), "--app") => config.app = Some(text(&mut args, flag)?),
                (Command::Recall(config), "--limit") => config.limit = limit(&mut args)?,
                (Command::Hud(config), "--hotkey") => config.hotkey = text(&mut args, flag)?,
                (Command::Hud(config), "--limit") => config.limit = limit(&mut args)?,
                (Command::Compile(config), "--perspective") => {
                    config.perspective = text(&mut args, flag)?.parse()?
                }
                (Command::Compile(config), "--format") => {
                    config.format = match text(&mut args, flag)?.as_str() {
                        "markdown" => ReportFormat::Markdown,
                        "json" => ReportFormat::Json,
                        _ => bail!("--format must be markdown or json"),
                    };
                }
                (Command::Compile(config), "--audit") => config.audit = true,
                (Command::Compile(config), "--range") => {
                    config.range = match text(&mut args, flag)?.as_str() {
                        "all" => CompileWindow::All,
                        "today" => CompileWindow::Today,
                        "last_7_days" => CompileWindow::Last7Days,
                        _ => bail!("--range must be all, today or last_7_days"),
                    }
                }
                (Command::Compile(config), "--since-ms") => {
                    config.since_ms = Some(
                        text(&mut args, flag)?
                            .parse()
                            .context("invalid --since-ms")?,
                    )
                }
                (Command::Compile(config), "--until-ms") => {
                    config.until_ms = Some(
                        text(&mut args, flag)?
                            .parse()
                            .context("invalid --until-ms")?,
                    )
                }
                (Command::Compile(config), "--use-config") => config.use_config = true,
                (Command::Rime(RimeAction::SetupAll { include_grammar }), "--no-grammar") => {
                    *include_grammar = false
                }
                (Command::Rime(RimeAction::RepairWeasel { redeploy }), "--no-deploy") => {
                    *redeploy = false
                }
                (Command::Compile(config), "--register-peers") => config.register_peers = true,
                (Command::Compile(config), "--endpoint") => {
                    config.remote.endpoint = Some(text(&mut args, flag)?)
                }
                (Command::Compile(config), "--model") => {
                    config.remote.model = Some(text(&mut args, flag)?)
                }
                (Command::Compile(config), "--api-key-stdin") => {
                    config.remote.api_key_stdin = true;
                }
                (Command::Compile(config), "--health-url") => {
                    config.remote.health_url = Some(text(&mut args, flag)?)
                }
                (Command::Compile(config), "--timeout-secs") => {
                    let seconds: u64 = text(&mut args, flag)?
                        .parse()
                        .context("--timeout-secs must be a positive integer")?;
                    let timeout = Duration::from_secs(seconds);
                    ensure!(
                        seconds > 0 && Instant::now().checked_add(timeout).is_some(),
                        "--timeout-secs must be a positive, representable duration"
                    );
                    config.remote.timeout = Some(timeout);
                }
                _ => bail!("unknown option for {name}"),
            }
        }

        match &mut command {
            Command::Llm(opts) => {
                if opts.action == LlmAction::Import {
                    ensure!(opts.path.is_some(), "`llm import` requires --path PATH");
                }
            }
            Command::VaultRegister {
                canonical, kind, ..
            } => {
                ensure!(kind.is_some(), "vault register requires --kind");
                *canonical = required_argument(positional, "canonical name")?;
            }
            Command::VaultForget(selector) => {
                *selector = required_argument(positional, "selector")?
            }
            Command::ConfigSet { update, .. } => {
                let patch = Zeroizing::new(required_argument(positional, "JSON patch")?);
                ensure!(
                    patch.trim_start().starts_with('{'),
                    "configuration patch must be a JSON object"
                );
                let json_value: Value = serde_json::from_str(&patch)
                    .map_err(|_| anyhow!("invalid configuration patch"))?;
                ensure!(
                    json_value.is_object(),
                    "configuration patch must be a JSON object"
                );
                if contains_api_key_field(&json_value) {
                    bail!("{REJECTED_CONFIG_API_KEY_ERROR}");
                }
                *update = Box::new(ConfigUpdate::from_json_value(json_value)?);
            }
            Command::MemoryDelete(id) => {
                *id = required_argument(positional, "commit ID")?
                    .parse()
                    .context("invalid commit ID")?
            }
            Command::MemoryPurge(days) => {
                ensure!(days.is_some(), "memory purge requires --older-than-days")
            }
            Command::ImportNdjson(path) => {
                let file = positional
                    .filter(|file| !file.is_empty())
                    .ok_or_else(|| anyhow!("import-ndjson requires a FILE"))?;
                *path = file.into();
            }
            Command::Recall(config) => {
                if let Some(query) = positional {
                    config.query = query
                        .into_string()
                        .map_err(|_| anyhow!("recall query must be valid Unicode"))?;
                    ensure!(
                        !config.query.trim().is_empty(),
                        "recall query must be nonempty"
                    );
                } else {
                    ensure!(
                        config.peer.is_some() || config.app.is_some(),
                        "recall requires a query, --peer, or --app"
                    );
                }
            }
            Command::Compile(config) => {
                let remote = &config.remote;
                ensure!(
                    remote.endpoint.is_some() == remote.model.is_some(),
                    "--endpoint and --model must be supplied together"
                );
                ensure!(
                    remote.endpoint.is_some()
                        || (!remote.api_key_stdin
                            && remote.health_url.is_none()
                            && remote.timeout.is_none()),
                    "--api-key-stdin, --health-url and --timeout-secs require --endpoint and --model"
                );
            }
            _ => {}
        }
        Ok(Self {
            data_dir,
            command,
            json,
        })
    }
}

fn is_removed_api_key_flag(flag: &str) -> bool {
    flag == "--api-key" || flag.starts_with("--api-key=")
}

/// Recursively checks whether a JSON patch attempts to pass a plaintext `api_key` field.
fn contains_api_key_field(value: &Value) -> bool {
    match value {
        Value::Object(map) => map
            .iter()
            .any(|(k, v)| k == "api_key" || contains_api_key_field(v)),
        Value::Array(items) => items.iter().any(contains_api_key_field),
        _ => false,
    }
}

fn parse_preset(value: &str) -> Result<BuiltinPreset> {
    match value.trim() {
        "qwen3.5-9b" => Ok(BuiltinPreset::Qwen35_9B),
        "qwen3.5-4b" => Ok(BuiltinPreset::Qwen35_4B),
        _ => bail!("--preset must be qwen3.5-9b or qwen3.5-4b"),
    }
}

fn parse_backend(value: &str) -> Result<BackendKind> {
    match value.trim().to_ascii_lowercase().as_str() {
        "cuda-13.5" => Ok(BackendKind::Cuda13_5),
        "cuda-12.4" => Ok(BackendKind::Cuda12_4),
        "vulkan" => Ok(BackendKind::Vulkan),
        "cpu" => Ok(BackendKind::Cpu),
        _ => bail!("--backend must be cuda-13.5, cuda-12.4, vulkan or cpu"),
    }
}

/// Reads a single trimmed API key line from stdin into a `Zeroizing<String>` without echoing it.
pub(crate) fn read_api_key_from_reader(mut reader: impl BufRead) -> Result<Zeroizing<String>> {
    let mut buf = Zeroizing::new(Vec::with_capacity(128));
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().context("read API key from stdin")?;
        if available.is_empty() {
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            total += pos;
            ensure!(
                total <= MAX_API_KEY_STDIN_BYTES,
                "API key read from stdin exceeds size limit"
            );
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            break;
        }
        total += available.len();
        ensure!(
            total <= MAX_API_KEY_STDIN_BYTES,
            "API key read from stdin exceeds size limit"
        );
        buf.extend_from_slice(available);
        let len = available.len();
        reader.consume(len);
    }
    let line = Zeroizing::new(
        String::from_utf8(buf.to_vec()).map_err(|_| anyhow!("API key from stdin must be UTF-8"))?,
    );
    let trimmed = line.trim();
    ensure!(!trimmed.is_empty(), "API key read from stdin was empty");
    let raw = trimmed.strip_prefix("Bearer ").unwrap_or(trimmed);
    ensure!(
        !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_graphic()),
        "API key read from stdin contains invalid characters"
    );
    Ok(Zeroizing::new(trimmed.to_owned()))
}

fn required_argument(value: Option<OsString>, label: &str) -> Result<String> {
    value
        .and_then(|v| v.into_string().ok())
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| anyhow!("missing or invalid {label}"))
}

fn set_data_dir(
    data_dir: &mut Option<PathBuf>,
    args: &mut impl Iterator<Item = OsString>,
) -> Result<()> {
    ensure!(data_dir.is_none(), "--data-dir was provided more than once");
    *data_dir = Some(value(args, "--data-dir")?.into());
    Ok(())
}

fn value(args: &mut impl Iterator<Item = OsString>, flag: &str) -> Result<OsString> {
    args.next()
        .filter(|value| {
            !value.is_empty()
                && !value
                    .to_str()
                    .is_some_and(|text| text.starts_with("--") || text == "-h")
        })
        .ok_or_else(|| anyhow!("{flag} requires a value"))
}

fn text(args: &mut impl Iterator<Item = OsString>, flag: &str) -> Result<String> {
    let value = value(args, flag)?
        .into_string()
        .map_err(|_| anyhow!("{flag} requires valid Unicode"))?;
    ensure!(!value.trim().is_empty(), "{flag} requires a nonempty value");
    Ok(value)
}

fn limit(args: &mut impl Iterator<Item = OsString>) -> Result<usize> {
    let limit = text(args, "--limit")?
        .parse::<usize>()
        .context("--limit must be a positive integer")?;
    ensure!(limit > 0, "--limit must be a positive integer");
    Ok(limit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn parse(args: &[&str]) -> Cli {
        Cli::parse(args.iter().map(OsString::from)).unwrap()
    }

    #[test]
    fn parses_gui_options_and_data_dir() {
        let Command::Gui(defaults) = parse(&["gui"]).command else {
            panic!("expected gui command");
        };
        assert!(!defaults.no_daemon && !defaults.browser);
        let cli = parse(&["gui", "--browser", "--data-dir", "test", "--no-daemon"]);
        assert_eq!(cli.data_dir(), PathBuf::from("test"));
        assert!(
            matches!(cli.command, Command::Gui(options) if options.no_daemon && options.browser)
        );
    }

    #[test]
    fn parses_help_vault_key_and_stats() {
        for args in [&[][..], &["--help"], &["-h"], &["recall", "--help"]] {
            assert!(matches!(parse(args).command, Command::Help));
        }
        assert!(matches!(
            parse(&["generate-vault-key"]).command,
            Command::GenerateVaultKey
        ));
        assert!(matches!(parse(&["stats"]).command, Command::Stats));
    }

    #[test]
    fn parses_daemon_options_and_rejects_retired_capture_flags() {
        let Command::Daemon(defaults) = parse(&["daemon"]).command else {
            panic!("expected daemon")
        };
        assert!(!defaults.disable_wechat);
        assert!(defaults.ndjson_log.is_none());
        let cli = parse(&[
            "--data-dir",
            "测试 data",
            "daemon",
            "--ndjson-log",
            "capture.ndjson",
            "--disable-wechat",
        ]);
        assert_eq!(cli.data_dir, Some("测试 data".into()));
        let Command::Daemon(options) = cli.command else {
            panic!("expected daemon")
        };
        assert!(options.disable_wechat);
        assert_eq!(options.ndjson_log, Some("capture.ndjson".into()));
        for retired in ["--wechat-hud", "--crop-config", "--capture-mode"] {
            assert!(Cli::parse([OsString::from("daemon"), OsString::from(retired)]).is_err());
        }
    }

    #[test]
    fn parses_import_path_and_post_command_data_dir() {
        let cli = parse(&["import-ndjson", "日志.ndjson", "--data-dir", "data"]);
        assert_eq!(cli.data_dir, Some("data".into()));
        assert!(
            matches!(cli.command, Command::ImportNdjson(file) if file == PathBuf::from("日志.ndjson"))
        );
        assert!(matches!(
            parse(&["import-ndjson", "--", "--leading-dash"]).command,
            Command::ImportNdjson(file) if file == PathBuf::from("--leading-dash")
        ));
    }

    #[test]
    fn parses_recall_query_and_filter_only_invocations() {
        let Command::Recall(options) = parse(&[
            "recall",
            "release 清单",
            "--peer",
            "张三",
            "--app",
            "weixin.exe",
            "--limit",
            "5",
        ])
        .command
        else {
            panic!("expected recall")
        };
        assert_eq!(options.query, "release 清单");
        assert_eq!(options.peer.as_deref(), Some("张三"));
        assert_eq!(options.app.as_deref(), Some("weixin.exe"));
        assert_eq!(options.limit, 5);
        let Command::Recall(options) = parse(&["recall", "--peer", "张三"]).command else {
            panic!("expected recall")
        };
        assert_eq!(options.query, "");
        assert_eq!(options.limit, 20);
        assert!(matches!(
            parse(&["recall", "--app", "editor.exe"]).command,
            Command::Recall(_)
        ));
    }

    #[test]
    fn parses_compile_defaults_and_remote_options_with_stdin_key() {
        let Command::Compile(options) = parse(&["compile"]).command else {
            panic!("expected compile")
        };
        assert_eq!(options.perspective, Perspective::Daily);
        assert!(matches!(options.format, ReportFormat::Markdown));
        assert!(options.remote.endpoint.is_none());
        assert!(!options.remote.api_key_stdin);
        assert!(!options.audit && !options.register_peers);
        let Command::Compile(options) = parse(&[
            "compile",
            "--perspective",
            "weekly",
            "--audit",
            "--format",
            "json",
            "--register-peers",
            "--endpoint",
            "http://localhost:1234/v1",
            "--model",
            "demo",
            "--api-key-stdin",
            "--health-url",
            "http://localhost:1234/health",
            "--timeout-secs",
            "45",
        ])
        .command
        else {
            panic!("expected compile")
        };
        assert_eq!(options.perspective, Perspective::Weekly);
        assert!(matches!(options.format, ReportFormat::Json));
        assert!(options.audit && options.register_peers);
        assert_eq!(
            options.remote.endpoint.as_deref(),
            Some("http://localhost:1234/v1")
        );
        assert_eq!(options.remote.model.as_deref(), Some("demo"));
        assert!(options.remote.api_key_stdin);
        assert_eq!(
            options.remote.health_url.as_deref(),
            Some("http://localhost:1234/health")
        );
        assert_eq!(options.remote.timeout, Some(Duration::from_secs(45)));
    }

    #[test]
    fn rejects_plaintext_api_key_flag_without_echoing_secret() {
        let secret = "sk-TOP-SECRET-CLI-FLAG-998877";
        let eq_flag = format!("--api-key={secret}");
        for args in [
            vec![
                "compile",
                "--endpoint",
                "https://api.example.com/v1",
                "--model",
                "demo",
                "--api-key",
                secret,
            ],
            vec![
                "compile",
                "--endpoint",
                "https://api.example.com/v1",
                "--model",
                "demo",
                eq_flag.as_str(),
            ],
            vec!["compile", "--api-key", secret],
            vec!["--api-key", secret, "stats"],
            vec!["llm", "--api-key", secret],
        ] {
            let err = Cli::parse(args.iter().map(OsString::from))
                .err()
                .expect("expected --api-key rejection");
            let msg = format!("{err:#}");
            assert!(!msg.contains(secret), "secret leaked in error: {msg}");
            assert!(
                msg.contains("--api-key-stdin"),
                "missing migration guidance: {msg}"
            );
        }
    }

    #[test]
    fn read_api_key_from_reader_trims_and_validates_without_echoing() {
        let key = read_api_key_from_reader(Cursor::new(b"  sk-stdin-valid-123  \r\n")).unwrap();
        assert_eq!(key.as_str(), "sk-stdin-valid-123");

        let bearer =
            read_api_key_from_reader(Cursor::new(b"Bearer sk-stdin-bearer-456\n")).unwrap();
        assert_eq!(bearer.as_str(), "Bearer sk-stdin-bearer-456");

        assert!(read_api_key_from_reader(Cursor::new(b"   \r\n")).is_err());

        let bad_secret = "sk-bad secret-with-space-999";
        let err = read_api_key_from_reader(Cursor::new(bad_secret.as_bytes())).unwrap_err();
        assert!(!err.to_string().contains(bad_secret));
    }

    #[test]
    fn config_set_rejects_plaintext_api_key_and_legacy_translate_fields() {
        let secret = "sk-CONFIG-PATCH-SECRET-554433";
        for patch in [
            format!(r#"{{"api_key":"{secret}"}}"#),
            format!(r#"{{"external_local":{{"api_key":"{secret}"}}}}"#),
            format!(r#"{{"remote_api":{{"api_key":"{secret}"}}}}"#),
            format!(r#"{{"translate":{{"api_key":"{secret}"}}}}"#),
            r#"{"remote_api":{"api_key":null}}"#.to_owned(),
        ] {
            let err = Cli::parse(["config", "set", &patch].into_iter().map(OsString::from))
                .err()
                .expect("expected plaintext api_key rejection");
            let msg = format!("{err:#}");
            assert!(!msg.contains(secret), "secret leaked in error: {msg}");
            assert!(msg.contains("api_key"), "{msg}");
        }

        for legacy_patch in [
            r#"{"translate":{"provider_mode":"custom_api"}}"#,
            r#"{"translate":{"api_endpoint":"https://example.com/v1"}}"#,
            r#"{"translate":{"api_model":"gpt-4o"}}"#,
            r#"{"translate":{"local_model":"qwen3.5:9b"}}"#,
            r#"{"translate":{"clear_api_key":true}}"#,
            r#"{"mode":"legacy_unknown_mode"}"#,
        ] {
            assert!(
                Cli::parse(
                    ["config", "set", legacy_patch]
                        .into_iter()
                        .map(OsString::from)
                )
                .is_err(),
                "expected rejection for {legacy_patch}"
            );
        }

        let cli = parse(&[
            "config",
            "set",
            r#"{"timeout_secs":120,"remote_api":{"clear_api_key":true}}"#,
            "--expected-revision",
            "7",
            "--json",
        ]);
        assert!(cli.json);
        let Command::ConfigSet {
            update,
            expected_revision,
        } = cli.command
        else {
            panic!("expected config set");
        };
        assert_eq!(expected_revision, Some(7));
        assert_eq!(update.timeout_secs, Some(120));
        assert_eq!(
            update.remote_api.as_ref().and_then(|r| r.clear_api_key),
            Some(true)
        );
    }

    #[test]
    fn parses_llm_subcommands_and_options() {
        let cli = parse(&["llm", "status", "--json"]);
        assert!(cli.json);
        assert!(matches!(
            cli.command,
            Command::Llm(LlmOptions {
                action: LlmAction::Status,
                preset: None,
                backend: None,
                path: None,
                llm_root: None,
            })
        ));

        let cli = parse(&[
            "llm",
            "install",
            "--preset",
            "qwen3.5-4b",
            "--backend",
            "vulkan",
            "--llm-root",
            "D:\\llm",
            "--json",
        ]);
        let Command::Llm(opts) = cli.command else {
            panic!("expected llm install");
        };
        assert_eq!(opts.action, LlmAction::Install);
        assert_eq!(opts.preset, Some(BuiltinPreset::Qwen35_4B));
        assert_eq!(opts.backend, Some(BackendKind::Vulkan));
        assert_eq!(opts.llm_root, Some(PathBuf::from("D:\\llm")));

        for (raw, expected) in [
            ("cuda-13.5", BackendKind::Cuda13_5),
            ("cuda-12.4", BackendKind::Cuda12_4),
            ("vulkan", BackendKind::Vulkan),
            ("cpu", BackendKind::Cpu),
        ] {
            let Command::Llm(opts) = parse(&["llm", "install", "--backend", raw]).command else {
                panic!("expected llm install");
            };
            assert_eq!(opts.backend, Some(expected));
        }

        let cli = parse(&[
            "llm",
            "import",
            "--preset",
            "qwen3.5-9b",
            "--path",
            "D:\\models\\qwen.gguf",
            "--data-dir",
            "custom-data",
        ]);
        assert_eq!(cli.data_dir, Some(PathBuf::from("custom-data")));
        let Command::Llm(opts) = cli.command else {
            panic!("expected llm import");
        };
        assert_eq!(opts.action, LlmAction::Import);
        assert_eq!(opts.preset, Some(BuiltinPreset::Qwen35_9B));
        assert_eq!(opts.path, Some(PathBuf::from("D:\\models\\qwen.gguf")));

        assert!(matches!(
            parse(&["llm", "discover", "--json"]).command,
            Command::Llm(LlmOptions {
                action: LlmAction::Discover,
                ..
            })
        ));
        assert!(matches!(
            parse(&["llm", "unload", "--json"]).command,
            Command::Llm(LlmOptions {
                action: LlmAction::Unload,
                ..
            })
        ));

        // Invalid combinations
        for bad in [
            &["llm", "import"][..],
            &["llm", "status", "--path", "a.gguf"],
            &["llm", "status", "--backend", "cpu"],
            &["llm", "install", "--preset", "qwen3.5-72b"],
            &["llm", "install", "--backend", "rocm"],
            &["llm", "bogus"],
        ] {
            assert!(
                Cli::parse(bad.iter().map(OsString::from)).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn parses_hud_defaults_and_overrides() {
        let Command::Hud(options) = parse(&["hud"]).command else {
            panic!("expected HUD")
        };
        assert_eq!(options.hotkey, "Alt+Shift+Space");
        assert_eq!(options.limit, 200);
        let Command::Hud(options) =
            parse(&["hud", "--hotkey", "Ctrl+F12", "--limit", "50"]).command
        else {
            panic!("expected HUD")
        };
        assert_eq!(options.hotkey, "Ctrl+F12");
        assert_eq!(options.limit, 50);
    }

    #[test]
    fn rejects_missing_values_unknown_options_and_invalid_combinations() {
        for (args, expected) in [
            (&["bad-command"][..], "unknown command"),
            (&["generate-vault-key", "--bogus"], "unknown option"),
            (&["stats", "extra"], "positional"),
            (&["--data-dir"], "requires a value"),
            (
                &["--data-dir", "a", "stats", "--data-dir", "b"],
                "more than once",
            ),
            (
                &["daemon", "--ndjson-log", "--wechat-hud"],
                "--ndjson-log requires a value",
            ),
            (
                &["daemon", "--disable-wechat", "--disable-wechat"],
                "more than once",
            ),
            (&["import-ndjson"], "requires a FILE"),
            (&["recall"], "requires a query"),
            (
                &["recall", "  ", "--peer", "王晓"],
                "query must be nonempty",
            ),
            (&["recall", "first", "second"], "one argument"),
            (&["hud", "--limit", "0"], "positive integer"),
            (&["hud", "--hotkey", ""], "requires a value"),
            (
                &["compile", "--perspective", "yearly"],
                "daily, weekly, or handoff",
            ),
            (&["compile", "--format", "yaml"], "markdown or json"),
            (
                &["compile", "--endpoint", "http://localhost"],
                "must be supplied together",
            ),
            (&["compile", "--model", "demo"], "must be supplied together"),
            (
                &["compile", "--api-key-stdin"],
                "require --endpoint and --model",
            ),
            (&["compile", "--timeout-secs", "0"], "positive"),
        ] {
            let error = Cli::parse(args.iter().map(OsString::from))
                .err()
                .expect("expected parse error");
            assert!(error.to_string().contains(expected), "{args:?}: {error:#}");
        }
    }

    #[test]
    fn parses_rime_subcommands() {
        assert!(matches!(
            parse(&["rime", "install-grammar", "--json"]).command,
            Command::Rime(RimeAction::InstallGrammar)
        ));
        assert!(matches!(
            parse(&["rime", "setup-all", "--json"]).command,
            Command::Rime(RimeAction::SetupAll {
                include_grammar: true
            })
        ));
        assert!(matches!(
            parse(&["rime", "setup-all", "--no-grammar", "--json"]).command,
            Command::Rime(RimeAction::SetupAll {
                include_grammar: false
            })
        ));
        assert!(matches!(
            parse(&["rime", "repair-weasel", "--json"]).command,
            Command::Rime(RimeAction::RepairWeasel { redeploy: true })
        ));
        assert!(matches!(
            parse(&["rime", "repair-weasel", "--no-deploy"]).command,
            Command::Rime(RimeAction::RepairWeasel { redeploy: false })
        ));
        assert!(Cli::parse(["rime", "install-predict"].into_iter().map(OsString::from)).is_err());
    }

    #[test]
    fn parses_voice_subcommands() {
        assert!(matches!(
            parse(&["voice", "status", "--json"]).command,
            Command::Voice(VoiceAction::Status)
        ));
        assert!(matches!(
            parse(&["voice", "install"]).command,
            Command::Voice(VoiceAction::Install)
        ));
        assert!(matches!(
            parse(&["voice", "check", "--json"]).command,
            Command::Voice(VoiceAction::Check)
        ));
        assert!(Cli::parse(["voice", "unknown"].into_iter().map(OsString::from)).is_err());
    }
}
