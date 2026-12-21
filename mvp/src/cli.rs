use std::{
    collections::BTreeSet,
    env,
    ffi::{OsStr, OsString},
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use typeriary::{compile::CompileWindow, config::ConfigUpdate, daemon::DaemonOptions};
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
    [--api-key KEY] [--health-url URL] [--timeout-secs N]]
  hud                    Open the Windows /recall HUD (Ctrl+C to stop)
    [--hotkey CHORD] [--limit N]
  doctor [--json]
  rime status|deploy|uninstall|install-ice|install-grammar [--json]
  voice status|install|check [--json]
  vault list [--json]
  vault register --kind person|project CANONICAL [--alias A]... [--json]
  vault forget SELECTOR [--json]
  config show [--json]
  config set JSON_PATCH [--json]
  memory delete ID [--json]
  memory purge --older-than-days N [--json]
  mcp                    Serve MCP requests over stdin/stdout

--data-dir DIR may also follow the command. Defaults to %USERPROFILE%\\.typeriary
or .typeriary. Recall defaults to 20 matches; HUD defaults to 200 memories and
Alt+Shift+Space. Compilation defaults to a daily Markdown report and uses an
offline mock unless --use-config or an explicit endpoint and model are provided.
";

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
    ConfigSet(Box<ConfigUpdate>),
    MemoryDelete(i64),
    MemoryPurge(Option<u64>),
    Mcp,
    Recall(RecallOptions),
    Compile(CompileOptions),
    Hud(HudOptions),
}

pub(crate) enum RimeAction {
    Status,
    Deploy,
    Uninstall,
    InstallIce,
    InstallGrammar,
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

#[derive(Default)]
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
    pub api_key: Option<Zeroizing<String>>,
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
        let mut command = match name {
            "--help" | "-h" => Command::Help,
            "generate-vault-key" => Command::GenerateVaultKey,
            "daemon" => Command::Daemon(DaemonOptions::default()),
            "gui" => Command::Gui(GuiOptions::default()),
            "import-ndjson" => Command::ImportNdjson(PathBuf::new()),
            "stats" => Command::Stats,
            "doctor" => Command::Doctor,
            "mcp" => Command::Mcp,
            "rime" | "voice" | "vault" | "config" | "memory" => {
                while args.peek().is_some_and(|v| v == "--data-dir") {
                    args.next();
                    set_data_dir(&mut data_dir, &mut args)?;
                }
                match (name, args.next().as_deref().and_then(OsStr::to_str)) {
                    (_, Some("--help" | "-h")) => Command::Help,
                    ("rime", Some("status")) => Command::Rime(RimeAction::Status),
                    ("rime", Some("deploy")) => Command::Rime(RimeAction::Deploy),
                    ("rime", Some("uninstall")) => Command::Rime(RimeAction::Uninstall),
                    ("rime", Some("install-ice")) => Command::Rime(RimeAction::InstallIce),
                    ("rime", Some("install-grammar")) => Command::Rime(RimeAction::InstallGrammar),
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
                    ("config", Some("set")) => Command::ConfigSet(Box::default()),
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
                            | Command::ConfigSet(_)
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
                    | Command::ConfigSet(_)
                    | Command::MemoryDelete(_)
                    | Command::MemoryPurge(_)
                    | Command::Rime(_)
                    | Command::Voice(_),
                    "--json",
                ) => json = true,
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
                (Command::Compile(config), "--register-peers") => config.register_peers = true,
                (Command::Compile(config), "--endpoint") => {
                    config.remote.endpoint = Some(text(&mut args, flag)?)
                }
                (Command::Compile(config), "--model") => {
                    config.remote.model = Some(text(&mut args, flag)?)
                }
                (Command::Compile(config), "--api-key") => {
                    config.remote.api_key = Some(Zeroizing::new(text(&mut args, flag)?))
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
            Command::VaultRegister {
                canonical, kind, ..
            } => {
                ensure!(kind.is_some(), "vault register requires --kind");
                *canonical = required_argument(positional, "canonical name")?;
            }
            Command::VaultForget(selector) => {
                *selector = required_argument(positional, "selector")?
            }
            Command::ConfigSet(update) => {
                let patch = Zeroizing::new(required_argument(positional, "JSON patch")?);
                ensure!(
                    patch.trim_start().starts_with('{'),
                    "configuration patch must be a JSON object"
                );
                *update = serde_json::from_str(&patch)
                    .map_err(|_| anyhow!("invalid configuration patch"))?;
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
                        || (remote.api_key.is_none()
                            && remote.health_url.is_none()
                            && remote.timeout.is_none()),
                    "--api-key, --health-url and --timeout-secs require --endpoint and --model"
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
    fn parses_compile_defaults_and_remote_options() {
        let Command::Compile(options) = parse(&["compile"]).command else {
            panic!("expected compile")
        };
        assert_eq!(options.perspective, Perspective::Daily);
        assert!(matches!(options.format, ReportFormat::Markdown));
        assert!(options.remote.endpoint.is_none());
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
            "--api-key",
            "fake-key",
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
        assert_eq!(
            options.remote.api_key.as_ref().map(|key| key.as_str()),
            Some("fake-key")
        );
        assert_eq!(
            options.remote.health_url.as_deref(),
            Some("http://localhost:1234/health")
        );
        assert_eq!(options.remote.timeout, Some(Duration::from_secs(45)));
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
                &["compile", "--api-key", "fake-key"],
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
        assert!(
            Cli::parse(["rime", "install-predict"].into_iter().map(OsString::from)).is_err()
        );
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
