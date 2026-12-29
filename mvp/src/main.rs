mod cli;

use std::{
    env,
    io::{self, Write},
    path::Path,
    process::ExitCode,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde_json::json;
use typeriary::{
    compile::{
        CompileBudgetExceeded, CompileExecutionContext, CompileRange, CompileSettings,
        PROMPT_VERSION_PHASE1, TokenBudget, compile_memories_in_range_with_budget,
    },
    config::{BackendMode, ConfigSaveOutcome, GuiConfig, open_vault},
    daemon,
    doctor::run_doctor,
    inference::{
        CompilationTarget, CompileCoordinator, CompilePhase, ExecutionSource,
        resolve_compilation_target,
    },
    local_llm::{
        external::{self, CapacityDecision, ServiceReachability},
        hardware,
        install::{self, CancelToken, InstallOptions, LlmPaths},
        manifests::{self, BackendKind},
        runtime::{
            self, FallbackDownloadRequired, FallbackLaunchRequest, HealthStatus, RuntimeLease,
        },
    },
    mcp,
    net_util::{
        OfflineEndpointKind, PinnedSocketResolver, classify_endpoint_offline, parse_base_url,
        verify_local_service_endpoint, verify_public_https_endpoint,
    },
    store::MemoryStore,
};
use typeriary_poc_privacy_gateway::{
    compiler::SessionDiff,
    gateway::{ApiParamMode, InferenceBackend, MockBackend, OpenAiCompatBackend},
    queue::{JobTarget, NewJobV2, Queue, QueueV2},
    vault::Vault,
};
use zeroize::Zeroizing;

use cli::{
    Cli, Command, CompileOptions, GuiOptions, HELP, HudOptions, LlmAction, LlmOptions,
    ReportFormat, RimeAction, VoiceAction,
};

fn main() -> ExitCode {
    let cli =
        Cli::parse(env::args_os().skip(1)).inspect_err(|_| eprintln!("Use --help for usage."));
    match cli.and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("typeriary: {error:#}");
            if let Some(fb) = error.downcast_ref::<FallbackDownloadRequired>() {
                eprintln!(
                    "Run `typeriary llm install --backend {}` to install the fallback backend.",
                    fb.next_backend.as_str()
                );
            }
            ExitCode::FAILURE
        }
    }
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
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

fn scrub_cli_error(data_dir: &Path, message: &str, extra_secret: Option<&str>) -> String {
    let mut scrubbed = mcp::scrub_saved_keys(data_dir, message);
    if let Some(secret) = extra_secret {
        for candidate in [secret, secret.strip_prefix("Bearer ").unwrap_or(secret)] {
            if !candidate.is_empty() && scrubbed.contains(candidate) {
                scrubbed = scrubbed.replace(candidate, "[credential hidden]");
            }
        }
    }
    scrubbed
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
        Command::Llm(options) => run_llm(&data_dir, &options, cli.json, &mut output)?,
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
        Command::Voice(action) => {
            write_json(&mut output, &run_voice(&data_dir, action)?, cli.json)?
        }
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
            let mut vault = open_vault(&data_dir)?;
            let token = vault.register(
                kind.context("missing entity kind")?,
                &canonical,
                &aliases.iter().map(String::as_str).collect::<Vec<_>>(),
            )?;
            invalidate_queue_privacy_revision(&data_dir, vault.privacy_revision()?)?;
            if cli.json {
                write_json(&mut output, &token, true)?;
            } else {
                writeln!(output, "{token}")?;
            }
        }
        Command::VaultForget(selector) => {
            let mut vault = open_vault(&data_dir)?;
            let removed = vault.forget(&selector)?;
            if removed {
                invalidate_queue_privacy_revision(&data_dir, vault.privacy_revision()?)?;
            }
            write_json(&mut output, &removed, cli.json)?
        }
        Command::ConfigShow => {
            write_json(&mut output, &GuiConfig::load(&data_dir)?.public(), cli.json)?
        }
        Command::ConfigSet {
            update,
            expected_revision,
        } => {
            let outcome = GuiConfig::update_serialized(
                &data_dir,
                expected_revision,
                |_| Ok(()),
                |latest| latest.updated(*update),
            )?;
            match outcome {
                ConfigSaveOutcome::Saved { config, .. } => {
                    write_json(&mut output, &config.public(), cli.json)?
                }
                ConfigSaveOutcome::Conflict {
                    current_revision,
                    current_routing_revision,
                    conflicting_fields,
                } => {
                    let conflict = json!({
                        "error": "config_conflict",
                        "current_revision": current_revision,
                        "current_routing_revision": current_routing_revision,
                        "conflicting_fields": conflicting_fields,
                    });
                    if cli.json {
                        eprintln!("{conflict}");
                    }
                    bail!(
                        "configuration conflict (current_revision={current_revision}, current_routing_revision={current_routing_revision}, fields={})",
                        conflicting_fields.join(",")
                    );
                }
            }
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

fn discovered_service_state(svc: &external::DiscoveredService) -> &'static str {
    match svc.reachability {
        ServiceReachability::AuthRequired => "auth_required",
        ServiceReachability::Offline => "offline",
        ServiceReachability::ModelLoaded | ServiceReachability::Reachable => {
            if svc.capacity.can_accept_translation() == CapacityDecision::Busy {
                "busy"
            } else {
                "ready"
            }
        }
        ServiceReachability::LoadOnDemand => {
            if svc.capacity.can_accept_translation() == CapacityDecision::Busy {
                "busy"
            } else {
                "sleeping"
            }
        }
    }
}

