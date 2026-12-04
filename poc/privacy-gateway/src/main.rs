use std::{
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Result, anyhow, bail, ensure};
use serde::Serialize;
use typeriary_poc_privacy_gateway::{
    compiler::{Compilation, Perspective, PreparedCompilation, SessionDiff},
    gateway::{BackendError, BackendResult, InferenceBackend, MockBackend, OpenAiCompatBackend},
    ingest::{
        coalesce_commits, format_sessions, read_ndjson, read_ndjson_file,
        render_compilation_markdown,
    },
    queue::{JobState, Queue},
    vault::{EntityKind, Vault},
};
use zeroize::Zeroizing;

const HELP: &str = "Typeriary local privacy gateway PoC

Operations
  --demo                      Run the bilingual, offline demo
  --generate-vault-key        Print a random hex key for TYPERIARY_VAULT_KEY
  --register <person|project> <name> [--alias <alias> ...]
  --forget <token|name|alias>  Delete a mapping and all its aliases
  --input <path|->            Compile a UTF-8 JSON array of session strings (or stdin)
  --input-ndjson <path|->     Compile commits from a UTF-8 capture log (or stdin)
  --drain                     Retry queued work and print locally restored results
  --result <job-id>           Read the state and any locally restored result

Options
  --state-dir <dir>           SQLite directory, defaults to .privacy-gateway
  --perspective <daily|weekly|handoff>  Defaults to daily, or all three in demo
  --audit                     Print the local diff and prepared payload for either input operation
  --format <json|markdown>    Result format for --input, --input-ndjson, --drain, and --result
                              Default: json. Markdown writes status and audit to stderr
  --endpoint <base-url>       Enable an OpenAI-compatible backend, including its API prefix
  --model <model>             Model ID for --endpoint
  --api-key <token>           Authorization override (default: TYPERIARY_API_KEY)
  --health-url <url>          Same-origin health URL (default: <base-url>/models)
  --timeout-secs <seconds>    HTTP timeout (default: 15)
";

enum Operation {
    Demo,
    GenerateKey,
    Register(EntityKind, String),
    Forget(String),
    Input(String),
    InputNdjson(String),
    Drain,
    Result(i64),
}

#[derive(Clone, Copy, Default)]
enum OutputFormat {
    #[default]
    Json,
    Markdown,
}

impl OutputFormat {
    fn metadata_output(self) -> Box<dyn Write> {
        match self {
            Self::Json => Box::new(io::stdout().lock()),
            Self::Markdown => Box::new(io::stderr().lock()),
        }
    }
}

struct Options {
    operation: Operation,
    state_dir: PathBuf,
    perspective: Option<Perspective>,
    aliases: Vec<String>,
    audit: bool,
    format: OutputFormat,
    endpoint: Option<String>,
    api_key: Option<Zeroizing<String>>,
    model: Option<String>,
    health_url: Option<String>,
    timeout: Duration,
}

impl Options {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Option<Self>> {
        let mut operation = None;
        let mut state_dir = PathBuf::from(".privacy-gateway");
        let mut perspective = None;
        let mut aliases = Vec::new();
        let mut audit = false;
        let mut format = None;
        let mut endpoint = None;
        let mut api_key = None;
        let mut model = None;
        let mut health_url = None;
        let mut timeout = Duration::from_secs(15);

