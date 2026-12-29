use std::{
    fs,
    io::{self, BufRead, Write},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use typeriary_poc_privacy_gateway::{
    compiler::Perspective,
    gateway::{ApiParamMode, InferenceBackend, MockBackend, OpenAiCompatBackend},
    queue::{JobTarget, NewJobV2, Queue, QueueV2},
    vault::EntityKind,
};

use crate::{
    compile::{
        CompileBudgetExceeded, CompileExecutionContext, CompileRange, CompileSettings,
        CompileWindow, PROMPT_VERSION_PHASE1, TokenBudget, compile_memories_in_range_with_budget,
    },
    config::{BackendMode, GuiConfig, open_vault},
    doctor::run_doctor,
    inference::{
        CompilationTarget, CompileCoordinator, CompilePhase, ExecutionSource,
        resolve_compilation_target,
    },
    local_llm::{
        hardware,
        install::{self, LlmPaths},
        manifests::{self, BackendKind},
        runtime::{self, FallbackLaunchRequest, RuntimeLease},
    },
    net_util::{PinnedSocketResolver, verify_local_service_endpoint, verify_public_https_endpoint},
    store::MemoryStore,
    unix_time_ms,
};

const MAX_MCP_LINE_BYTES: usize = 1024 * 1024;

pub fn run_stdio(data_dir: &Path) -> Result<()> {
    serve_stdio(data_dir, io::stdin().lock(), io::stdout().lock())
}

fn serve_stdio(data_dir: &Path, mut reader: impl BufRead, mut out: impl Write) -> Result<()> {
    loop {
        let response = match read_bounded_line(&mut reader, MAX_MCP_LINE_BYTES)? {
            LineRead::Eof => break,
            LineRead::TooLong => {
                Some(error(&Value::Null, -32600, "Request exceeds 1 MiB size limit").to_string())
            }
            LineRead::Line(bytes) => {
                handle_json_line(data_dir, std::str::from_utf8(&bytes).unwrap_or(""))
            }
        };
        if let Some(response) = response {
            writeln!(out, "{response}")?;
            out.flush()?;
        }
    }
    Ok(())
}

enum LineRead {
    Eof,
    Line(Vec<u8>),
    TooLong,
}

fn read_bounded_line(reader: &mut impl BufRead, max_bytes: usize) -> io::Result<LineRead> {
    let mut buf = Vec::new();
    let mut too_long = false;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return Ok(if too_long {
                LineRead::TooLong
            } else if buf.is_empty() {
                LineRead::Eof
            } else {
                LineRead::Line(buf)
            });
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            if !too_long {
                if buf.len() + pos > max_bytes {
                    too_long = true;
                    buf.clear();
                } else {
                    buf.extend_from_slice(&chunk[..pos]);
                }
            }
            reader.consume(pos + 1);
            return Ok(if too_long {
                LineRead::TooLong
            } else {
                LineRead::Line(buf)
            });
        }
        if !too_long {
            if buf.len() + chunk.len() > max_bytes {
                too_long = true;
                buf.clear();
            } else {
                buf.extend_from_slice(chunk);
            }
        }
        let len = chunk.len();
        reader.consume(len);
    }
}

pub fn handle_json_line(data_dir: &Path, line: &str) -> Option<String> {
    if line.len() > MAX_MCP_LINE_BYTES {
        return Some(error(&Value::Null, -32600, "Request exceeds 1 MiB size limit").to_string());
    }
    let response = match serde_json::from_str::<Value>(line) {
        Err(_) => error(&Value::Null, -32700, "Parse error"),
        Ok(Value::Array(requests)) if !requests.is_empty() => {
            let replies: Vec<_> = requests
                .iter()
                .filter_map(|r| dispatch(data_dir, r))
                .collect();
            if replies.is_empty() {
                return None;
            }
            Value::Array(replies)
        }
        Ok(request) => dispatch(data_dir, &request)?,
    };
    Some(response.to_string())
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "error":{"code":code,"message":message}})
}