fn find_installed_runtime(
    paths: &LlmPaths,
    preferred: BackendKind,
    fallbacks: &[BackendKind],
) -> Option<(BackendKind, std::path::PathBuf)> {
    let mut seen = Vec::with_capacity(1 + fallbacks.len());
    for cand in std::iter::once(preferred).chain(fallbacks.iter().copied()) {
        if seen.contains(&cand) {
            continue;
        }
        seen.push(cand);
        if let Some(exe) = install::installed_runtime_exe(paths, cand) {
            return Some((cand, exe));
        }
    }
    None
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

fn run_llm(
    data_dir: &Path,
    options: &LlmOptions,
    compact_json: bool,
    output: &mut impl Write,
) -> Result<()> {
    let config = GuiConfig::load(data_dir)?;
    let llm_root = options
        .llm_root
        .as_deref()
        .or_else(|| config.builtin.llm_root.as_deref().map(Path::new));
    let paths = LlmPaths::new(data_dir, llm_root);

    match options.action {
        LlmAction::Status => {
            let preset = options.preset.unwrap_or(config.builtin.preset);
            let hw = hardware::detect_hardware();
            let rec = hardware::recommend_for_hardware(&hw, Some(preset.as_str()));
            let model_manifest = manifests::model_manifest(preset.as_str());
            let model_path = model_manifest.map(|m| paths.model_path(m.local_filename));
            let model_installed = model_manifest
                .zip(model_path.as_deref())
                .is_some_and(|(m, p)| install::is_model_file_valid(p, m.quantization));
            let installed_runtime =
                find_installed_runtime(&paths, rec.recommended_backend, &rec.fallback_backends);
            let runtime_state = runtime::read_runtime_state(&paths).ok().flatten();
            let runtime_public = runtime_state.as_ref().map(|st| {
                let health =
                    runtime::probe_health_no_wake(&st.base_url(), Duration::from_millis(800));
                st.public_status(health)
            });
            let compile_busy = CompileCoordinator::new(data_dir).is_translation_paused_by_compile();

            let (state, external_status) = if compile_busy {
                ("busy", None)
            } else {
                match config.mode {
                    BackendMode::BuiltinLocal => {
                        if installed_runtime.is_none() || !model_installed {
                            ("uninstalled", None)
                        } else if let Some(ref pub_rt) = runtime_public {
                            let s = match pub_rt.health {
                                HealthStatus::Ready => "ready",
                                HealthStatus::Sleeping => "sleeping",
                                HealthStatus::Loading => "busy",
                                HealthStatus::Offline | HealthStatus::Error => "offline",
                            };
                            (s, None)
                        } else {
                            ("sleeping", None)
                        }
                    }
                    BackendMode::ExternalLocal => {
                        if config.external_local.base_url.trim().is_empty() {
                            ("offline", None)
                        } else {
                            let svc = external::probe_service_unauthenticated(
                                &config.external_local.base_url,
                                "configured",
                                Duration::from_millis(1200),
                            );
                            match svc {
                                None => ("offline", None),
                                Some(svc) => (discovered_service_state(&svc), Some(svc)),
                            }
                        }
                    }
                    BackendMode::RemoteApi => {
                        if config.remote_api.endpoint.trim().is_empty()
                            || config.remote_api.model.trim().is_empty()
                        {
                            ("offline", None)
                        } else if config.remote_api.api_key.is_none() {
                            ("auth_required", None)
                        } else {
                            ("ready", None)
                        }
                    }
                }
            };

            let payload = json!({
                "state": state,
                "mode": config.mode,
                "compile_busy": compile_busy,
                "llm_root": paths.llm_root,
                "builtin": {
                    "preset": preset.as_str(),
                    "ctx_size": config.builtin.ctx_size,
                    "idle_minutes": config.builtin.idle_minutes,
                    "runtime_installed": installed_runtime.is_some(),
                    "runtime_backend": installed_runtime.as_ref().map(|(b, _)| b.as_str()),
                    "runtime_build": manifests::LLAMA_CPP_BUILD_TAG,
                    "model_installed": model_installed,
                    "runtime_status": runtime_public,
                },
                "external_local": external_status,
                "hardware_recommendation": rec,
            });
            if compact_json {
                write_json(output, &payload, true)?;
            } else {
                writeln!(output, "state: {state}")?;
                writeln!(output, "mode: {:?}", config.mode)?;
                writeln!(output, "llm_root: {}", paths.llm_root.display())?;
                writeln!(
                    output,
                    "builtin: preset={} runtime_installed={} model_installed={}",
                    preset.as_str(),
                    installed_runtime.is_some(),
                    model_installed
                )?;
                writeln!(
                    output,
                    "recommended: backend={} model={}",
                    rec.recommended_backend.as_str(),
                    rec.recommended_model_id
                )?;
            }
        }
        LlmAction::Install => {
            let preset = options.preset.unwrap_or(config.builtin.preset);
            let hw = hardware::detect_hardware();
            let rec = hardware::recommend_for_hardware(&hw, Some(preset.as_str()));
            let backend = options.backend.unwrap_or(rec.recommended_backend);
            let install_opts = InstallOptions::default();
            let progress = |p: install::InstallProgress| {
                eprintln!("[{:?}] {}", p.phase, p.message);
            };
            let runtime_exe = install::install_runtime(&paths, backend, &install_opts, &progress)?;
            let model_path =
                install::install_preset_model(&paths, preset.as_str(), &install_opts, &progress)?;
            let payload = json!({
                "state": "sleeping",
                "installed": true,
                "preset": preset.as_str(),
                "backend": backend.as_str(),
                "build_tag": manifests::LLAMA_CPP_BUILD_TAG,
                "llm_root": paths.llm_root,
                "runtime_exe": runtime_exe,
                "model_path": model_path,
            });
            write_json(output, &payload, compact_json)?;
        }
        LlmAction::Import => {
            let preset = options.preset.unwrap_or(config.builtin.preset);
            let manifest =
                manifests::model_manifest(preset.as_str()).context("unknown model preset")?;
            let source_path = options
                .path
                .as_deref()
                .context("`llm import` requires --path")?;
            let (dest, asset) = install::import_local_model(
                &paths,
                source_path,
                manifest.quantization,
                &CancelToken::new(),
            )?;
            let payload = json!({
                "state": "sleeping",
                "imported": true,
                "preset": preset.as_str(),
                "model_path": dest,
                "manifest": asset,
            });
            write_json(output, &payload, compact_json)?;
        }
        LlmAction::Discover => {
            let saved_url = (!config.external_local.base_url.trim().is_empty())
                .then_some(config.external_local.base_url.as_str());
            let candidates = external::discover_candidates(saved_url, Duration::from_millis(1200));
            let entries: Vec<serde_json::Value> = candidates
                .iter()
                .map(|svc| {
                    json!({
                        "state": discovered_service_state(svc),
                        "service": svc,
                    })
                })
                .collect();
            let payload = json!({
                "candidates": entries,
                "count": entries.len(),
            });
            if compact_json {
                write_json(output, &payload, true)?;
            } else if entries.is_empty() {
                writeln!(output, "No local /v1 services discovered.")?;
            } else {
                for svc in &candidates {
                    writeln!(
                        output,
                        "{}  {}  strata={}  models={}  log_policy={:?}",
                        discovered_service_state(svc),
                        svc.base_url,
                        svc.is_strata,
                        svc.models.len(),
                        svc.request_log_policy
                    )?;
                }
            }
        }
        LlmAction::Unload => {
            let unloaded = runtime::stop_verified_managed_instance(&paths)?;
            typeriary::translate::clear_cached_builtin_lease();
            let payload = json!({
                "unloaded": unloaded,
                "scope": "managed_builtin",
                "state": "offline",
            });
            write_json(output, &payload, compact_json)?;
        }
    }
    Ok(())
}

#[cfg(windows)]
fn wait_rime_job(manager: &typeriary::rime_setup::RimeInstallManager) -> Result<serde_json::Value> {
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
fn run_rime_setup_job(
    dir: &Path,
    action: typeriary::rime_setup::RimeSetupAction,
) -> Result<serde_json::Value> {
    use typeriary::rime_setup::RimeInstallManager;
    let manager = RimeInstallManager::default();
    manager.start(action, vec![], GuiConfig::load(dir)?.rime_fuzzy)?;
    wait_rime_job(&manager)
}

#[cfg(windows)]
fn run_rime_setup_all(dir: &Path, include_grammar: bool) -> Result<serde_json::Value> {
    use typeriary::rime_setup::RimeInstallManager;
    let manager = RimeInstallManager::default();
    manager.start_setup_all(include_grammar, GuiConfig::load(dir)?.rime_fuzzy)?;
    wait_rime_job(&manager)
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
        RimeAction::SetupAll { include_grammar } => run_rime_setup_all(dir, include_grammar)?,
        RimeAction::RepairWeasel { redeploy } => {
            let fuzzy = GuiConfig::load(dir).unwrap_or_default().rime_fuzzy;
            serde_json::to_value(rime_setup::repair_weasel_if_needed(
                redeploy,
                &fuzzy,
                &|line| eprintln!("{line}"),
            )?)?
        }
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

struct ResolvedBackend {
    backend: Box<dyn InferenceBackend>,
    target: JobTarget,
    ctx_tokens: Option<u32>,
    thinking_enabled: bool,
    _builtin_lease: Option<RuntimeLease>,
}

fn build_explicit_backend(
    endpoint: &str,
    model: &str,
    api_key: Option<&str>,
    health_url: Option<&str>,
    timeout: Duration,
) -> Result<ResolvedBackend> {
    let uri = parse_base_url(endpoint)?;
    let is_https = uri
        .scheme_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("https"));
    let offline = classify_endpoint_offline(endpoint);

    // Local endpoints (loopback or owned NIC) use verify_local_service_endpoint;
    // non-local HTTPS endpoints must pass verify_public_https_endpoint with DNS pinning.
    let (target_kind, service_identity, resolver, param_mode, canonical_url) = match offline {
        OfflineEndpointKind::Loopback => {
            let verified = verify_local_service_endpoint(endpoint)?;
            (
                "external_local",
                verified.service_identity,
                PinnedSocketResolver::new(vec![verified.socket_addr])?,
                ApiParamMode::LocalCompat,
                verified.base_url,
            )
        }
        _ if !is_https => {
            let verified = verify_local_service_endpoint(endpoint)?;
            (
                "external_local",
                verified.service_identity,
                PinnedSocketResolver::new(vec![verified.socket_addr])?,
                ApiParamMode::LocalCompat,
                verified.base_url,
            )
        }
        _ => match verify_local_service_endpoint(endpoint) {
            Ok(verified) => (
                "external_local",
                verified.service_identity,
                PinnedSocketResolver::new(vec![verified.socket_addr])?,
                ApiParamMode::LocalCompat,
                verified.base_url,
            ),
            Err(_) => {
                let verified = verify_public_https_endpoint(endpoint)?;
                let resolver = verified.resolver()?;
                (
                    "remote_api",
                    verified.origin,
                    resolver,
                    ApiParamMode::RemoteStrict,
                    verified.base_url,
                )
            }
        },
    };

    let backend = OpenAiCompatBackend::new_with_resolver(
        &canonical_url,
        api_key,
        model,
        timeout,
        health_url,
        resolver,
        None,
    )?
    .with_param_mode(param_mode);

    Ok(ResolvedBackend {
        backend: Box::new(backend),
        target: JobTarget {
            target_kind: target_kind.to_owned(),
            service_identity,
            model_id: model.trim().to_owned(),
            routing_revision: 0,
            auth_scope: "cli_explicit".to_owned(),
        },
        ctx_tokens: None,
        thinking_enabled: false,
        _builtin_lease: None,
    })
}

fn build_config_backend(data_dir: &Path, config: &GuiConfig) -> Result<ResolvedBackend> {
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
            "builtin model {} is not installed; run `typeriary llm install --preset {}`",
            manifest.id,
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
    let target = resolve_compilation_target(
        config,
        ExecutionSource::Cli,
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
            let budget = typeriary::compile::TokenBudget::for_context(
                ctx_size as usize,
                config.analysis_think,
            );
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
            Ok(ResolvedBackend {
                backend: Box::new(backend),
                target: JobTarget {
                    target_kind: "builtin_local".into(),
                    service_identity: lease.state.instance_id.clone(),
                    model_id: model,
                    routing_revision: config.routing_revision,
                    auth_scope: "cli_config".into(),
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
            let external_ctx = typeriary::local_llm::external::probe_external_model_context(
                &verified.base_url,
                api_key,
                &model,
                Duration::from_secs(3),
            );
            let budget = typeriary::compile::TokenBudget::for_context(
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
            Ok(ResolvedBackend {
                backend: Box::new(backend),
                target: JobTarget {
                    target_kind: "external_local".into(),
                    service_identity,
                    model_id: model,
                    routing_revision,
                    auth_scope: "cli_config".into(),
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
            Ok(ResolvedBackend {
                backend: Box::new(backend),
                target: JobTarget {
                    target_kind: "remote_api".into(),
                    service_identity: origin,
                    model_id: model,
                    routing_revision,
                    auth_scope: "cli_config".into(),
                },
                ctx_tokens: None,
                thinking_enabled: config.analysis_think,
                _builtin_lease: None,
            })
        }
        CompilationTarget::OfflineMock => {
            bail!("unexpected offline mock resolution for --use-config")
        }
    }
}

fn format_budget_exceeded_error(exceeded: &CompileBudgetExceeded, format: ReportFormat) -> String {
    match format {
        ReportFormat::Json => json!({
            "error": "budget_exceeded",
            "reason": exceeded.reason,
            "effective_ctx": exceeded.effective_ctx,
            "allowed_input_tokens": exceeded.allowed_input_tokens,
            "required_tokens": exceeded.required_tokens,
            "suggested_since_ms": exceeded.suggested_since_ms,
            "suggested_until_ms": exceeded.suggested_until_ms,
        })
        .to_string(),
        ReportFormat::Markdown => exceeded.to_string(),
    }
}

fn run_compile(data_dir: &Path, options: &CompileOptions, output: &mut impl Write) -> Result<()> {
    let range = CompileRange::resolve(options.range, options.since_ms, options.until_ms)?;
    let remote = &options.remote;
    let stdin_key: Option<Zeroizing<String>> = if remote.api_key_stdin {
        Some(cli::read_api_key_from_reader(io::stdin().lock())?)
    } else {
        None
    };

    let use_real_inference = remote.endpoint.is_some() || options.use_config;
    if !use_real_inference {
        // Offline mock: never acquires CompileCoordinator lease (RFC §5.1) and never touches legacy queue.sqlite3.
        let store = MemoryStore::open(data_dir)?;
        let mut vault = open_vault(data_dir)?;
        let privacy_revision = vault.privacy_revision()?;
        let mut queue = Queue::in_memory()?;
        let backend = MockBackend::default();
        let exec = CompileExecutionContext {
            backend_kind: Some("offline_mock"),
            service_identity: Some("offline_mock"),
            model_id: Some("offline_mock"),
            prompt_version: Some(PROMPT_VERSION_PHASE1),
            privacy_revision: Some(privacy_revision),
            ..Default::default()
        };
        let report = compile_memories_in_range_with_budget(
            &store,
            &mut vault,
            &mut queue,
            &backend,
            CompileSettings {
                perspective: options.perspective,
                range,
                register_peers: options.register_peers,
                custom_prompt: None,
                lease_ms: None,
            },
            &exec,
            |diff| {
                if options.audit {
                    write_audit(&mut io::stderr().lock(), diff)?;
                }
                Ok(())
            },
        )
        .map_err(|err| {
            if let Some(exceeded) = err.downcast_ref::<CompileBudgetExceeded>() {
                anyhow!("{}", format_budget_exceeded_error(exceeded, options.format))
            } else {
                anyhow!("{}", scrub_cli_error(data_dir, &err.to_string(), None))
            }
        })?;
        match options.format {
            ReportFormat::Markdown => write!(output, "{}", report.report_markdown)?,
            ReportFormat::Json => writeln!(output, "{}", report.report_json)?,
        }
        return Ok(());
    }

    let extra_secret = stdin_key.as_ref().map(|k| k.as_str());
    let loaded_config = if options.use_config && remote.endpoint.is_none() {
        Some(GuiConfig::load(data_dir).map_err(|err| {
            anyhow!(
                "{}",
                scrub_cli_error(data_dir, &err.to_string(), extra_secret)
            )
        })?)
    } else {
        None
    };

    let resolved = match (&remote.endpoint, &remote.model) {
        (Some(endpoint), Some(model)) => build_explicit_backend(
            endpoint,
            model,
            extra_secret,
            remote.health_url.as_deref(),
            remote.timeout.unwrap_or(Duration::from_secs(30)),
        ),
        _ => {
            let cfg = loaded_config
                .as_ref()
                .context("missing configuration for --use-config")?;
            build_config_backend(data_dir, cfg)
        }
    }
    .map_err(|err| {
        anyhow!(
            "{}",
            scrub_cli_error(data_dir, &err.to_string(), extra_secret)
        )
    })?;

    let job_id = format!("cli-{}-{}", std::process::id(), unix_now_ms());
    let coordinator = CompileCoordinator::new(data_dir);
    let mut lease_guard = coordinator.acquire(&job_id, ExecutionSource::Cli)?;
    let _ = lease_guard.set_phase(CompilePhase::Preparing);

    let custom_prompt = loaded_config
        .as_ref()
        .and_then(|cfg| cfg.prompts.for_perspective(options.perspective));
    let timeout_secs = loaded_config
        .as_ref()
        .map(|cfg| cfg.timeout_secs)
        .unwrap_or_else(|| remote.timeout.map_or(30, |d| d.as_secs()));
    let lease_ms = timeout_secs.saturating_add(60).saturating_mul(1000) as i64;
    let now_ms = unix_now_ms() as i64;

    let store = MemoryStore::open(data_dir)?;
    let revisions = store.revisions()?;
    let mut vault = open_vault(data_dir)?;
    let privacy_revision = vault.privacy_revision()?;
    let queue_v2 =
        QueueV2::open(data_dir.join("queue-v2.sqlite3")).context("open compilation queue-v2")?;
    queue_v2.enqueue(&NewJobV2 {
        job_id: job_id.clone(),
        purpose: "compile".into(),
        execution_source: "cli".into(),
        target: resolved.target.clone(),
        range_start_ms: range.since_ms.unwrap_or(0) as i64,
        range_end_ms: range.until_ms.unwrap_or(now_ms.max(0) as u64) as i64,
        tz_name: "local".into(),
        project_filter: None,
        perspective: options.perspective.to_string(),
        prompt_version: PROMPT_VERSION_PHASE1.into(),
        privacy_revision,
        source_revision: revisions.source_revision,
        source_refs_json: "{}".into(),
        deadline_ms: now_ms.saturating_add(lease_ms),
        created_at_ms: now_ms,
    })?;
    let claimed = queue_v2
        .claim(&resolved.target, now_ms, lease_ms)?
        .context("failed to claim newly enqueued CLI compile job")?;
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

    let mut inner_queue = Queue::in_memory()?;
    let compile_result = compile_memories_in_range_with_budget(
        &store,
        &mut vault,
        &mut inner_queue,
        resolved.backend.as_ref(),
        CompileSettings {
            perspective: options.perspective,
            range,
            register_peers: options.register_peers,
            custom_prompt,
            lease_ms: Some(lease_ms),
        },
        &exec,
        |diff| {
            if options.audit {
                write_audit(&mut io::stderr().lock(), diff)?;
            }
            Ok(())
        },
    );

    match compile_result {
        Ok(report) => {
            let result_meta = json!({
                "compilation_id": report.id,
                "commit_count": report.commit_count,
                "backend_kind": resolved.target.target_kind,
            })
            .to_string();
            let _ = queue_v2.complete(
                &job_id,
                &resolved.target,
                claimed.lease_generation,
                unix_now_ms() as i64,
                &result_meta,
            );
            drop(lease_guard);
            match options.format {
                ReportFormat::Markdown => write!(output, "{}", report.report_markdown)?,
                ReportFormat::Json => writeln!(output, "{}", report.report_json)?,
            }
            Ok(())
        }
        Err(err) => {
            let scrubbed_msg = scrub_cli_error(data_dir, &err.to_string(), extra_secret);
            let _ = queue_v2.mark_failed(
                &job_id,
                &resolved.target,
                claimed.lease_generation,
                &scrubbed_msg,
            );
            drop(lease_guard);
            if let Some(exceeded) = err.downcast_ref::<CompileBudgetExceeded>() {
                bail!("{}", format_budget_exceeded_error(exceeded, options.format));
            }
            bail!("{scrubbed_msg}");
        }
    }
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

    #[test]
    fn scrub_cli_error_hides_extra_stdin_key() -> Result<()> {
        let dir = tempfile_scratch()?;
        let secret = "sk-cli-stdin-secret-776655";
        let scrubbed = scrub_cli_error(
            &dir.0,
            &format!("auth failed: Bearer {secret}"),
            Some(secret),
        );
        assert!(!scrubbed.contains(secret));
        assert!(scrubbed.contains("[credential hidden]"));
        Ok(())
    }

    #[test]
    fn cli_compile_records_vault_privacy_revision_and_avoids_compat_queue() -> Result<()> {
        use typeriary::store::NewCommit;
        use typeriary_poc_privacy_gateway::{queue::JobStateV2, vault::EntityKind};

        let dir = tempfile_scratch()?;
        let data_dir = &dir.0;
        let mut vault = open_vault(data_dir)?;
        vault.register(EntityKind::Person, "Alice", &[])?;
        let expected_rev = vault.privacy_revision()?;
        assert_eq!(expected_rev, 2);

        MemoryStore::open(data_dir)?.insert_commit(&NewCommit {
            timestamp_ms: 1000,
            dwell_ms: None,
            app: "editor".into(),
            window_title: "Notes".into(),
            peer_name: Some("Alice".into()),
            session_id: 1,
            origin: "Typing".into(),
            reason: "SendClear".into(),
            text: "完成隐私版本修复".into(),
        })?;

        // 1. Offline mock compile records real privacy_revision on StoredCompilation.
        let mock_cli = Cli::parse(
            ["compile", "--format", "json"]
                .into_iter()
                .map(std::ffi::OsString::from),
        )?;
        let Command::Compile(mock_opts) = mock_cli.command else {
            bail!("expected compile command");
        };
        let mut out = Vec::new();
        run_compile(data_dir, &mock_opts, &mut out)?;
        let mock_comp = MemoryStore::open(data_dir)?
            .list_compilations(None, 10)?
            .into_iter()
            .next()
            .context("missing mock compilation")?;
        assert_eq!(mock_comp.privacy_revision, Some(expected_rev));
        assert!(!data_dir.join("queue-internal-compat.sqlite3").exists());

        // 2. Real inference compile records real privacy_revision in queue-v2 and StoredCompilation.
        let server = tiny_http::Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
        let endpoint = format!("http://{}/v1", server.server_addr());
        let worker = std::thread::spawn(move || {
            for _ in 0..4 {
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
                                "content": r#"{"main_work":["完成隐私版本修复"],"problems":[],"side_tracks":[]}"#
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

        let real_cli = Cli::parse(
            [
                "compile",
                "--endpoint",
                endpoint.as_str(),
                "--model",
                "fixture-model",
                "--format",
                "json",
            ]
            .into_iter()
            .map(std::ffi::OsString::from),
        )?;
        let Command::Compile(real_opts) = real_cli.command else {
            bail!("expected compile command");
        };
        let mut real_out = Vec::new();
        run_compile(data_dir, &real_opts, &mut real_out)?;
        worker.join().unwrap();

        assert!(!data_dir.join("queue-internal-compat.sqlite3").exists());
        assert!(!data_dir.join("queue.sqlite3").exists());

        let latest = MemoryStore::open(data_dir)?
            .list_compilations(None, 10)?
            .into_iter()
            .next()
            .context("missing real compilation")?;
        assert_eq!(latest.privacy_revision, Some(expected_rev));

        let queue_v2 = QueueV2::open(data_dir.join("queue-v2.sqlite3"))?;
        let job_id: String = rusqlite::Connection::open(data_dir.join("queue-v2.sqlite3"))?
            .query_row(
                "SELECT job_id FROM jobs_v2 ORDER BY created_at_ms DESC LIMIT 1",
                [],
                |row| row.get(0),
            )?;
        let job = queue_v2.get(&job_id)?.context("missing job_v2")?;
        assert_eq!(job.privacy_revision, expected_rev);
        assert_eq!(job.state, JobStateV2::Done);

        // 3. Vault register invalidates stale pending job in queue-v2.sqlite3.
        let stale_job_id = "cli-stale-priv-job";
        queue_v2.enqueue(&NewJobV2 {
            job_id: stale_job_id.into(),
            purpose: "compile".into(),
            execution_source: "cli".into(),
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
        let reg_cli = Cli::parse(
            [
                "--data-dir",
                data_dir.to_str().unwrap(),
                "vault",
                "register",
                "--kind",
                "person",
                "Bob",
            ]
            .into_iter()
            .map(std::ffi::OsString::from),
        )?;
        run(reg_cli)?;
        let stale = queue_v2.get(stale_job_id)?.context("missing stale job")?;
        assert_eq!(stale.state, JobStateV2::Failed);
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