        while let Some(arg) = args.next() {
            let mut value = || {
                args.next()
                    .ok_or_else(|| anyhow!("missing value for {arg}"))
            };
            let command = match arg.as_str() {
                "--help" | "-h" => return Ok(None),
                "--demo" => Operation::Demo,
                "--generate-vault-key" => Operation::GenerateKey,
                "--register" => {
                    let kind = match value()?.as_str() {
                        "person" => EntityKind::Person,
                        "project" => EntityKind::Project,
                        _ => bail!("--register expects person or project followed by a name"),
                    };
                    Operation::Register(kind, value()?)
                }
                "--forget" => Operation::Forget(value()?),
                "--input" => Operation::Input(value()?),
                "--input-ndjson" => Operation::InputNdjson(value()?),
                "--drain" => Operation::Drain,
                "--result" => Operation::Result(value()?.parse()?),
                "--state-dir" => {
                    state_dir = value()?.into();
                    continue;
                }
                "--perspective" => {
                    perspective = Some(value()?.parse()?);
                    continue;
                }
                "--alias" => {
                    aliases.push(value()?);
                    continue;
                }
                "--audit" => {
                    audit = true;
                    continue;
                }
                "--format" => {
                    format = Some(match value()?.as_str() {
                        "json" => OutputFormat::Json,
                        "markdown" => OutputFormat::Markdown,
                        _ => bail!("--format expects json or markdown"),
                    });
                    continue;
                }
                "--endpoint" => {
                    endpoint = Some(value()?);
                    continue;
                }
                "--api-key" => {
                    api_key = Some(Zeroizing::new(value()?));
                    continue;
                }
                "--model" => {
                    model = Some(value()?);
                    continue;
                }
                "--health-url" => {
                    health_url = Some(value()?);
                    continue;
                }
                "--timeout-secs" => {
                    timeout = Duration::from_secs(value()?.parse()?);
                    continue;
                }
                _ => bail!("unknown argument. Run --help for usage"),
            };
            ensure!(
                operation.replace(command).is_none(),
                "choose one operation. Run --help for usage"
            );
        }

        let Some(operation) = operation else {
            return Ok(None);
        };
        let is_input = matches!(operation, Operation::Input(_) | Operation::InputNdjson(_));
        ensure!(
            aliases.is_empty() || matches!(operation, Operation::Register(..)),
            "--alias requires --register"
        );
        ensure!(
            !audit || is_input,
            "--audit requires --input or --input-ndjson"
        );
        ensure!(
            perspective.is_none() || is_input || matches!(operation, Operation::Demo),
            "--perspective requires --input, --input-ndjson, or --demo"
        );
        ensure!(
            format.is_none()
                || is_input
                || matches!(operation, Operation::Drain | Operation::Result(_)),
            "--format requires --input, --input-ndjson, --drain, or --result"
        );
        if endpoint.is_some() {
            ensure!(
                is_input || matches!(operation, Operation::Drain),
                "--endpoint requires --input, --input-ndjson, or --drain"
            );
            ensure!(model.is_some(), "--endpoint requires --model");
        } else {
            ensure!(
                api_key.is_none() && model.is_none() && health_url.is_none(),
                "--api-key, --model and --health-url require --endpoint"
            );
        }
        Ok(Some(Self {
            operation,
            state_dir,
            perspective,
            aliases,
            audit,
            format: format.unwrap_or_default(),
            endpoint,
            api_key,
            model,
            health_url,
            timeout,
        }))
    }

    fn backend(&self) -> Result<Box<dyn InferenceBackend>> {
        let Some(endpoint) = &self.endpoint else {
            return Ok(Box::new(MockBackend::default()));
        };
        let env_key = env::var("TYPERIARY_API_KEY").ok().map(Zeroizing::new);
        let key = self
            .api_key
            .as_ref()
            .or(env_key.as_ref())
            .map(|token| token.as_str());
        Ok(Box::new(OpenAiCompatBackend::new(
            endpoint,
            key,
            self.model.as_deref().unwrap_or_default(),
            self.timeout,
            self.health_url.as_deref(),
        )?))
    }
}