fn dispatch(data_dir: &Path, request: &Value) -> Option<Value> {
    let method = request.get("method").and_then(Value::as_str);
    let id = request.get("id");
    if request["jsonrpc"] != "2.0"
        || method.is_none()
        || id.is_some_and(|v| !(v.is_null() || v.is_string() || v.is_number()))
    {
        return Some(error(&Value::Null, -32600, "Invalid Request"));
    }
    let id = id?;
    let params = request.get("params");
    if params.is_some_and(|p| !p.is_object()) {
        return Some(error(id, -32602, "Invalid params"));
    }
    let result = match method? {
        "initialize" => json!({"protocolVersion":"2024-11-05","capabilities":{"tools":{}},
            "serverInfo":{"name":"typeriary","version":env!("CARGO_PKG_VERSION")}}),
        "ping" => json!({}),
        "tools/list" => json!({"tools":tool_definitions()}),
        "tools/call" => {
            let Some(name) = request["params"]["name"].as_str() else {
                return Some(error(id, -32602, "Missing tool name"));
            };
            let arguments = request["params"]
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let result = if arguments.is_object() {
                serde_json::from_value::<Tool>(json!({"name":name, "arguments":arguments}))
                    .map_err(|_| anyhow!("Unknown tool or invalid tool arguments"))
                    .and_then(|tool| tool.execute(data_dir))
            } else {
                Err(anyhow!("Tool arguments must be an object"))
            };
            match result {
                Ok(value) => {
                    json!({"content":[{"type":"text","text":value.to_string()}],"isError":false})
                }
                Err(error) => {
                    let message = scrub_saved_keys(data_dir, &error.to_string());
                    json!({"content":[{"type":"text","text":message}],"isError":true})
                }
            }
        }
        _ => return Some(error(id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

fn invalidate_queue_privacy_revision(data_dir: &Path, privacy_revision: u64) -> Result<()> {
    let queue_path = data_dir.join("queue-v2.sqlite3");
    if !queue_path.exists() {
        return Ok(());
    }
    let queue_v2 = QueueV2::open(queue_path).context("open compilation queue-v2")?;
    queue_v2.invalidate_by_revision(
        Some(privacy_revision),
        None,
        None,
        "invalidated by vault privacy revision update",
    )?;
    Ok(())
}

/// Scrubs any saved v2 (`external_local.api_key`, `remote_api.api_key`) or legacy v1
/// (`api_key`, `translate.api_key`) credentials from diagnostic/error messages.
pub fn scrub_saved_keys(data_dir: &Path, message: &str) -> String {
    let mut owned_secrets: Vec<String> = Vec::new();
    if let Ok(config) = GuiConfig::load(data_dir) {
        for opt in [
            config.external_local.api_key.as_deref(),
            config.remote_api.api_key.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if !opt.is_empty() {
                owned_secrets.push(opt.to_owned());
            }
        }
    }
    // Also inspect raw config.json in case legacy plaintext keys remain on disk.
    if let Ok(bytes) = fs::read(data_dir.join("config.json"))
        && let Ok(root) = serde_json::from_slice::<Value>(&bytes)
    {
        for raw in [
            root.get("api_key"),
            root.get("translate").and_then(|t| t.get("api_key")),
            root.get("external_local").and_then(|e| e.get("api_key")),
            root.get("remote_api").and_then(|r| r.get("api_key")),
        ]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        {
            if !raw.is_empty() && !raw.starts_with("dpapi:") {
                owned_secrets.push(raw.to_owned());
            }
        }
    }
    if owned_secrets.is_empty() {
        return message.to_owned();
    }
    let mut secrets: Vec<&str> = owned_secrets
        .iter()
        .flat_map(|key| {
            let trimmed = key.strip_prefix("Bearer ").unwrap_or(key.as_str());
            [key.as_str(), trimmed]
        })
        .filter(|secret| !secret.is_empty())
        .collect();
    secrets.sort_unstable_by_key(|s| std::cmp::Reverse(s.len()));
    secrets.dedup();
    let mut scrubbed = message.to_owned();
    for secret in secrets {
        if scrubbed.contains(secret) {
            scrubbed = scrubbed.replace(secret, "[credential hidden]");
        }
    }
    scrubbed
}

fn format_budget_exceeded_json(exceeded: &CompileBudgetExceeded) -> String {
    json!({
        "error": "budget_exceeded",
        "reason": exceeded.reason,
        "effective_ctx": exceeded.effective_ctx,
        "allowed_input_tokens": exceeded.allowed_input_tokens,
        "required_tokens": exceeded.required_tokens,
        "suggested_since_ms": exceeded.suggested_since_ms,
        "suggested_until_ms": exceeded.suggested_until_ms,
    })
    .to_string()
}

fn tool_definitions() -> Vec<Value> {
    let string = json!({"type":"string"});
    let unsigned = json!({"type":"integer", "minimum":0});
    let boolean = json!({"type":"boolean"});
    let tool = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({
            "name":name, "description":description, "inputSchema":{
                "type":"object", "properties":properties, "required":required, "additionalProperties":false
            }
        })
    };
    vec![
        tool(
            "doctor",
            "Check local configuration, storage and installed components.",
            json!({}),
            &[],
        ),
        tool(
            "get_stats",
            "Count stored and active memories by app.",
            json!({}),
            &[],
        ),
        tool(
            "recall_memories",
            "Search active memories by substring, peer or application.",
            json!({
                "query":string,"peer":string,"app":string,"limit":unsigned
            }),
            &[],
        ),
        tool(
            "list_peers",
            "List peers with active memories.",
            json!({}),
            &[],
        ),
        tool(
            "compile_report",
            "Compile a privacy-filtered report. Defaults to offline mock inference and peer masking. Explicit timestamps override the local-time window bounds.",
            json!({
                "perspective":{"type":"string","enum":["daily","weekly","handoff"]},
                "range":{"type":"string","enum":["all","today","last_7_days"]},
                "since_ms":unsigned,"until_ms":unsigned,"register_peers":boolean,"use_config":boolean
            }),
            &["perspective"],
        ),
        tool(
            "vault_list",
            "List local vault entities and aliases.",
            json!({}),
            &[],
        ),
        tool(
            "vault_register",
            "Register an entity or extend its aliases.",
            json!({
                "kind":{"type":"string","enum":["person","project"]},"canonical":string,
                "aliases":{"type":"array","items":string}
            }),
            &["kind", "canonical"],
        ),
        tool(
            "vault_forget",
            "Remove an entity by token, canonical name or alias.",
            json!({"selector":string}),
            &["selector"],
        ),
        tool(
            "memory_delete",
            "Delete the stored commit with this ID.",
            json!({"id":{"type":"integer"}}),
            &["id"],
        ),
        tool(
            "memory_purge",
            "Delete commits older than the specified age in days (1 to 3650).",
            json!({"older_than_days":{"type":"integer","minimum":1,"maximum":3650}}),
            &["older_than_days"],
        ),
    ]
}

#[derive(Deserialize)]
#[serde(
    tag = "name",
    content = "arguments",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum Tool {
    Doctor {},
    GetStats {},
    RecallMemories {
        query: Option<String>,
        peer: Option<String>,
        app: Option<String>,
        limit: Option<usize>,
    },
    ListPeers {},
    CompileReport {
        perspective: Perspective,
        range: Option<CompileWindow>,
        since_ms: Option<u64>,
        until_ms: Option<u64>,
        register_peers: Option<bool>,
        use_config: Option<bool>,
    },
    VaultList {},
    VaultRegister {
        kind: EntityKind,
        canonical: String,
        aliases: Option<Vec<String>>,
    },
    VaultForget {
        selector: String,
    },
    MemoryDelete {
        id: i64,
    },
    MemoryPurge {
        older_than_days: u64,
    },
}

struct McpResolvedBackend {
    backend: Box<dyn InferenceBackend>,
    target: JobTarget,
    ctx_tokens: Option<u32>,
    thinking_enabled: bool,
    _builtin_lease: Option<RuntimeLease>,
}

#[allow(clippy::too_many_arguments)]
fn acquire_builtin_runtime_seam(
    paths: &LlmPaths,
    model_path: std::path::PathBuf,
    model_id: &str,
    ctx_size: u32,
    idle_minutes: Option<u32>,
    startup_timeout: Duration,
    preferred_backend: BackendKind,
    fallback_backends: &[BackendKind],
) -> Result<RuntimeLease> {
    runtime::acquire_or_start_with_fallback(
        paths,
        &FallbackLaunchRequest {
            model_path,
            model_id: model_id.to_owned(),
            ctx_size,
            idle_minutes,
            startup_timeout,
            preferred_backend,
            fallback_backends: fallback_backends.to_vec(),
        },
    )
}

fn resolve_mcp_config_backend(data_dir: &Path, config: &GuiConfig) -> Result<McpResolvedBackend> {
    let timeout = Duration::from_secs(config.timeout_secs);
    let mut builtin_lease = None;
    if config.mode == BackendMode::BuiltinLocal {
        let llm_root = config.builtin.llm_root.as_deref().map(Path::new);
        let paths = LlmPaths::new(data_dir, llm_root);
        let manifest = manifests::model_manifest(config.builtin.preset.as_str())
            .context("unknown builtin model preset")?;
        let model_path = paths.model_path(manifest.local_filename);
        anyhow::ensure!(
            install::is_model_file_valid(&model_path, manifest.quantization),
            "builtin model {} is not installed",
            manifest.id
        );
        let hw = hardware::detect_hardware();
        let rec = hardware::recommend_for_hardware(&hw, Some(manifest.id));
        let lease = acquire_builtin_runtime_seam(
            &paths,
            model_path,
            manifest.id,
            config.builtin.ctx_size,
            config.builtin.idle_minutes,
            Duration::from_secs(120),
            rec.recommended_backend,
            &rec.fallback_backends,
        )?;
        builtin_lease = Some(lease);
    }

    let owned_tuple = builtin_lease.as_ref().map(|lease| {
        (
            lease.base_url(),
            lease.state.instance_id.clone(),
            lease.model_id().to_owned(),
            lease.state.ctx_size,
        )
    });
    // Hardcoded ExecutionSource::Mcp — MCP callers can never forge ScheduledDaily.
    let target = resolve_compilation_target(
        config,
        ExecutionSource::Mcp,
        false,
        owned_tuple
            .as_ref()
            .map(|(u, id, m, ctx)| (u.as_str(), id.as_str(), m.as_str(), *ctx)),
    )?;

    match target {
        CompilationTarget::BuiltinLocal {
            model, ctx_size, ..
        } => {
            let lease = builtin_lease
                .as_ref()
                .context("missing builtin runtime lease")?;
            let verified = verify_local_service_endpoint(&lease.base_url())?;
            let resolver = PinnedSocketResolver::new(vec![verified.socket_addr])?;
            let budget =
                crate::compile::TokenBudget::for_context(ctx_size as usize, config.analysis_think);
            let backend = OpenAiCompatBackend::new_with_resolver(
                &verified.base_url,
                Some(lease.api_key()),
                &model,
                timeout,
                None,
                resolver,
                None,
            )?
            .with_prompts(config.prompts.clone())
            .with_param_mode(ApiParamMode::LocalCompat)
            .with_enable_thinking(Some(config.analysis_think))
            .with_token_budget(typeriary_poc_privacy_gateway::gateway::TokenBudget {
                max_output_tokens: budget.output_reserve_tokens as u32,
                reasoning_tokens: None,
            });
            Ok(McpResolvedBackend {
                backend: Box::new(backend),
                target: JobTarget {
                    target_kind: "builtin_local".into(),
                    service_identity: lease.state.instance_id.clone(),
                    model_id: model,
                    routing_revision: config.routing_revision,
                    auth_scope: "mcp_config".into(),
                },
                ctx_tokens: Some(ctx_size),
                thinking_enabled: config.analysis_think,
                _builtin_lease: builtin_lease,
            })
        }
        CompilationTarget::ExternalLocal {
            base_url,
            origin,
            service_identity,
            model,
            routing_revision,
            ..
        } => {
            let verified = verify_local_service_endpoint(&base_url)?;
            let api_key = match (
                config.external_local.api_key.as_deref(),
                config.external_local.api_key_origin.as_deref(),
            ) {
                (Some(key), Some(bound)) if bound == origin => Some(key),
                _ => None,
            };
            let resolver = PinnedSocketResolver::new(vec![verified.socket_addr])?;
            let external_ctx = crate::local_llm::external::probe_external_model_context(
                &verified.base_url,
                api_key,
                &model,
                Duration::from_secs(3),
            );
            let budget = crate::compile::TokenBudget::for_context(
                external_ctx.unwrap_or(8_192),
                config.analysis_think,
            );
            let backend = OpenAiCompatBackend::new_with_resolver(
                &verified.base_url,
                api_key,
                &model,
                timeout,
                None,
                resolver,
                None,
            )?
            .with_prompts(config.prompts.clone())
            .with_param_mode(ApiParamMode::LocalCompat)
            .with_enable_thinking(Some(config.analysis_think))
            .with_token_budget(typeriary_poc_privacy_gateway::gateway::TokenBudget {
                max_output_tokens: budget.output_reserve_tokens as u32,
                reasoning_tokens: None,
            });
            Ok(McpResolvedBackend {
                backend: Box::new(backend),
                target: JobTarget {
                    target_kind: "external_local".into(),
                    service_identity,
                    model_id: model,
                    routing_revision,
                    auth_scope: "mcp_config".into(),
                },
                ctx_tokens: external_ctx.and_then(|c| u32::try_from(c).ok()),
                thinking_enabled: config.analysis_think,
                _builtin_lease: None,
            })
        }
        CompilationTarget::RemoteApi {
            endpoint,
            origin,
            model,
            routing_revision,
            ..
        } => {
            let verified = verify_public_https_endpoint(&endpoint)?;
            let api_key = match (
                config.remote_api.api_key.as_deref(),
                config.remote_api.api_key_origin.as_deref(),
            ) {
                (Some(key), Some(bound)) if bound == origin => Some(key),
                _ => None,
            };
            let resolver = verified.resolver()?;
            let backend = OpenAiCompatBackend::new_with_resolver(
                &verified.base_url,
                api_key,
                &model,
                timeout,
                None,
                resolver,
                None,
            )?
            .with_prompts(config.prompts.clone())
            .with_param_mode(ApiParamMode::RemoteStrict);
            Ok(McpResolvedBackend {
                backend: Box::new(backend),
                target: JobTarget {
                    target_kind: "remote_api".into(),
                    service_identity: origin,
                    model_id: model,
                    routing_revision,
                    auth_scope: "mcp_config".into(),
                },
                ctx_tokens: None,
                thinking_enabled: config.analysis_think,
                _builtin_lease: None,
            })
        }
        CompilationTarget::OfflineMock => {
            bail!("unexpected offline mock resolution for MCP use_config")
        }
    }
}

impl Tool {
    fn execute(self, dir: &Path) -> Result<Value> {
        let store = || MemoryStore::open(dir);
        Ok(match self {
            Self::Doctor {} => serde_json::to_value(run_doctor(dir))?,
            Self::GetStats {} => serde_json::to_value(store()?.stats()?)?,
            Self::RecallMemories {
                query,
                peer,
                app,
                limit,
            } => serde_json::to_value(store()?.recall(
                query.as_deref().unwrap_or_default(),
                peer.as_deref(),
                app.as_deref(),
                limit.unwrap_or(20),
            )?)?,
            Self::ListPeers {} => json!(store()?.stats()?.peers),
            Self::CompileReport {
                perspective,
                range,
                since_ms,
                until_ms,
                register_peers,
                use_config,
            } => {
                let range = CompileRange::resolve(range.unwrap_or_default(), since_ms, until_ms)?;
                if !use_config.unwrap_or(false) {
                    // Default offline mock: tagged with offline_mock provenance; does NOT acquire compile lease (RFC §5.1).
                    let mut vault = open_vault(dir)?;
                    let privacy_revision = vault.privacy_revision()?;
                    let exec = CompileExecutionContext {
                        backend_kind: Some("offline_mock"),
                        service_identity: Some("offline_mock"),
                        model_id: Some("offline_mock"),
                        prompt_version: Some(PROMPT_VERSION_PHASE1),
                        privacy_revision: Some(privacy_revision),
                        ..Default::default()
                    };
                    let report = compile_memories_in_range_with_budget(
                        &store()?,
                        &mut vault,
                        &mut Queue::in_memory()?,
                        &MockBackend::default(),
                        CompileSettings {
                            perspective,
                            range,
                            register_peers: register_peers.unwrap_or(false),
                            custom_prompt: None,
                            lease_ms: None,
                        },
                        &exec,
                        |_| Ok(()),
                    )
                    .map_err(|err| {
                        if let Some(exceeded) = err.downcast_ref::<CompileBudgetExceeded>() {
                            anyhow!("{}", format_budget_exceeded_json(exceeded))
                        } else {
                            err
                        }
                    })?;
                    return Ok(serde_json::to_value(report)?);
                }

                let cfg = GuiConfig::load(dir)?;
                let resolved = resolve_mcp_config_backend(dir, &cfg)?;
                let job_id = format!("mcp-{}-{}", std::process::id(), unix_time_ms());
                let coordinator = CompileCoordinator::new(dir);
                let mut lease_guard = coordinator.acquire(&job_id, ExecutionSource::Mcp)?;
                let _ = lease_guard.set_phase(CompilePhase::Preparing);

                let custom_prompt = cfg.prompts.for_perspective(perspective);
                let lease_ms = cfg.timeout_secs.saturating_add(60).saturating_mul(1000) as i64;
                let now_ms = unix_time_ms() as i64;
                let mem_store = store()?;
                let revisions = mem_store.revisions()?;
                let mut vault = open_vault(dir)?;
                let privacy_revision = vault.privacy_revision()?;

                let queue_v2 = QueueV2::open(dir.join("queue-v2.sqlite3"))?;
                queue_v2.enqueue(&NewJobV2 {
                    job_id: job_id.clone(),
                    purpose: "compile".into(),
                    execution_source: "mcp".into(),
                    target: resolved.target.clone(),
                    range_start_ms: range.since_ms.unwrap_or(0) as i64,
                    range_end_ms: range.until_ms.unwrap_or(now_ms.max(0) as u64) as i64,
                    tz_name: "local".into(),
                    project_filter: None,
                    perspective: perspective.to_string(),
                    prompt_version: PROMPT_VERSION_PHASE1.into(),
                    privacy_revision,
                    source_revision: revisions.source_revision,
                    source_refs_json: "{}".into(),
                    deadline_ms: now_ms.saturating_add(lease_ms),
                    created_at_ms: now_ms,
                })?;
                let claimed = queue_v2
                    .claim(&resolved.target, now_ms, lease_ms)?
                    .context("failed to claim newly enqueued MCP compile job")?;
                let _ = lease_guard.set_phase(CompilePhase::Running);

                let budget = resolved
                    .ctx_tokens
                    .map(|ctx| TokenBudget::for_context(ctx as usize, resolved.thinking_enabled))
                    .unwrap_or_else(TokenBudget::conservative_default);
                let exec = CompileExecutionContext {
                    budget: Some(budget),
                    backend_kind: Some(&resolved.target.target_kind),
                    service_identity: Some(&resolved.target.service_identity),
                    model_id: Some(&resolved.target.model_id),
                    prompt_version: Some(PROMPT_VERSION_PHASE1),
                    privacy_revision: Some(privacy_revision),
                    expected_destructive_revision: Some(revisions.destructive_revision),
                    ..Default::default()
                };

                let result = compile_memories_in_range_with_budget(
                    &mem_store,
                    &mut vault,
                    &mut Queue::in_memory()?,
                    resolved.backend.as_ref(),
                    CompileSettings {
                        perspective,
                        range,
                        register_peers: register_peers.unwrap_or(false),
                        custom_prompt,
                        lease_ms: Some(lease_ms),
                    },
                    &exec,
                    |_| Ok(()),
                );
                match result {
                    Ok(report) => {
                        let meta = json!({
                            "compilation_id": report.id,
                            "commit_count": report.commit_count,
                            "backend_kind": resolved.target.target_kind,
                        })
                        .to_string();
                        let _ = queue_v2.complete(
                            &job_id,
                            &resolved.target,
                            claimed.lease_generation,
                            unix_time_ms() as i64,
                            &meta,
                        );
                        drop(lease_guard);
                        serde_json::to_value(report)?
                    }
                    Err(err) => {
                        let scrubbed = scrub_saved_keys(dir, &err.to_string());
                        let _ = queue_v2.mark_failed(
                            &job_id,
                            &resolved.target,
                            claimed.lease_generation,
                            &scrubbed,
                        );
                        drop(lease_guard);
                        if let Some(exceeded) = err.downcast_ref::<CompileBudgetExceeded>() {
                            bail!("{}", format_budget_exceeded_json(exceeded));
                        }
                        bail!("{scrubbed}");
                    }
                }
            }
            Self::VaultList {} => serde_json::to_value(open_vault(dir)?.list_entities()?)?,
            Self::VaultRegister {
                kind,
                canonical,
                aliases,
            } => {
                let aliases = aliases.unwrap_or_default();
                let mut vault = open_vault(dir)?;
                let token = vault.register(
                    kind,
                    &canonical,
                    &aliases.iter().map(String::as_str).collect::<Vec<_>>(),
                )?;
                invalidate_queue_privacy_revision(dir, vault.privacy_revision()?)?;
                json!(token)
            }
            Self::VaultForget { selector } => {
                let mut vault = open_vault(dir)?;
                let removed = vault.forget(&selector)?;
                if removed {
                    invalidate_queue_privacy_revision(dir, vault.privacy_revision()?)?;
                }
                json!(removed)
            }
            Self::MemoryDelete { id } => json!(store()?.delete_commit(id)?),
            Self::MemoryPurge { older_than_days } => {
                json!(store()?.purge_older_than_days(older_than_days)?)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{ConfigUpdate, ExternalLocalUpdate, RemoteApiUpdate},
        store::NewCommit,
        test_support::ScratchDir,
    };

    fn reply(dir: &Path, method: &str, params: Value) -> Value {
        let request = json!({"jsonrpc":"2.0","id":"client-id","method":method,"params":params});
        let response: Value =
            serde_json::from_str(&handle_json_line(dir, &request.to_string()).unwrap()).unwrap();
        assert_eq!(response["id"], "client-id");
        assert_eq!(response["jsonrpc"], "2.0");
        response
    }

    #[test]
    fn handshake_notifications_ping_and_schemas() -> Result<()> {
        let dir = ScratchDir::new()?;
        let dir = dir.path();
        let init = &reply(dir, "initialize", json!({}))["result"];
        assert_eq!(
            init,
            &json!({"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"typeriary","version":env!("CARGO_PKG_VERSION")}})
        );
        for method in ["notifications/initialized", "ping", "unknown"] {
            assert!(
                handle_json_line(dir, &json!({"jsonrpc":"2.0","method":method}).to_string())
                    .is_none()
            );
        }
        assert_eq!(reply(dir, "ping", json!({}))["result"], json!({}));
        let listed = reply(dir, "tools/list", json!({}));
        let tools = listed["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 10);
        for name in [
            "doctor",
            "get_stats",
            "recall_memories",
            "list_peers",
            "compile_report",
            "vault_list",
            "vault_register",
            "vault_forget",
            "memory_delete",
            "memory_purge",
        ] {
            let tool = tools.iter().find(|t| t["name"] == name).unwrap();
            assert!(tool["description"].is_string());
            assert_eq!(tool["inputSchema"]["type"], "object");
        }
        Ok(())
    }

    #[test]
    fn calls_all_tools_against_one_local_store() -> Result<()> {
        let dir = ScratchDir::new()?;
        let dir = dir.path();
        GuiConfig::default()
            .updated(ConfigUpdate {
                mode: Some(BackendMode::RemoteApi),
                ..Default::default()
            })?
            .save(dir)?;
        let call = |name: &str, args: Value| -> Value {
            let r = reply(dir, "tools/call", json!({"name":name,"arguments":args}));
            let result = &r["result"];
            assert_eq!(result["isError"], false, "{name}: {result}");
            assert_eq!(result["content"][0]["type"], "text");
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
        };
        for (ts, text) in [(1, "Finish notes for Alice"), (2, "Second task")] {
            MemoryStore::open(dir)?.insert_commit(&NewCommit {
                dwell_ms: None,
                timestamp_ms: ts,
                text: text.into(),
                app: "editor".into(),
                window_title: "Notes".into(),
                peer_name: Some("Alice".into()),
                session_id: 1,
                origin: "Typing".into(),
                reason: "SendClear".into(),
            })?;
        }
        assert_eq!(call("doctor", json!({}))["ok"], true);
        MemoryStore::open(dir)?.insert_focus_dwell(&crate::store::NewFocusDwell {
            started_at_ms: 0,
            ended_at_ms: 2000,
            duration_ms: 2000,
            app: "editor".into(),
            window_title: "Notes".into(),
            peer_name: None,
            control_id: 1,
            commit_count: 0,
        })?;
        let stats = call("get_stats", json!({}));
        assert_eq!(stats["active_commits"], 2);
        assert_eq!(stats["total_dwell_ms"], 2000);
        assert_eq!(stats["by_app"][0]["dwell_sessions"], 1);
        assert_eq!(call("list_peers", json!({})), json!(["Alice"]));
        assert_eq!(
            call(
                "recall_memories",
                json!({"query":"inish","peer":"Alice","app":"editor","limit":1})
            )[0]["id"],
            1
        );
        assert_eq!(
            call(
                "vault_register",
                json!({"kind":"person","canonical":"Alice","aliases":["Al"]})
            ),
            "[P1]"
        );
        assert_eq!(call("vault_list", json!({}))[0]["aliases"], json!(["Al"]));
        let report = call(
            "compile_report",
            json!({"perspective":"weekly","range":"all","until_ms":1}),
        );
        assert_eq!(report["perspective"], "weekly");
        assert_eq!(report["commit_count"], 1);
        assert_eq!(report["backend_kind"], "offline_mock");
        assert_eq!(report["privacy_revision"], 2);
        assert!(!CompileCoordinator::new(dir).is_translation_paused_by_compile());
        assert!(!dir.join("queue.sqlite3").exists());
        assert!(!dir.join("queue-internal-compat.sqlite3").exists());
        assert_eq!(call("vault_forget", json!({"selector":"Al"})), true);
        assert!(call("vault_list", json!({})).as_array().unwrap().is_empty());
        assert_eq!(call("memory_delete", json!({"id":1})), true);
        assert_eq!(call("memory_purge", json!({"older_than_days":1})), 1);
        assert_eq!(call("get_stats", json!({}))["raw_commits"], 0);
        // Default compile_report masks peers without mutating the vault.
        let dir2 = ScratchDir::new()?;
        let mut s2 = MemoryStore::open(dir2.path())?;
        s2.insert_commit(&NewCommit {
            timestamp_ms: 1000,
            dwell_ms: None,
            app: "Weixin.exe".into(),
            window_title: "微信".into(),
            peer_name: Some("隐秘联系人".into()),
            session_id: 1,
            origin: "Typing".into(),
            reason: "SendClear".into(),
            text: "同步排期".into(),
        })?;
        drop(s2);
        let r2 = reply(
            dir2.path(),
            "tools/call",
            json!({"name":"compile_report","arguments":{"perspective":"daily"}}),
        );
        assert_ne!(r2["result"]["isError"], true);
        let text2 = r2["result"]["content"][0]["text"].as_str().unwrap();
        assert!(!text2.contains("隐秘联系人"));
        assert!(text2.contains("offline_mock"));
        assert!(open_vault(dir2.path())?.list_entities()?.is_empty());
        Ok(())
    }

    #[test]
    fn mcp_rejects_forbidden_override_and_execution_source_fields() -> Result<()> {
        let dir = ScratchDir::new()?;
        for bad_args in [
            json!({"perspective":"daily","execution_source":"scheduled_daily"}),
            json!({"perspective":"daily","source":"scheduled_daily"}),
            json!({"perspective":"daily","endpoint":"https://evil.example/v1"}),
            json!({"perspective":"daily","api_key":"sk-nope"}),
            json!({"perspective":"daily","translate":{"enabled":true}}),
        ] {
            let r = reply(
                dir.path(),
                "tools/call",
                json!({"name":"compile_report","arguments":bad_args}),
            );
            assert_eq!(r["result"]["isError"], true);
        }
        Ok(())
    }

    #[test]
    fn protocol_and_tool_errors_are_distinct_and_hide_bad_inputs() -> Result<()> {
        let dir = ScratchDir::new()?;
        let dir = dir.path();
        for (line, code) in [
            ("{", -32700),
            ("[]", -32600),
            ("null", -32600),
            (r#"{"jsonrpc":"1.0","method":"ping","id":1}"#, -32600),
            (r#"{"jsonrpc":"2.0","method":"ping","id":{}}"#, -32600),
        ] {
            let response: Value = serde_json::from_str(&handle_json_line(dir, line).unwrap())?;
            assert_eq!(response["error"]["code"], code);
            assert_eq!(response["id"], Value::Null);
        }
        assert_eq!(reply(dir, "unknown", json!({}))["error"]["code"], -32601);
        assert_eq!(reply(dir, "tools/call", json!({}))["error"]["code"], -32602);
        assert_eq!(reply(dir, "tools/call", json!(42))["error"]["code"], -32602);
        for (name, args) in [
            ("unknown", json!({})),
            ("memory_delete", json!({"id":"secret-fixture"})),
            ("memory_delete", json!([1])),
            ("memory_purge", json!({"older_than_days":-1})),
            ("memory_purge", json!({"older_than_days":0})),
            ("recall_memories", json!({})),
            ("vault_register", json!({"kind":"project","canonical":""})),
            ("compile_report", json!({"perspective":"daily"})),
        ] {
            let response = reply(dir, "tools/call", json!({"name":name,"arguments":args}));
            assert_eq!(response["result"]["isError"], true);
            assert!(!response.to_string().contains("secret-fixture"));
        }
        let batch = r#"[{"jsonrpc":"2.0","method":"notifications/initialized"},{"jsonrpc":"2.0","method":"ping","id":0}]"#;
        let replies: Value = serde_json::from_str(&handle_json_line(dir, batch).unwrap())?;
        assert_eq!(replies, json!([{"jsonrpc":"2.0","id":0,"result":{}}]));
        Ok(())
    }

    #[test]
    fn stdin_enforces_max_line_size_and_recovers_on_next_line() -> Result<()> {
        let dir = ScratchDir::new()?;
        let oversized = format!("{}\n", "x".repeat(MAX_MCP_LINE_BYTES + 1));
        let ping = format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":7,"method":"ping","params":{}})
        );
        let input = format!("{oversized}{ping}");
        let mut output = Vec::new();
        serve_stdio(dir.path(), io::Cursor::new(input.as_bytes()), &mut output)?;
        let lines: Vec<Value> = String::from_utf8(output)?
            .lines()
            .map(serde_json::from_str)
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["error"]["code"], -32600);
        assert_eq!(lines[1], json!({"jsonrpc":"2.0","id":7,"result":{}}));
        Ok(())
    }

    #[test]
    fn tool_errors_scrub_saved_v2_api_keys() -> Result<()> {
        let dir = ScratchDir::new()?;
        let ext_key = "sk-mcp-external-secret-1111";
        let remote_key = "sk-mcp-remote-secret-2222";
        GuiConfig::default()
            .updated(ConfigUpdate {
                external_local: Some(ExternalLocalUpdate {
                    base_url: Some("http://127.0.0.1:8080/v1".into()),
                    model: Some("local-m".into()),
                    api_key: Some(ext_key.into()),
                    ..Default::default()
                }),
                remote_api: Some(RemoteApiUpdate {
                    endpoint: Some("https://93.184.216.34/v1".into()),
                    model: Some("remote-m".into()),
                    api_key: Some(remote_key.into()),
                    ..Default::default()
                }),
                ..Default::default()
            })?
            .save(dir.path())?;
        let scrubbed = scrub_saved_keys(
            dir.path(),
            &format!("upstream failed with Bearer {ext_key} and {remote_key}"),
        );
        assert!(!scrubbed.contains(ext_key));
        assert!(!scrubbed.contains(remote_key));
        assert!(scrubbed.contains("[credential hidden]"));
        Ok(())
    }

    #[test]
    fn compile_report_real_inference_acquires_lease_and_uses_queue_v2() -> Result<()> {
        let dir = ScratchDir::new()?;
        let mut vault = open_vault(dir.path())?;
        vault.register(EntityKind::Person, "Alice", &[])?;
        let expected_rev = vault.privacy_revision()?;
        assert_eq!(expected_rev, 2);

        let server = tiny_http::Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
        let base_url = format!("http://{}/v1", server.server_addr());

        GuiConfig::default()
            .updated(ConfigUpdate {
                mode: Some(BackendMode::ExternalLocal),
                external_local: Some(ExternalLocalUpdate {
                    base_url: Some(base_url),
                    model: Some("fixture-model".into()),
                    ..Default::default()
                }),
                ..Default::default()
            })?
            .save(dir.path())?;

        MemoryStore::open(dir.path())?.insert_commit(&NewCommit {
            timestamp_ms: 1000,
            dwell_ms: None,
            app: "editor".into(),
            window_title: "Notes".into(),
            peer_name: None,
            session_id: 1,
            origin: "Typing".into(),
            reason: "SendClear".into(),
            text: "完成统一推理迁移".into(),
        })?;

        let worker = std::thread::spawn(move || {
            for _ in 0..8 {
                let Ok(Some(req)) = server.recv_timeout(Duration::from_secs(3)) else {
                    break;
                };
                let is_chat = req.url().ends_with("/chat/completions");
                let body = if is_chat {
                    json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": {
                                "role": "assistant",
                                "content": r#"{"main_work":["完成统一推理迁移"],"problems":[],"side_tracks":[]}"#
                            }
                        }]
                    })
                } else {
                    json!({"data": [{"id": "fixture-model"}]})
                };
                let resp = tiny_http::Response::from_string(body.to_string()).with_header(
                    tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                        .unwrap(),
                );
                let _ = req.respond(resp);
                if is_chat {
                    break;
                }
            }
        });

        let r = reply(
            dir.path(),
            "tools/call",
            json!({"name":"compile_report","arguments":{"perspective":"daily","use_config":true}}),
        );
        worker.join().unwrap();
        assert_eq!(r["result"]["isError"], false, "{r}");
        let report: Value =
            serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap())?;
        assert_eq!(report["backend_kind"], "external_local");
        assert_eq!(report["privacy_revision"], expected_rev);
        assert!(dir.path().join("queue-v2.sqlite3").exists());
        assert!(!dir.path().join("queue.sqlite3").exists());
        assert!(!dir.path().join("queue-internal-compat.sqlite3").exists());
        let queue_v2 = QueueV2::open(dir.path().join("queue-v2.sqlite3"))?;
        let job_id: String = rusqlite::Connection::open(dir.path().join("queue-v2.sqlite3"))?
            .query_row(
                "SELECT job_id FROM jobs_v2 ORDER BY created_at_ms DESC LIMIT 1",
                [],
                |row| row.get(0),
            )?;
        let job = queue_v2.get(&job_id)?.context("missing job_v2")?;
        assert_eq!(job.privacy_revision, expected_rev);
        // Stale pending job must be invalidated on vault_forget.
        queue_v2.enqueue(&NewJobV2 {
            job_id: "mcp-stale-priv-job".into(),
            purpose: "compile".into(),
            execution_source: "mcp".into(),
            target: job.target.clone(),
            range_start_ms: 0,
            range_end_ms: 1000,
            tz_name: "local".into(),
            project_filter: None,
            perspective: "daily".into(),
            prompt_version: PROMPT_VERSION_PHASE1.into(),
            privacy_revision: expected_rev,
            source_revision: 1,
            source_refs_json: "{}".into(),
            deadline_ms: 9_999_999_999_999,
            created_at_ms: 1,
        })?;
        let forget_r = reply(
            dir.path(),
            "tools/call",
            json!({"name":"vault_forget","arguments":{"selector":"Alice"}}),
        );
        assert_eq!(forget_r["result"]["isError"], false, "{forget_r}");
        let stale = queue_v2
            .get("mcp-stale-priv-job")?
            .context("missing stale job")?;
        assert_eq!(
            stale.state,
            typeriary_poc_privacy_gateway::queue::JobStateV2::Failed
        );
        // Lease must be released once compile finishes.
        assert!(!CompileCoordinator::new(dir.path()).is_translation_paused_by_compile());
        Ok(())
    }

    #[test]
    fn budget_exceeded_json_contains_structured_fields() {
        let exceeded = CompileBudgetExceeded {
            effective_ctx: 4096,
            allowed_input_tokens: 2816,
            required_tokens: 5000,
            suggested_since_ms: Some(100),
            suggested_until_ms: Some(200),
            reason: "input_exceeds_context_budget".into(),
        };
        let parsed: Value = serde_json::from_str(&format_budget_exceeded_json(&exceeded)).unwrap();
        assert_eq!(parsed["error"], "budget_exceeded");
        assert_eq!(parsed["effective_ctx"], 4096);
        assert_eq!(parsed["allowed_input_tokens"], 2816);
        assert_eq!(parsed["required_tokens"], 5000);
        assert_eq!(parsed["suggested_since_ms"], 100);
        assert_eq!(parsed["suggested_until_ms"], 200);
    }
}