fn main() -> Result<()> {
    let Some(options) = Options::parse(env::args().skip(1))? else {
        print!("{HELP}");
        return Ok(());
    };
    match &options.operation {
        Operation::Demo => return demo(options.perspective),
        Operation::GenerateKey => {
            println!("{}", hex::encode(Vault::generate_key().as_ref()));
            return Ok(());
        }
        _ => {}
    }

    let master_key = Zeroizing::new(
        env::var("TYPERIARY_VAULT_KEY")
            .map_err(|_| anyhow!("set TYPERIARY_VAULT_KEY using --generate-vault-key"))?,
    );
    let mut key = Zeroizing::new([0; 32]);
    hex::decode_to_slice(master_key.as_bytes(), key.as_mut())
        .map_err(|_| anyhow!("TYPERIARY_VAULT_KEY must contain 64 hex digits"))?;
    fs::create_dir_all(&options.state_dir)?;
    let mut vault = Vault::open(options.state_dir.join("vault.sqlite3"), &key)?;
    match &options.operation {
        Operation::Register(kind, name) => {
            let aliases: Vec<_> = options.aliases.iter().map(String::as_str).collect();
            println!("{}", vault.register(*kind, name, &aliases)?);
        }
        Operation::Forget(entity) => {
            ensure!(vault.forget(entity)?, "mapping not found");
            println!("Mapping deleted.");
        }
        Operation::Input(path) | Operation::InputNdjson(path) => {
            let backend = options.backend()?;
            let input = if matches!(options.operation, Operation::InputNdjson(_)) {
                read_captured_sessions(path)?
            } else {
                read_input(path)?
            };
            let (request, diff) = PreparedCompilation::prepare(
                &vault,
                options.perspective.unwrap_or_default(),
                &input,
            )?;
            if options.audit {
                let mut output = options.format.metadata_output();
                show_audit(output.as_mut(), &diff)?;
                write_json(output.as_mut(), &request)?;
            }
            let mut queue = open_queue(&options.state_dir)?;
            let id = queue.enqueue(&request)?;
            queue.drain(&vault, backend.as_ref())?;
            show_job(&queue, &vault, id, options.format)?;
        }
        Operation::Drain => {
            let backend = options.backend()?;
            let mut queue = open_queue(&options.state_dir)?;
            let report = queue.drain(&vault, backend.as_ref())?;
            write_json(options.format.metadata_output().as_mut(), &report)?;
            for id in report.completed {
                show_job(&queue, &vault, id, options.format)?;
            }
        }
        Operation::Result(id) => show_job(
            &open_queue(&options.state_dir)?,
            &vault,
            *id,
            options.format,
        )?,
        Operation::Demo | Operation::GenerateKey => unreachable!(),
    }
    Ok(())
}

fn read_input(path: &str) -> Result<Zeroizing<Vec<String>>> {
    let mut bytes = Zeroizing::new(Vec::new());
    if path == "-" {
        io::stdin().lock().read_to_end(&mut bytes)?;
    } else {
        *bytes = fs::read(path)?;
    }
    let content = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    let input = serde_json::from_slice(content)
        .map_err(|_| anyhow!("input must be a UTF-8 JSON array of strings"))?;
    Ok(Zeroizing::new(input))
}

fn read_captured_sessions(path: &str) -> Result<Zeroizing<Vec<String>>> {
    let commits = if path == "-" {
        read_ndjson(io::stdin().lock())?
    } else {
        read_ndjson_file(Path::new(path))?
    };
    let report = coalesce_commits(commits);
    let sessions = Zeroizing::new(format_sessions(&report.coalesced));
    eprintln!(
        "Ingested NDJSON: {} raw commits -> {} coalesced -> {} sessions",
        report.raw_count,
        report.coalesced.len(),
        sessions.len()
    );
    Ok(sessions)
}

fn open_queue(state_dir: &Path) -> Result<Queue> {
    Queue::open(state_dir.join("queue.sqlite3"))
}

fn show_job(queue: &Queue, vault: &Vault, id: i64, format: OutputFormat) -> Result<()> {
    let job = queue
        .job(id)?
        .ok_or_else(|| anyhow!("job {id} not found"))?;
    write_json(format.metadata_output().as_mut(), &job)?;
    if let Some(result) = queue.result(id, vault)? {
        match format {
            OutputFormat::Json => print_json(&result)?,
            OutputFormat::Markdown => println!("{}", render_compilation_markdown(&result)),
        }
    }
    Ok(())
}

fn print_json(value: &impl Serialize) -> Result<()> {
    write_json(&mut io::stdout().lock(), value)
}

fn write_json(output: &mut dyn Write, value: &impl Serialize) -> Result<()> {
    writeln!(output, "{}", serde_json::to_string_pretty(value)?)?;
    Ok(())
}

fn show_audit(output: &mut dyn Write, diff: &[SessionDiff]) -> Result<()> {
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
        let source = serde_json::to_string(&hit.rule_source)?;
        writeln!(
            output,
            "{}\t{}..{}\t{}\t{}\t{}",
            row.session_index,
            hit.start_byte,
            hit.end_byte,
            serde_json::to_string(original)?,
            hit.masked_token,
            source.trim_matches('"')
        )?;
    }
    Ok(())
}

fn demo(perspective: Option<Perspective>) -> Result<()> {
    let mut vault = Vault::in_memory(&Vault::generate_key())?;
    let entities = [
        (EntityKind::Person, "张三", &["张总"][..]),
        (EntityKind::Person, "张三丰", &[][..]),
        (EntityKind::Person, "张", &[][..]),
        (EntityKind::Person, "Alice Morgan", &["Captain North"][..]),
        (EntityKind::Project, "核心项目X", &["Project Atlas"][..]),
        (EntityKind::Project, "项目", &[][..]),
    ];
    for (kind, name, aliases) in entities {
        vault.register(kind, name, aliases)?;
    }
    const API_KEY: &str = "sk-demoFakeKey71Ax94nQp";
    const RANDOM: &str = "H9vDpbF2yW7qrX4tNc6kJ0sZ";
    const PHONE: &str = "+86 138-0013-8000";
    let sessions = vec![
        format!(
            "09:00 微信：张总和张三丰确认核心项目X的验收方案。\n我会明天给张三发送验收清单。凭据{API_KEY}，电话{PHONE}。"
        ),
        format!(
            "14:20 Slack: Captain North reviewed Project Atlas.\nI will send Alice Morgan a checklist by Friday. Token: {RANDOM}\nIs Project Atlas ready for rollout?"
        ),
    ];
    let mut perspectives = vec![
        Perspective::Daily,
        Perspective::Weekly,
        Perspective::Handoff,
    ];
    if let Some(perspective) = perspective {
        perspectives.retain(|item| *item == perspective);
    }

    let mut queue = Queue::in_memory()?;
    let mut ids = Vec::new();
    for perspective in perspectives {
        let (request, diff) = PreparedCompilation::prepare(&vault, perspective, &sessions)?;
        if ids.is_empty() {
            show_audit(&mut io::stdout().lock(), &diff)?;
        }
        ids.push(queue.enqueue(&request)?);
    }

    let backend = DemoBackend {
        mock: MockBackend::new(false),
        private: entities
            .into_iter()
            .flat_map(|(_, name, aliases)| std::iter::once(name).chain(aliases.iter().copied()))
            .chain([API_KEY, RANDOM, PHONE])
            .collect(),
    };
    println!("\nPrivate node offline");
    print_json(&queue.drain(&vault, &backend)?)?;
    for &id in &ids {
        let job = queue.job(id)?.ok_or_else(|| anyhow!("demo job missing"))?;
        ensure!(
            job.state == JobState::RetryWait,
            "demo job did not enter RETRY_WAIT"
        );
        print_json(&job)?;
    }
    backend.mock.set_online(true);
    println!("\nPrivate node recovered");
    let report = queue.drain(&vault, &backend)?;
    ensure!(report.completed == ids, "demo backlog was not drained");
    print_json(&report)?;
    println!("\nLocally restored output");
    for id in ids {
        show_job(&queue, &vault, id, OutputFormat::Json)?;
    }
    Ok(())
}

struct DemoBackend {
    mock: MockBackend,
    private: Vec<&'static str>,
}

impl InferenceBackend for DemoBackend {
    fn health_check(&self) -> BackendResult<()> {
        self.mock.health_check()
    }

    fn compile(&self, request: &PreparedCompilation) -> BackendResult<Compilation> {
        let payload =
            serde_json::to_string_pretty(request).map_err(|_| BackendError::InvalidResponse)?;
        if self.private.iter().any(|span| payload.contains(span)) {
            return Err(BackendError::InvalidResponse);
        }
        println!(
            "\nActual outbound payload ({}, zero fixture leaks)\n{payload}",
            request.perspective()
        );
        self.mock.compile(request)
    }
}
