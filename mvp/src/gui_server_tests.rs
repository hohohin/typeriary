use std::fs;

use typeriary_poc_privacy_gateway::JobStateV2;

use super::*;
use crate::test_support::ScratchDir;

struct Client<'a> {
    server: &'a GuiServer,
    agent: ureq::Agent,
}

impl<'a> Client<'a> {
    fn new(server: &'a GuiServer) -> Self {
        let agent = ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .proxy(None)
                .timeout_global(Some(Duration::from_secs(5)))
                .http_status_as_error(false)
                .build(),
        );
        Self { server, agent }
    }

    fn get(&self, path: &str) -> Result<Value> {
        let mut response = self
            .agent
            .get(format!("{}{path}", self.server.base_url))
            .header(TOKEN_HEADER, &self.server.state.token)
            .call()?;
        assert_eq!(response.status(), 200, "GET {path}");
        assert_eq!(response.headers()["Cache-Control"], "no-store");
        Ok(response.body_mut().read_json()?)
    }

    fn post(&self, path: &str, body: Value) -> Result<Value> {
        let mut response = self
            .agent
            .post(format!("{}{path}", self.server.base_url))
            .header(TOKEN_HEADER, &self.server.state.token)
            .send_json(body)?;
        let body: Value = response.body_mut().read_json()?;
        assert_eq!(response.status(), 200, "POST {path}: {body}");
        assert_eq!(response.headers()["Cache-Control"], "no-store");
        Ok(body)
    }

    fn post_raw(&self, path: &str, body: Value) -> Result<(u16, Value)> {
        let mut response = self
            .agent
            .post(format!("{}{path}", self.server.base_url))
            .header(TOKEN_HEADER, &self.server.state.token)
            .send_json(body)?;
        let status = response.status().as_u16();
        let body: Value = response.body_mut().read_json()?;
        Ok((status, body))
    }

    fn expect_error(&self, path: &str, input: Option<Value>, status: u16) -> Result<Value> {
        let url = format!("{}{path}", self.server.base_url);
        let mut response = if let Some(input) = input {
            self.agent
                .post(url)
                .header(TOKEN_HEADER, &self.server.state.token)
                .send_json(input)?
        } else {
            self.agent
                .get(url)
                .header(TOKEN_HEADER, &self.server.state.token)
                .call()?
        };
        assert_eq!(response.status(), status, "{path}");
        let error: Value = response.body_mut().read_json()?;
        if status == 423 {
            assert_eq!(
                error,
                json!({"locked": true, "error": "记忆库已锁定，请先输入密码解锁"})
            );
        } else {
            assert!(error["error"].is_string(), "{path}: {error}");
        }
        Ok(error)
    }
}

fn seed_memories(dir: &Path) -> Result<()> {
    let mut store = MemoryStore::open(dir)?;
    for (idx, text) in ["周报草稿 alpha", "项目 beta 决策", "交接清单 gamma"]
        .into_iter()
        .enumerate()
    {
        store.insert_commit(
            &typeriary_poc_privacy_gateway::ingest::CapturedCommit {
                timestamp_ms: 1_700_000_000_000 + idx as u64 * 1000,
                dwell_ms: Some(2500),
                text: text.into(),
                process_name: "WeChat.exe".into(),
                window_title: "测试会话".into(),
                peer_name: Some("Alice".into()),
                origin: "rime".into(),
                reason: "enter".into(),
                session_id: 1,
            }
            .into(),
        )?;
    }
    Ok(())
}

#[test]
fn authenticates_page_enforces_strict_csp_and_exposes_v1_ui() -> Result<()> {
    let dir = ScratchDir::new()?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);

    for path in [
        "/",
        "/?token=wrong",
        "/api/state",
        "/api/compile",
        "/unknown",
    ] {
        let response = client
            .agent
            .get(format!("{}{path}", server.base_url))
            .call()?;
        assert_eq!(response.status(), 401, "{path}");
        assert_eq!(response.headers()["Cache-Control"], "no-store");
    }

    // Legacy /api/legacy-llm/setup route does not exist.
    assert!(client.expect_error("/api/legacy-llm/setup", None, 404)?["error"].is_string());
    assert!(
        client.expect_error("/api/legacy-llm/setup", Some(json!({})), 404)?["error"].is_string()
    );

    let mut page = client.agent.get(server.url()).call()?;
    assert_eq!(page.status(), 200);
    let csp = page.headers()["Content-Security-Policy"]
        .to_str()?
        .to_owned();
    let nonce1 = csp
        .split("; ")
        .find_map(|d| d.strip_prefix("script-src 'nonce-")?.strip_suffix('\''))
        .context("missing script-src nonce")?
        .to_owned();
    assert_eq!(nonce1.len(), 32);
    assert_ne!(nonce1, server.state.token);
    assert!(
        csp.split("; ")
            .any(|d| d == format!("style-src 'nonce-{nonce1}'"))
    );

    let html = page.body_mut().read_to_string()?;
    assert!(html.contains(&format!(r#"<style nonce="{nonce1}">"#)));
    assert!(html.contains(&format!(r#"<script nonce="{nonce1}">"#)));

    // Strict CSP guarantees: zero inline style= or on*= attributes, zero legacy APIs.
    let lower = html.to_ascii_lowercase();
    assert!(
        !lower.contains(r#"style=""#),
        "found inline style attribute"
    );
    for ev in [
        "onclick=",
        "onchange=",
        "oninput=",
        "onsubmit=",
        "onload=",
        "onerror=",
        "onkeydown=",
    ] {
        assert!(!lower.contains(ev), "found inline handler {ev}");
    }
    assert!(!html.contains("window.confirm"));
    assert!(!html.contains("innerHTML"));
    assert!(!html.contains("execCommand"));
    assert!(!html.contains("/api/legacy-llm/setup"));
    assert!(!html.contains("translate-provider"));
    assert!(!html.contains("translate-api-url"));
    assert!(!html.contains("__TYPERIARY_TOKEN__"));
    assert!(!html.contains("__TYPERIARY_NONCE__"));

    // New 3-tab model config, read-only translate local target, and compile cancel/budget IDs.
    for id in [
        "mode-builtin",
        "mode-external",
        "mode-remote",
        "builtin-panel",
        "external-panel",
        "api-panel",
        "builtin-idle-minutes",
        "llm-root",
        "builtin-unload",
        "builtin-remove",
        "setup-cancel",
        "setup-retry",
        "ext-discover",
        "ext-monitor-warning",
        "ext-model-select",
        "ext-toggle-key",
        "ext-unload-auth-revoke",
        "ext-switch",
        "translate-local-target-card",
        "translate-configure-local",
        "translate-backend-segmented",
        "translate-cloud-panel",
        "translate-cloud-providers",
        "translate-cloud-fixed-model",
        "translate-cloud-custom-fields",
        "translate-cloud-custom-endpoint",
        "translate-cloud-custom-model",
        "translate-cloud-api-key",
        "translate-cloud-reuse-key",
        "translate-cloud-debounce",
        "translate-cloud-save",
        "compile-cancel",
        "compile-job-meta",
        "compile-budget-notice",
        "compile-budget-apply",
    ] {
        assert!(html.contains(&format!(r#"id="{id}""#)), "missing #{id}");
    }
    assert!(!html.contains(r#"id="translate-cloud-model-select""#));
    assert!(html.contains("doubao-seed-2-1-lite-260915"));
    assert!(!html.contains("doubao-seed-1-6-flash-250828"));
    assert!(html.contains("用于隐私复盘（实时翻译可在「实时翻译」页独立切换本机或内置云端链路）"));
    assert!(html.contains("内置模型"));
    assert!(html.contains("本机引擎"));
    assert!(html.contains("远程 API"));

    // Nonce rotates on every GET /.
    let page2 = client.agent.get(server.url()).call()?;
    let csp2 = page2.headers()["Content-Security-Policy"]
        .to_str()?
        .to_owned();
    let nonce2 = csp2
        .split("; ")
        .find_map(|d| d.strip_prefix("script-src 'nonce-")?.strip_suffix('\''))
        .context("missing second script-src nonce")?
        .to_owned();
    assert_ne!(nonce2, nonce1);
    Ok(())
}

#[test]
fn config_revision_409_conflict_vs_unrelated_merge_and_legacy_400_rejection() -> Result<()> {
    let dir = ScratchDir::new()?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);

    let initial = client.get("/api/state")?;
    assert_eq!(initial["config_revision"], 0);
    assert_eq!(initial["routing_revision"], 0);
    assert_eq!(initial["config"]["config_revision"], 0);
    assert!(initial.get("local_llm").is_some());
    assert!(initial.get("external_local").is_some());
    assert!(initial.get("active_local_target").is_some());
    assert!(initial["local_llm"].get("migration_candidates").is_none());
    assert!(initial.get("legacy_llm").is_none());

    // Reject ALL removed legacy independent translate API fields with HTTP 400 without leaking secrets.
    for field in [
        "provider_mode",
        "local_model",
        "api_endpoint",
        "api_model",
        "api_key",
        "clear_api_key",
    ] {
        let secret = "sk-never-echo-this-secret";
        let err = client.expect_error(
            "/api/config",
            Some(json!({ "translate": { field: secret } })),
            400,
        )?;
        assert!(!err.to_string().contains(secret));
    }

    // Reject unknown mode with HTTP 400.
    client.expect_error(
        "/api/config",
        Some(json!({ "mode": "legacy_v1_mode" })),
        400,
    )?;
    client.expect_error("/api/config", Some(json!({ "mode": "custom_api" })), 400)?;
    client.expect_error("/api/config", Some(json!({ "mode": "unknown_xyz" })), 400)?;

    // Save window_bounds (rev 0 -> 1, routing_revision stays 0).
    let saved1 = client.post(
        "/api/config",
        json!({
            "expected_revision": 0,
            "window_bounds": { "x": 10, "y": 20, "width": 1100, "height": 760, "maximized": false }
        }),
    )?;
    assert_eq!(saved1["config_revision"], 1);
    assert_eq!(saved1["routing_revision"], 0);

    // Stale expected_revision=0 modifying UNRELATED field (builtin.preset) merges cleanly!
    let saved2 = client.post(
        "/api/config",
        json!({
            "expected_revision": 0,
            "builtin": { "preset": "qwen3.5-4b", "idle_minutes": null }
        }),
    )?;
    assert_eq!(saved2["config_revision"], 2);
    assert_eq!(saved2["routing_revision"], 1);
    assert_eq!(saved2["builtin"]["preset"], "qwen3.5-4b");
    assert!(saved2["builtin"]["idle_minutes"].is_null());
    // Unrelated window_bounds from rev 1 must be preserved!
    assert_eq!(saved2["window_bounds"]["width"], 1100);

    // Stale expected_revision=1 modifying SAME field (builtin.preset) returns HTTP 409!
    let (status, conflict) = client.post_raw(
        "/api/config",
        json!({
            "expected_revision": 1,
            "builtin": { "preset": "qwen3.5-9b" }
        }),
    )?;
    assert_eq!(status, 409, "{conflict}");
    assert_eq!(conflict["current_revision"], 2);
    assert_eq!(conflict["current_routing_revision"], 1);
    let fields = conflict["conflicting_fields"].as_array().unwrap();
    assert!(fields.iter().any(|f| f == "builtin.preset"), "{conflict}");

    // Remote API key is DPAPI-encrypted and never echoed in /api/state or /api/config.
    const KEY: &str = "sk-test-remote-secret-1234";
    let rem = client.post(
        "/api/config",
        json!({
            "mode": "remote_api",
            "remote_api": {
                "endpoint": "https://api.example.com/v1",
                "model": "gpt-test",
                "api_key": KEY,
            }
        }),
    )?;
    assert_eq!(rem["remote_api"]["has_api_key"], true);
    assert_eq!(rem["remote_api"]["api_key_hint"], "sk-...1234");
    assert!(rem["remote_api"].get("api_key").is_none());
    let state = client.get("/api/state")?;
    assert!(!state.to_string().contains(KEY));
    Ok(())
}

#[test]
fn privacy_lock_gates_all_new_routes_and_redacts_locked_state() -> Result<()> {
    let dir = ScratchDir::new()?;
    seed_memories(dir.path())?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);

    // Configure external/remote targets + prompt + compile job before locking.
    client.post(
        "/api/config",
        json!({
            "mode": "remote_api",
            "external_local": {
                "base_url": "http://127.0.0.1:8080/v1",
                "model": "private-local-model"
            },
            "remote_api": {
                "endpoint": "https://secret.example.com/v1",
                "model": "secret-remote-model",
                "api_key": "sk-secret-key-9999"
            },
            "prompts": { "daily": "fixture-secret-prompt" }
        }),
    )?;
    {
        let mut job = server.state.compile.lock().unwrap();
        job.job_id = Some("gui-secret-job-1".into());
        job.execution_source = Some(ExecutionSource::ManualGui);
        job.running = true;
        job.phase = "running";
        job.error = Some("fixture-secret-error".into());
        job.audit.push(AuditRow {
            session_index: 0,
            start_byte: 0,
            end_byte: 4,
            original_span: "fixture-secret-span".into(),
            masked_token: "[P1]".into(),
            rule_source: RuleSource::EntityPerson,
        });
    }

    let pass = json!({"password": "vault-password"});
    client.post("/api/privacy-lock/enable", pass.clone())?;
    let locked = client.post("/api/privacy-lock/lock", json!({}))?;
    assert_eq!(locked["locked"], true);

    // Verify strict locked-state redaction on GET /api/state (memory/review/vault only).
    let state = client.get("/api/state")?;
    assert_eq!(state["stats"], Value::Null);
    assert_eq!(state["latest_compilation"], Value::Null);
    assert_eq!(
        state["compile_job"],
        json!({"running": true, "phase": "running", "cancelling": false})
    );
    // Non-memory model/target info remains visible while locked.
    assert!(state["active_local_target"].get("locked").is_none());
    assert_eq!(
        state["config"]["remote_api"]["model"],
        "secret-remote-model"
    );
    assert_eq!(
        state["config"]["external_local"]["model"],
        "private-local-model"
    );
    assert!(!state["local_llm"]["llm_root"].is_null());
    let wire = state.to_string();
    for secret in [
        "gui-secret-job-1",
        "fixture-secret-",
        "sk-secret-key-9999",
        "salt_hex",
        "hash_hex",
    ] {
        assert!(!wire.contains(secret), "leaked '{secret}' in locked state");
    }

    // Only historical memory/review/vault GET routes return 423.
    for path in [
        "/api/recall",
        "/api/compilations",
        "/api/compile",
        "/api/vault",
    ] {
        client.expect_error(path, None, 423)?;
    }

    // Only historical memory/review/vault POST routes return 423.
    for path in [
        "/api/commits/delete",
        "/api/commits/purge",
        "/api/import-ndjson",
        "/api/compile",
        "/api/compile/cancel",
        "/api/daily-review/catch-up",
        "/api/compilations/edit",
        "/api/vault/register",
        "/api/vault/forget",
    ] {
        client.expect_error(path, Some(json!({})), 423)?;
    }

    // Non-memory routes are NOT gated with 423 while locked.
    assert!(client.get("/api/doctor").is_ok());
    assert!(client.get("/api/llm/setup").is_ok());
    assert!(client.post("/api/translate/resume", json!({})).is_ok());
    assert!(
        client
            .post("/api/daemon", json!({ "action": "stop" }))
            .is_ok()
    );
    for path in ["/api/test-connection", "/api/llm/remove", "/api/llm/unload"] {
        let (status, _) = client.post_raw(path, json!({}))?;
        assert_ne!(
            status, 423,
            "{path} must not be gated with 423 while locked"
        );
    }

    // Config fields in LOCKED_MEMORY_CONFIG_DENYLIST return 423.
    for key in [
        "prompts",
        "daily_review",
        "analysis_think",
        "register_peers",
        "retention_days",
        "clear_retention_days",
    ] {
        client.expect_error(
            "/api/config",
            Some(json!({ key: null, "ui_theme": "firefly_aster" })),
            423,
        )?;
    }

    // Non-memory config fields still save cleanly while locked.
    let allowed = client.post(
        "/api/config",
        json!({
            "ui_theme": "firefly_aster",
            "ui_color_mode": "dark",
            "onboarding_dismissed": true,
            "window_bounds": { "x": 100, "y": 90, "width": 980, "height": 700, "maximized": false }
        }),
    )?;
    assert_eq!(allowed["ui_theme"], "firefly_aster");
    assert_eq!(allowed["ui_color_mode"], "dark");
    assert_eq!(allowed["onboarding_dismissed"], true);
    assert_eq!(allowed["window_bounds"]["width"], 980);
    assert!(!allowed.to_string().contains("fixture-secret-prompt"));

    // Unlock restores visibility.
    client.post("/api/privacy-lock/unlock", pass)?;
    let unlocked = client.get("/api/state")?;
    assert_eq!(unlocked["stats"]["active_commits"], 3);
    assert_eq!(
        unlocked["config"]["prompts"]["daily"],
        "fixture-secret-prompt"
    );
    Ok(())
}

#[test]
fn llm_setup_dedup_cancel_and_lock_recheck_on_completion() -> Result<()> {
    let dir = ScratchDir::new()?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);

    // Unsupported action (including removed migrate action) -> 400.
    client.expect_error("/api/llm/setup", Some(json!({"action": "bogus"})), 400)?;
    client.expect_error("/api/llm/setup", Some(json!({"action": "migrate"})), 400)?;

    // Seed a completed task in setup history and verify task_id deduplication.
    server.state.llm_setup.inner.lock().unwrap().history.insert(
        "dedup-task-1".into(),
        SetupJobState {
            task_id: Some("dedup-task-1".into()),
            action: Some("install".into()),
            running: false,
            phase: "ready",
            preset: Some("qwen3.5-9b".into()),
            auto_enabled: false,
            kept_without_enabling: true,
            ..Default::default()
        },
    );
    let dup = client.post(
        "/api/llm/setup",
        json!({
            "action": "install",
            "task_id": "dedup-task-1",
            "preset": "qwen3.5-9b"
        }),
    )?;
    assert_eq!(dup["task_id"], "dedup-task-1");
    assert_eq!(dup["kept_without_enabling"], true);
    assert_eq!(
        client.get("/api/llm/setup?task_id=dedup-task-1")?["task_id"],
        "dedup-task-1"
    );

    // Cancel unknown task_id -> 404.
    client.expect_error(
        "/api/llm/setup",
        Some(json!({"action": "cancel", "task_id": "no-such-task"})),
        404,
    )?;

    // Cancel active task flips cancel token & enters cancelling state.
    let cancel_tok = CancelToken::new();
    {
        let mut inner = server.state.llm_setup.inner.lock().unwrap();
        inner.current = SetupJobState {
            task_id: Some("active-task-9".into()),
            action: Some("install".into()),
            running: true,
            phase: "downloading",
            ..Default::default()
        };
        inner.active = Some(ActiveSetupTask {
            task_id: "active-task-9".into(),
            cancel: cancel_tok.clone(),
        });
    }
    let cancelled = client.post(
        "/api/llm/setup",
        json!({"action": "cancel", "task_id": "active-task-9"}),
    )?;
    assert_eq!(cancelled["phase"], "cancelling");
    assert!(cancel_tok.is_cancelled());
    Ok(())
}

#[test]
fn llm_remove_rejects_arbitrary_paths_and_active_model() -> Result<()> {
    let dir = ScratchDir::new()?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);

    let paths = LlmPaths::new(dir.path(), None);
    paths.ensure_layout()?;
    let model_file = paths.model_path("qwen3.5-4b-q4_k_m.gguf");
    fs::write(&model_file, b"fake-gguf")?;

    // Arbitrary / traversal paths MUST be rejected with 400.
    for bad in [
        "../escape.gguf",
        "..\\escape.gguf",
        "sub/model.gguf",
        r"sub\model.gguf",
        r"C:\Windows\System32\notepad.exe",
        "",
    ] {
        client.expect_error("/api/llm/remove", Some(json!({ "filename": bad })), 400)?;
    }

    // Active model referenced by runtime-state.json is blocked from deletion.
    let rt_state = crate::local_llm::runtime::RuntimeState {
        generation: 1,
        instance_id: "inst-1".into(),
        pid: 0,
        process_creation_time: 0,
        exe_path: "llama-server.exe".into(),
        host: "127.0.0.1".into(),
        port: 12345,
        model_id: "qwen3.5-4b".into(),
        model_path: model_file.display().to_string(),
        backend: BackendKind::Cpu,
        runtime_build: "b13368".into(),
        ctx_size: 32768,
        idle_seconds: Some(600),
        protected_api_key: "dpapi:00".into(),
        started_at_ms: 1,
        fallback: None,
    };
    crate::local_llm::runtime::save_runtime_state(&paths, &rt_state)?;
    client.expect_error(
        "/api/llm/remove",
        Some(json!({ "filename": "qwen3.5-4b-q4_k_m.gguf" })),
        400,
    )?;
    assert!(model_file.exists());

    // Once no longer active, managed file removes cleanly.
    fs::remove_file(&paths.runtime_state_file)?;
    let removed = client.post(
        "/api/llm/remove",
        json!({ "filename": "qwen3.5-4b-q4_k_m.gguf" }),
    )?;
    assert_eq!(removed["ok"], true);
    assert!(!model_file.exists());
    Ok(())
}

#[test]
fn compile_rejects_forged_source_cancel_idempotency_and_lease_blocks_translate_test() -> Result<()>
{
    let dir = ScratchDir::new()?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);

    // Forged execution_source MUST be rejected with HTTP 400.
    client.expect_error(
        "/api/compile",
        Some(json!({
            "perspective": "daily",
            "execution_source": "scheduled_daily"
        })),
        400,
    )?;

    // Unknown job_id on cancel returns HTTP 404.
    client.expect_error(
        "/api/compile/cancel",
        Some(json!({ "job_id": "unknown-job-xyz" })),
        404,
    )?;

    // Acquire a live compile lease (simulating active GUI/CLI/MCP compile).
    let coord = CompileCoordinator::new(dir.path());
    let lease = coord.acquire("gui-active-1", ExecutionSource::ManualGui)?;
    {
        let mut job = server.state.compile.lock().unwrap();
        job.job_id = Some("gui-active-1".into());
        job.execution_source = Some(ExecutionSource::ManualGui);
        job.running = true;
        job.phase = "running";
    }

    // Active compile lease surfaces in GET /api/state translate_pause.compile_paused.
    let state = client.get("/api/state")?;
    assert_eq!(state["translate_pause"]["compile_paused"], true);

    // Active compile lease blocks BOTH /api/translate/test and /api/translate/test/stream with 409!
    client.expect_error("/api/translate/test", Some(json!({ "text": "hello" })), 409)?;
    client.expect_error(
        "/api/translate/test/stream",
        Some(json!({ "text": "hello" })),
        409,
    )?;

    // Old / foreign job_id returns 404 and does NOT cancel the active lease!
    client.expect_error(
        "/api/compile/cancel",
        Some(json!({ "job_id": "gui-old-0" })),
        404,
    )?;
    assert!(!lease.is_cancel_requested());

    // First cancel transitions to cancelling and keeps compile pause active!
    let c1 = client.post("/api/compile/cancel", json!({ "job_id": "gui-active-1" }))?;
    assert_eq!(c1["phase"], "cancelling");
    assert_eq!(c1["cancelling"], true);
    assert!(coord.is_translation_paused_by_compile());

    // Repeated cancel on same job_id is idempotent (HTTP 200).
    let c2 = client.post("/api/compile/cancel", json!({ "job_id": "gui-active-1" }))?;
    assert_eq!(c2["phase"], "cancelling");
    assert_eq!(c2["cancelling"], true);

    // Worker cleanup finishes and releases lease -> compile pause clears.
    drop(lease);
    let after = client.get("/api/state")?;
    assert_eq!(after["translate_pause"]["compile_paused"], false);

    // Target overrides on /api/translate/test are strictly rejected with HTTP 400!
    for field in [
        "provider_mode",
        "base_url",
        "endpoint",
        "api_endpoint",
        "model",
        "local_model",
        "api_model",
        "api_key",
    ] {
        client.expect_error(
            "/api/translate/test",
            Some(json!({ "text": "你好", field: "https://evil.example.com/v1" })),
            400,
        )?;
        client.expect_error(
            "/api/translate/test/stream",
            Some(json!({ "text": "你好", "translate": { field: "override" } })),
            400,
        )?;
    }
    Ok(())
}

#[test]
fn rejects_disallowed_host_and_origin_headers() -> Result<()> {
    let dir = ScratchDir::new()?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);
    let response = client
        .agent
        .get(format!("{}/api/state", server.base_url))
        .header(TOKEN_HEADER, &server.state.token)
        .header("Origin", "https://evil.example.com")
        .call()?;
    assert_eq!(response.status(), 403);
    Ok(())
}

#[test]
fn constant_time_eq_compares_bytes_and_lengths() {
    assert!(constant_time_eq("abc", "abc"));
    assert!(!constant_time_eq("abc", "abd"));
    assert!(!constant_time_eq("abc", "abcd"));
    assert!(!constant_time_eq("", "a"));
}

#[test]
fn edits_and_resets_compilation_markdown_over_http() -> Result<()> {
    let dir = ScratchDir::new()?;
    let store = MemoryStore::open(dir.path())?;
    let report = typeriary_poc_privacy_gateway::compiler::Compilation::Daily {
        main_work: vec!["原稿任务".into()],
        problems: Vec::new(),
        side_tracks: Vec::new(),
    };
    let stored = store.save_compilation(1_700_000_000_000, 1, &report)?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);

    let edited = client.post(
        "/api/compilations/edit",
        json!({ "id": stored.id, "edited_markdown": "# 修订稿" }),
    )?;
    assert_eq!(edited["edited_markdown"], "# 修订稿");

    let reset = client.post(
        "/api/compilations/edit",
        json!({ "id": stored.id, "edited_markdown": null }),
    )?;
    assert!(reset["edited_markdown"].is_null());
    Ok(())
}

#[test]
fn paginated_recall_and_delete_commits_over_http() -> Result<()> {
    let dir = ScratchDir::new()?;
    seed_memories(dir.path())?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);

    let page = client.get("/api/recall?paginated=1&limit=2&offset=0")?;
    assert_eq!(page["total"], 3);
    assert_eq!(page["items"].as_array().unwrap().len(), 2);

    let id = page["items"][0]["id"].as_i64().unwrap();
    let deleted = client.post("/api/commits/delete", json!({ "id": id }))?;
    assert_eq!(deleted["deleted"], true);

    let page2 = client.get("/api/recall?paginated=1&limit=10&offset=0")?;
    assert_eq!(page2["total"], 2);
    Ok(())
}

#[test]
fn theme_api_lists_and_hot_updates_visual_observer() -> Result<()> {
    let dir = ScratchDir::new()?;
    let server = GuiServer::start(dir.path(), false)?;
    let observed = Arc::new(Mutex::new(Vec::new()));
    let obs_clone = Arc::clone(&observed);
    server.set_theme_observer(Arc::new(move |snap| {
        obs_clone.lock().unwrap().push(snap.theme_id);
    }));
    let client = Client::new(&server);

    let list = client.get("/api/themes")?;
    assert!(list["themes"].as_array().unwrap().len() >= 3);

    let saved = client.post(
        "/api/config",
        json!({ "ui_theme": "firefly_aster", "ui_color_mode": "dark" }),
    )?;
    assert_eq!(saved["ui_theme"], "firefly_aster");
    assert_eq!(saved["ui_color_mode"], "dark");
    assert_eq!(
        observed.lock().unwrap().as_slice(),
        &["firefly_aster".to_owned()]
    );
    Ok(())
}

// -------------------------------------------------------------------------
// Phase 1 Verifier Defect Regression Tests (#23)
// -------------------------------------------------------------------------

#[test]
fn defect1_queue_v2_claim_uses_now_ms_then_lease_ms() -> Result<()> {
    let dir = ScratchDir::new()?;
    let queue = QueueV2::open(dir.path().join("queue-v2.sqlite3"))?;
    let target = JobTarget {
        target_kind: "builtin_local".into(),
        service_identity: "inst-1".into(),
        model_id: "qwen3.5-9b".into(),
        routing_revision: 0,
        auth_scope: "manual_gui".into(),
    };
    let now_ms: i64 = 1_700_000_000_000;
    let lease_ms: i64 = 180_000;
    queue.enqueue(&NewJobV2 {
        job_id: "job-claim-order".into(),
        purpose: "compile".into(),
        execution_source: "manual_gui".into(),
        target: target.clone(),
        range_start_ms: 0,
        range_end_ms: now_ms,
        tz_name: "local".into(),
        project_filter: None,
        perspective: "daily".into(),
        prompt_version: crate::compile::PROMPT_VERSION_PHASE1.into(),
        privacy_revision: 1,
        source_revision: 0,
        source_refs_json: "[]".into(),
        deadline_ms: now_ms + lease_ms * 4,
        created_at_ms: now_ms,
    })?;
    // Correct order: claim(&target, now_ms, lease_ms) sets lease_until_ms = now_ms + lease_ms.
    let claimed = queue
        .claim(&target, now_ms, lease_ms)?
        .expect("job claimed");
    assert_eq!(claimed.lease_until_ms, Some(now_ms + lease_ms));
    // Immediately re-claiming at now_ms + 1_000 must NOT steal the live lease.
    assert!(queue.claim(&target, now_ms + 1_000, lease_ms)?.is_none());
    // Once lease expires at now_ms + lease_ms + 1, reclaim succeeds.
    assert!(
        queue
            .claim(&target, now_ms + lease_ms + 1, lease_ms)?
            .is_some()
    );
    Ok(())
}

#[test]
fn defect2_no_queue_internal_compat_sqlite_created_on_compile() -> Result<()> {
    let dir = ScratchDir::new()?;
    let server = GuiServer::start(dir.path(), false)?;
    let _ = server
        .state
        .start_compile(
            Perspective::Daily,
            CompileRange::for_window(CompileWindow::Today, crate::unix_time_ms()),
        )
        .map_err(|e| e.source)?;
    // Wait briefly for the background worker to finish (fails because no model installed).
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !server.state.compile.lock().unwrap().running {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !dir.path().join("queue-internal-compat.sqlite3").exists(),
        "secondary queue-internal-compat.sqlite3 must NEVER be created"
    );
    Ok(())
}

#[test]
fn defect3_remote_backend_rejects_non_public_http_and_uses_remote_strict() -> Result<()> {
    // Direct helper check: rejects plain HTTP, loopback, and private LAN targets.
    for bad in [
        "http://api.openai.com/v1",
        "https://127.0.0.1:8443/v1",
        "https://localhost/v1",
        "https://192.168.1.50/v1",
        "https://10.0.0.2/v1",
    ] {
        let err = build_remote_openai_backend(
            bad,
            Some(("sk-secret-key", "https://api.openai.com")),
            "gpt-4o-mini",
            Duration::from_secs(5),
            None,
        );
        assert!(err.is_err(), "expected {bad} to be rejected");
    }

    // HTTP /api/test-connection also rejects loopback for remote_api.
    let dir = ScratchDir::new()?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);
    let res = client.post(
        "/api/test-connection",
        json!({
            "mode": "remote_api",
            "remote_api": {
                "endpoint": "https://127.0.0.1:9999/v1",
                "model": "gpt-4o-mini",
                "api_key": "sk-test-never-sent"
            }
        }),
    )?;
    assert_eq!(res["ok"], false);
    assert!(!res.to_string().contains("sk-test-never-sent"));
    Ok(())
}

fn spawn_mock_v1_chat_server(
    responses: Vec<(u16, &'static str, String)>,
) -> (
    String,
    u16,
    Arc<std::sync::atomic::AtomicUsize>,
    JoinHandle<()>,
) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count_clone = Arc::clone(&count);
    let handle = thread::spawn(move || {
        for (status, content_type, body) in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            count_clone.fetch_add(1, Ordering::Relaxed);
            let mut req_buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            while let Ok(n) = stream.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                req_buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&req_buf[..pos]);
                    for line in headers.lines() {
                        if let Some(val) = line
                            .strip_prefix("Content-Length:")
                            .or_else(|| line.strip_prefix("content-length:"))
                        {
                            content_len = val.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && req_buf.len() >= end + content_len
                {
                    break;
                }
            }
            let status_text = match status {
                200 => "OK",
                400 => "Bad Request",
                _ => "Error",
            };
            let resp = format!(
                "HTTP/1.1 {status} {status_text}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            let _ = stream.shutdown(std::net::Shutdown::Write);
        }
    });
    (format!("http://127.0.0.1:{port}"), port, count, handle)
}

#[test]
fn defect4_translation_test_rejects_length_strips_tags_and_redacts_builtin_key() -> Result<()> {
    let dir = ScratchDir::new()?;
    let server = GuiServer::start(dir.path(), false)?;
    let builtin_secret = "builtin-ephemeral-secret-987654";

    // Case A: finish_reason == "length" must be rejected as failure, and builtin key must be redacted.
    let sse_len = format!(
        "data: {{\"choices\":[{{\"delta\":{{\"content\":\"Hello {builtin_secret}\"}},\"finish_reason\":\"length\"}}]}}\n\ndata: [DONE]\n\n"
    );
    let (base_url, _port, _seen, mock) =
        spawn_mock_v1_chat_server(vec![(200, "text/event-stream", sse_len)]);
    let target = VerifiedLocalTarget::from_builtin_lease(
        BuiltinPreset::Qwen35_9B,
        &base_url,
        "qwen3.5-9b",
        "inst-length",
        builtin_secret,
        8192,
        0,
    )?;
    let keys = vec![Zeroizing::new(builtin_secret.to_owned())];
    let mut deltas = Vec::new();
    let done = run_translation_test_with_keys(
        "你好",
        TranslateTarget::English,
        false,
        &target,
        &keys,
        &server.state,
        |chunk, _, _| {
            deltas.push(chunk.to_owned());
            LocalStreamControl::Continue
        },
    );
    mock.join().unwrap();
    assert_eq!(
        done["ok"], false,
        "truncated length response must fail: {done}"
    );
    assert!(
        !done.to_string().contains(builtin_secret),
        "builtin lease key leaked in done: {done}"
    );
    assert!(
        deltas.iter().all(|d| !d.contains(builtin_secret)),
        "builtin lease key leaked in delta: {deltas:?}"
    );

    // Case B1 (fast, think=false): <think> stripping + HTTP 400 chat_template_kwargs fallback.
    let sse_ok = "data: {\"choices\":[{\"delta\":{\"content\":\"<think>hmm</think>Hello world\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_owned();
    let (base_url2, _port2, seen2, mock2) = spawn_mock_v1_chat_server(vec![
        (
            400,
            "application/json",
            r#"{"error":{"message":"unknown field chat_template_kwargs"}}"#.into(),
        ),
        (200, "text/event-stream", sse_ok),
    ]);
    let target2 = VerifiedLocalTarget::from_builtin_lease(
        BuiltinPreset::Qwen35_9B,
        &base_url2,
        "qwen3.5-9b",
        "inst-think-fallback",
        builtin_secret,
        8192,
        0,
    )?;
    let done2 = run_translation_test_with_keys(
        "你好世界",
        TranslateTarget::English,
        false,
        &target2,
        &keys,
        &server.state,
        |_, _, _| LocalStreamControl::Continue,
    );
    mock2.join().unwrap();
    assert_eq!(done2["ok"], true, "expected fallback success: {done2}");
    let out2 = done2["translated"].as_str().unwrap();
    assert!(!out2.contains("<think>"), "think tag leaked: {out2}");
    assert!(
        out2.contains("Hello world"),
        "expected clean translation: {out2}"
    );
    assert_eq!(
        seen2.load(Ordering::Relaxed),
        2,
        "expected 400 fallback retry"
    );

    // Case B2 (refine, think=true): <notes> stripping + <translation> extraction.
    let sse_refine = "data: {\"choices\":[{\"delta\":{\"content\":\"<notes>internal check</notes><translation>Hello world</translation>\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_owned();
    let (base_url2b, _port2b, _seen2b, mock2b) =
        spawn_mock_v1_chat_server(vec![(200, "text/event-stream", sse_refine)]);
    let target2b = VerifiedLocalTarget::from_builtin_lease(
        BuiltinPreset::Qwen35_9B,
        &base_url2b,
        "qwen3.5-9b",
        "inst-notes-refine",
        builtin_secret,
        8192,
        0,
    )?;
    let done2b = run_translation_test_with_keys(
        "你好世界",
        TranslateTarget::English,
        true,
        &target2b,
        &keys,
        &server.state,
        |_, _, _| LocalStreamControl::Continue,
    );
    mock2b.join().unwrap();
    assert_eq!(done2b["ok"], true, "expected refine success: {done2b}");
    let out2b = done2b["translated"].as_str().unwrap();
    assert!(!out2b.contains("<notes>"), "notes tag leaked: {out2b}");
    assert!(
        !out2b.contains("internal check"),
        "notes body leaked: {out2b}"
    );
    assert_eq!(out2b, "Hello world");

    // Case C: builtin ephemeral key echoed in response is rejected/redacted with zero leakage.
    let sse_leak = format!(
        "data: {{\"choices\":[{{\"delta\":{{\"content\":\"Hello {builtin_secret}\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
    );
    let (base_url3, _port3, _seen3, mock3) =
        spawn_mock_v1_chat_server(vec![(200, "text/event-stream", sse_leak)]);
    let target3 = VerifiedLocalTarget::from_builtin_lease(
        BuiltinPreset::Qwen35_9B,
        &base_url3,
        "qwen3.5-9b",
        "inst-secret-echo",
        builtin_secret,
        8192,
        0,
    )?;
    let mut deltas3 = Vec::new();
    let done3 = run_translation_test_with_keys(
        "你好",
        TranslateTarget::English,
        false,
        &target3,
        &keys,
        &server.state,
        |chunk, _, _| {
            deltas3.push(chunk.to_owned());
            LocalStreamControl::Continue
        },
    );
    mock3.join().unwrap();
    assert_eq!(
        done3["ok"], false,
        "echoed builtin key must not succeed: {done3}"
    );
    assert!(
        !done3.to_string().contains(builtin_secret),
        "builtin lease key leaked in done3: {done3}"
    );
    assert!(
        deltas3.iter().all(|d| !d.contains(builtin_secret)),
        "builtin lease key leaked in deltas3: {deltas3:?}"
    );
    Ok(())
}

#[test]
fn defect5_vault_and_commit_mutations_invalidate_queue_v2() -> Result<()> {
    let dir = ScratchDir::new()?;
    seed_memories(dir.path())?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);

    let queue = QueueV2::open(dir.path().join("queue-v2.sqlite3"))?;
    let target = JobTarget {
        target_kind: "builtin_local".into(),
        service_identity: "inst-v".into(),
        model_id: "qwen3.5-9b".into(),
        routing_revision: 0,
        auth_scope: "manual_gui".into(),
    };
    let initial_priv = server.state.vault()?.privacy_revision()?;
    let initial_src = MemoryStore::open(dir.path())?.revisions()?.source_revision;
    let now_ms = crate::unix_time_ms() as i64;
    let enqueue_job = |id: &str, priv_rev: u64, src_rev: u64| -> Result<()> {
        queue.enqueue(&NewJobV2 {
            job_id: id.into(),
            purpose: "compile".into(),
            execution_source: "manual_gui".into(),
            target: target.clone(),
            range_start_ms: 0,
            range_end_ms: now_ms,
            tz_name: "local".into(),
            project_filter: None,
            perspective: "daily".into(),
            prompt_version: crate::compile::PROMPT_VERSION_PHASE1.into(),
            privacy_revision: priv_rev,
            source_revision: src_rev,
            source_refs_json: r#"["c1"]"#.into(),
            deadline_ms: now_ms + 60_000,
            created_at_ms: now_ms,
        })
    };

    // 1. Register vault entity invalidates job with old privacy_revision.
    enqueue_job("job-priv-reg", initial_priv, initial_src)?;
    client.post(
        "/api/vault/register",
        json!({ "kind": "person", "canonical": "AliceTest", "aliases": ["AT"] }),
    )?;
    let job_after_reg = queue.get("job-priv-reg")?.expect("job exists");
    assert_eq!(job_after_reg.state, JobStateV2::Failed);
    assert_eq!(job_after_reg.source_refs_json, "[]");

    // 2. Forget vault entity invalidates job with previous privacy_revision.
    let priv_after_reg = server.state.vault()?.privacy_revision()?;
    enqueue_job("job-priv-forget", priv_after_reg, initial_src)?;
    client.post("/api/vault/forget", json!({ "selector": "AliceTest" }))?;
    let job_after_forget = queue.get("job-priv-forget")?.expect("job exists");
    assert_eq!(job_after_forget.state, JobStateV2::Failed);
    assert_eq!(job_after_forget.source_refs_json, "[]");

    // 3. Delete commit invalidates job with old source_revision.
    let priv_now = server.state.vault()?.privacy_revision()?;
    let page = client.get("/api/recall?paginated=1&limit=1&offset=0")?;
    let id = page["items"][0]["id"].as_i64().unwrap();
    enqueue_job("job-src-del", priv_now, initial_src)?;
    client.post("/api/commits/delete", json!({ "id": id }))?;
    let job_after_del = queue.get("job-src-del")?.expect("job exists");
    assert_eq!(job_after_del.state, JobStateV2::Failed);
    assert_eq!(job_after_del.source_refs_json, "[]");
    Ok(())
}

#[test]
fn defect6_memory_scoped_lock_keeps_doctor_accessible_and_gates_memory_routes() -> Result<()> {
    let dir = ScratchDir::new()?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);

    client.post(
        "/api/privacy-lock/enable",
        json!({ "password": "secret-password-123" }),
    )?;
    client.post("/api/privacy-lock/lock", json!({}))?;

    // GET /api/doctor stays accessible while locked; memory routes remain 423-gated.
    assert!(client.get("/api/doctor").is_ok());
    client.expect_error("/api/compile", None, 423)?;
    client.expect_error("/api/recall", None, 423)?;

    // GET /api/state redacts stats and latest_compilation while locked, keeping daemon_error visible.
    server
        .state
        .controls
        .lock()
        .unwrap()
        .daemon
        .set_last_error_for_test("daemon status error");
    let state = client.get("/api/state")?;
    assert!(state["stats"].is_null());
    assert!(state["latest_compilation"].is_null());
    assert_eq!(state["daemon_error"], "daemon status error");
    Ok(())
}

#[test]
fn defect7_external_and_remote_ctx_budget_use_probed_or_conservative_default() {
    let conservative = resolve_compile_budget(None, false);
    assert_eq!(
        conservative.effective_ctx_tokens,
        EXTERNAL_CONSERVATIVE_CTX_TOKENS
    );
    assert!(
        conservative.effective_ctx_tokens < 32_768,
        "must not default to builtin 32K ctx"
    );

    let probed = resolve_compile_budget(Some(16_384), false);
    assert_eq!(probed.effective_ctx_tokens, 16_384);

    let zero_fallback = resolve_compile_budget(Some(0), false);
    assert_eq!(
        zero_fallback.effective_ctx_tokens,
        EXTERNAL_CONSERVATIVE_CTX_TOKENS
    );
}

#[test]
fn defect8_external_identity_pinning_fails_closed_for_translate_and_unload() -> Result<()> {
    let dir = ScratchDir::new()?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);

    let saved = client.post(
        "/api/config",
        json!({
            "mode": "external_local",
            "external_local": {
                "base_url": "http://127.0.0.1:18080/v1",
                "model": "qwen3.5-9b"
            }
        }),
    )?;
    assert_eq!(saved["mode"], "external_local");

    // Translate test must fail closed when local_confirmed_identity is None.
    let t_res = client.post("/api/translate/test", json!({ "text": "hello" }))?;
    assert_eq!(t_res["ok"], false);
    assert!(
        t_res["message"]
            .as_str()
            .unwrap_or_default()
            .contains("身份"),
        "expected unpinned identity rejection: {t_res}"
    );

    // Unload must fail closed with AbortedIdentityMismatch when identity is not pinned.
    let u_res = client.post(
        "/api/llm/unload",
        json!({ "target": "external_local", "authorize_once": true }),
    )?;
    assert_eq!(u_res["ok"], false);
    assert_eq!(u_res["outcome"], "aborted_identity_mismatch");
    Ok(())
}

// -------------------------------------------------------------------------
// Phase 2: Daily Review Scheduler, HTTP Contract, Impact Warning & CSP
// -------------------------------------------------------------------------

#[test]
fn phase2_daily_review_config_impact_warning_and_unforgeable_source() -> Result<()> {
    let dir = ScratchDir::new()?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);

    // Defaults: disabled, 21:00, follow_main.
    let state = client.get("/api/state")?;
    assert_eq!(state["config"]["daily_review"]["enabled"], false);
    assert_eq!(state["config"]["daily_review"]["local_time"], "21:00");
    assert_eq!(
        state["config"]["daily_review"]["target"]["kind"],
        "follow_main"
    );
    assert_eq!(state["daily_review_impact_warning"], false);

    // Enable daily review following main.
    let dr_saved = client.post(
        "/api/config",
        json!({
            "daily_review": {
                "enabled": true,
                "local_time": "21:30",
                "target": { "kind": "follow_main" }
            }
        }),
    )?;
    assert_eq!(dr_saved["daily_review"]["enabled"], true);
    assert_eq!(dr_saved["daily_review"]["local_time"], "21:30");

    // Switching mode to remote_api while daily_review.enabled && follow_main returns impact warning.
    let remote_saved = client.post(
        "/api/config",
        json!({
            "mode": "remote_api",
            "remote_api": {
                "endpoint": "https://api.openai.com/v1",
                "model": "gpt-4o-mini"
            }
        }),
    )?;
    assert_eq!(remote_saved["daily_review_impact_warning"], true);
    let state_after = client.get("/api/state")?;
    assert_eq!(state_after["daily_review_impact_warning"], true);

    // Forged execution_source is rejected with HTTP 400 on both /api/compile and /api/daily-review/catch-up.
    client.expect_error(
        "/api/compile",
        Some(json!({ "perspective": "daily", "execution_source": "scheduled_daily" })),
        400,
    )?;
    client.expect_error(
        "/api/daily-review/catch-up",
        Some(json!({ "execution_source": "scheduled_daily" })),
        400,
    )?;

    // Locking hides impact warning, daily review config, and gates catch-up with 423.
    client.post(
        "/api/privacy-lock/enable",
        json!({ "password": "pw-phase2-lock" }),
    )?;
    client.post("/api/privacy-lock/lock", json!({}))?;
    let locked_state = client.get("/api/state")?;
    assert_eq!(locked_state["daily_review_impact_warning"], false);
    assert_eq!(locked_state["config"]["daily_review"]["enabled"], false);
    client.expect_error("/api/daily-review/catch-up", Some(json!({})), 423)?;
    Ok(())
}

#[test]
fn phase2_scheduler_skips_without_pausing_and_dedups_while_locked() -> Result<()> {
    let dir = ScratchDir::new()?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);

    // Enable daily review at 21:00 with ExternalLocal target while default BuiltinLocal mode is active
    // (-> engine_conflict per compile::schedule::validate_target_policy), then lock the desktop console.
    client.post(
        "/api/config",
        json!({
            "daily_review": {
                "enabled": true,
                "local_time": "21:00",
                "target": { "kind": "external_local" }
            }
        }),
    )?;
    client.post(
        "/api/privacy-lock/enable",
        json!({ "password": "pw-scheduler-test" }),
    )?;
    client.post("/api/privacy-lock/lock", json!({}))?;

    // Wrong time -> NotDue.
    let now_ms = crate::unix_time_ms();
    let day_start = now_ms.saturating_sub(3_600_000);
    assert_eq!(
        server
            .state
            .evaluate_daily_review_tick("2026-12-24", "20:59", now_ms, day_start)?,
        DailyReviewTickOutcome::NotDue
    );

    // At 21:00 with no records -> Skipped("no_records"), NEVER pauses translation!
    assert_eq!(
        server
            .state
            .evaluate_daily_review_tick("2026-12-24", "21:00", now_ms, day_start)?,
        DailyReviewTickOutcome::Skipped("no_records")
    );
    assert!(
        !server.state.coordinator.is_translation_paused_by_compile(),
        "skipped scheduled run must NOT pause translation"
    );

    // Duplicate tick on the same local_date -> AlreadyHandled (atomic QueueV2 dedup).
    assert_eq!(
        server
            .state
            .evaluate_daily_review_tick("2026-12-24", "21:00", now_ms, day_start)?,
        DailyReviewTickOutcome::AlreadyHandled
    );

    // Seed a record for the next day and tick while STILL locked -> evaluates target_unavailable
    // (proving lock invariance!) without pausing translation.
    let mut store = MemoryStore::open(dir.path())?;
    store.insert_commit(
        &typeriary_poc_privacy_gateway::ingest::CapturedCommit {
            timestamp_ms: now_ms.saturating_sub(1_000),
            dwell_ms: Some(1500),
            text: "locked scheduled record".into(),
            process_name: "WeChat.exe".into(),
            window_title: "测试".into(),
            peer_name: None,
            origin: "rime".into(),
            reason: "enter".into(),
            session_id: 1,
        }
        .into(),
    )?;
    assert_eq!(
        server
            .state
            .evaluate_daily_review_tick("2026-12-25", "21:00", now_ms, day_start)?,
        DailyReviewTickOutcome::Skipped("engine_conflict")
    );
    assert!(!server.state.coordinator.is_translation_paused_by_compile());

    // Locked GET /api/state redacts skip reason, job id, coverage_gaps, and dates.
    let locked_state = client.get("/api/state")?;
    let dr_status = &locked_state["daily_review_status"];
    assert_eq!(dr_status["enabled"], true);
    assert_eq!(dr_status["has_last_run"], true);
    assert_eq!(dr_status["last_status"], "skipped");
    assert!(dr_status.get("last_skip_reason").is_none());
    assert!(dr_status.get("last_run_date").is_none());
    assert!(dr_status.get("coverage_gaps").is_none());
    Ok(())
}

#[test]
fn phase2_gui_html_preserves_strict_csp_and_daily_review_controls() {
    assert!(
        !HTML.contains("style=\""),
        "inline style attribute forbidden"
    );
    assert!(!HTML.contains("window.confirm"), "window.confirm forbidden");
    assert!(!HTML.contains("innerHTML"), "innerHTML forbidden");
    assert!(!HTML.contains("outerHTML"), "outerHTML forbidden");
    assert!(!HTML.contains("eval("), "eval() forbidden");
    for marker in [
        "每日自动复盘",
        "锁定时仍会执行，解锁后可查看报告",
        "跟随主模型",
        "指定内置模型",
        "指定本机服务",
        "指定远程 API",
        "手动补做",
        "remote-daily-review-impact-warning",
        "compile-chunk-progress",
        "compile-coverage-gaps",
        "report-mode-trace",
        "trace-dialog",
        "trace-rehydrate-toggle",
        "tabular-nums",
        "prefers-reduced-motion",
        "forced-colors",
        "max-width: 460px",
    ] {
        assert!(
            HTML.contains(marker),
            "gui.html missing required marker: {marker}"
        );
    }
}

#[test]
fn wave5_setup_backend_validation_installed_backends_and_fallback_ui() -> Result<()> {
    let dir = ScratchDir::new()?;
    let paths = LlmPaths::new(dir.path(), None);
    paths.ensure_layout()?;
    let vulkan_dir = paths.runtime_dir(
        crate::local_llm::manifests::LLAMA_CPP_BUILD_TAG,
        BackendKind::Vulkan,
    );
    fs::create_dir_all(&vulkan_dir)?;
    fs::write(vulkan_dir.join("llama-server.exe"), b"MZ")?;

    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);

    // 1. GET /api/state exposes installed_backends including vulkan.
    let state = client.get("/api/state")?;
    let installed = state["local_llm"]["installed_backends"]
        .as_array()
        .context("missing local_llm.installed_backends")?;
    assert!(installed.iter().any(|v| v == "vulkan"), "{state}");

    // 2. Invalid backend or backend on cancel returns HTTP 400.
    client.expect_error(
        "/api/llm/setup",
        Some(json!({ "action": "install", "backend": "rocm" })),
        400,
    )?;
    client.expect_error(
        "/api/llm/setup",
        Some(json!({ "action": "cancel", "backend": "cpu" })),
        400,
    )?;

    // 3. Valid backend names (hyphenated and serde snake_case) pass validation cleanly.
    server.state.llm_setup.inner.lock().unwrap().history.insert(
        "backend-dedup-1".into(),
        SetupJobState {
            task_id: Some("backend-dedup-1".into()),
            action: Some("install".into()),
            running: false,
            phase: "ready",
            preset: Some("qwen3.5-9b".into()),
            backend: Some("vulkan".into()),
            ..Default::default()
        },
    );
    for raw_backend in ["vulkan", "cuda-13.5", "cuda13_5", "cuda-12.4", "cpu"] {
        let res = client.post(
            "/api/llm/setup",
            json!({
                "action": "install",
                "task_id": "backend-dedup-1",
                "backend": raw_backend
            }),
        )?;
        assert_eq!(res["task_id"], "backend-dedup-1");
    }

    // 4. gui_server.rs uses "下载或导入" (not leftover "下载或迁移").
    let server_src = include_str!("gui_server.rs");
    assert!(server_src.contains("下载或导入"));
    assert!(!server_src.contains("下载或迁移"));

    // 5. gui.html exposes fallback notice, installed backend badges, and confirm card with strict CSP.
    for id in [
        "builtin-installed-backends",
        "builtin-fallback-notice",
        "builtin-fallback-confirm",
        "builtin-fallback-install",
        "builtin-fallback-dismiss",
        "ext-model-select",
        "ext-monitor-warning",
        "ext-toggle-key",
    ] {
        assert!(HTML.contains(&format!(r#"id="{id}""#)), "missing #{id}");
    }
    // Simplified external-local panel removes confusing identity/checkbox clutter.
    for removed in ["ext-identity", "ext-confirm-local", "ext-trust-unknown-log"] {
        assert!(!HTML.contains(removed), "unexpected legacy #{removed}");
    }
    assert!(!HTML.contains("style=\""));
    assert!(!HTML.contains("innerHTML"));
    assert!(!HTML.contains("outerHTML"));
    assert!(!HTML.contains("window.confirm"));
    assert!(!HTML.contains("eval("));
    Ok(())
}

#[test]
fn external_local_auto_resolves_strata_model_and_pins_stable_identity_server_side() -> Result<()> {
    let server_mock = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server_mock.server_addr().to_ip().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_worker = Arc::clone(&stop);
    let mock = thread::spawn(move || {
        while !stop_worker.load(Ordering::Relaxed) {
            let Ok(Some(req)) = server_mock.recv_timeout(Duration::from_millis(50)) else {
                continue;
            };
            let auth = req
                .headers()
                .iter()
                .find(|h| h.field.equiv("Authorization"))
                .map(|h| h.value.as_str());
            match req.url() {
                "/health" => {
                    let _ = req.respond(
                        tiny_http::Response::from_string(
                            r#"{"status":"ok","service":"strata","model":"qwen4-35b-a3b-compact","max_context":32768,"loaded":true,"api_key":true}"#,
                        )
                        .with_header(
                            tiny_http::Header::from_bytes("Content-Type", "application/json")
                                .unwrap(),
                        ),
                    );
                }
                "/v1/models" if auth == Some("Bearer k-strata") => {
                    let _ = req.respond(
                        tiny_http::Response::from_string(
                            r#"{"data":[{"id":"qwen4-35b-a3b-compact","loaded":true}]}"#,
                        )
                        .with_header(
                            tiny_http::Header::from_bytes("Content-Type", "application/json")
                                .unwrap(),
                        ),
                    );
                }
                "/v1/status" if auth == Some("Bearer k-strata") => {
                    let _ = req.respond(
                        tiny_http::Response::from_string(
                            r#"{"service":"strata","request_monitor":false,"active_requests":0,"queued_requests":0,"supports_busy_reject_unload":true}"#,
                        )
                        .with_header(
                            tiny_http::Header::from_bytes("Content-Type", "application/json")
                                .unwrap(),
                        ),
                    );
                }
                "/v1/models" | "/v1/status" => {
                    let _ = req.respond(
                        tiny_http::Response::from_string(r#"{"error":"unauthorized"}"#)
                            .with_status_code(401),
                    );
                }
                _ => {
                    let _ = req.respond(tiny_http::Response::from_string("").with_status_code(404));
                }
            }
        }
    });

    let dir = ScratchDir::new()?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);

    // Save external_local with NO client identity fields and empty model!
    let saved = client.post(
        "/api/config",
        json!({
            "mode": "external_local",
            "external_local": {
                "base_url": format!("http://{addr}"),
                "api_key": "k-strata"
            }
        }),
    )?;
    assert_eq!(saved["mode"], "external_local");
    assert_eq!(saved["external_local"]["model"], "qwen4-35b-a3b-compact");
    let confirmed = saved["external_local"]["local_confirmed_identity"]
        .as_str()
        .unwrap();
    assert!(
        confirmed.starts_with(&format!("http://{addr}|exe:")),
        "expected stable exe identity, got {confirmed}"
    );

    stop.store(true, Ordering::Relaxed);
    let _ = mock.join();
    Ok(())
}

fn contains_ident(text: &str, ident: &str) -> bool {
    let bytes = text.as_bytes();
    let needle = ident.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let left_ok = i == 0 || !is_ident(bytes[i - 1]);
            let right_ok = i + needle.len() == bytes.len() || !is_ident(bytes[i + needle.len()]);
            if left_ok && right_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn extract_js_function_body<'a>(js: &'a str, name: &str) -> Option<&'a str> {
    let needle = format!("function {name}(");
    let start = js.find(&needle)?;
    let open = js[start..].find('{')? + start;
    let bytes = js.as_bytes();
    let mut depth = 0usize;
    let mut i = open;
    let mut in_quote: Option<u8> = None;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    while i < bytes.len() {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if b == b'*' && next == Some(b'/') {
                in_block_comment = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if let Some(q) = in_quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        match (b, next) {
            (b'/', Some(b'/')) => {
                in_line_comment = true;
                i += 2;
            }
            (b'/', Some(b'*')) => {
                in_block_comment = true;
                i += 2;
            }
            (b'\'' | b'"' | b'`', _) => {
                in_quote = Some(b);
                i += 1;
            }
            (b'{', _) => {
                depth += 1;
                i += 1;
            }
            (b'}', _) => {
                depth -= 1;
                if depth == 0 {
                    return Some(&js[open..=i]);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

#[test]
fn gui_html_js_scope_normalized_and_strict_csp_regression() {
    let html = include_str!("gui.html");
    let lower = html.to_ascii_lowercase();

    // Strict CSP guarantees: no inline style= or on*= attributes.
    assert!(
        !lower.contains(r#"style=""#),
        "found inline style attribute"
    );
    for ev in [
        "onclick=",
        "onchange=",
        "oninput=",
        "onsubmit=",
        "onload=",
        "onerror=",
        "onkeydown=",
        "onkeyup=",
        "onfocus=",
        "onblur=",
    ] {
        assert!(!lower.contains(ev), "found inline handler {ev}");
    }
    assert!(!html.contains("innerHTML"));
    assert!(!html.contains("outerHTML"));
    assert!(!html.contains("window.confirm"));
    assert!(!html.contains("eval("));
    assert!(
        !html.contains("ext-test"),
        "separate #ext-test button and handler must be removed"
    );
    assert!(
        html.contains("id=\"ext-switch\""),
        "expected unified #ext-switch button"
    );

    let mut scripts = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel) = html[search_from..].find("<script") {
        let script_start = search_from + rel;
        let js_start =
            html[script_start..].find('>').expect("unclosed <script>") + script_start + 1;
        let js_end = html[js_start..]
            .find("</script>")
            .expect("missing </script>")
            + js_start;
        scripts.push(&html[js_start..js_end]);
        search_from = js_end + "</script>".len();
    }
    assert!(scripts.len() >= 2, "expected head and main <script> blocks");

    let mut found_summary = false;
    let mut found_daily = false;
    let mut found_candidates = false;
    let mut total_normalized_refs = 0usize;
    let mut scoped_normalized_refs = 0usize;

    let count_ident = |text: &str, ident: &str| -> usize {
        let bytes = text.as_bytes();
        let needle = ident.as_bytes();
        let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
        let mut i = 0;
        let mut count = 0;
        while i + needle.len() <= bytes.len() {
            if &bytes[i..i + needle.len()] == needle {
                let left_ok = i == 0 || !is_ident(bytes[i - 1]);
                let right_ok =
                    i + needle.len() == bytes.len() || !is_ident(bytes[i + needle.len()]);
                if left_ok && right_ok {
                    count += 1;
                    i += needle.len();
                    continue;
                }
            }
            i += 1;
        }
        count
    };

    for js in scripts {
        total_normalized_refs += count_ident(js, "normalized");

        for fn_name in ["renderActiveEngineSummary", "renderDailyReviewConfig"] {
            if let Some(body) = extract_js_function_body(js, fn_name) {
                assert!(
                    !contains_ident(body, "normalized"),
                    "{fn_name} must not reference undefined identifier `normalized`"
                );
                if fn_name == "renderActiveEngineSummary" {
                    found_summary = true;
                } else {
                    found_daily = true;
                }
            }
        }

        let mut cursor = 0usize;
        while let Some(rel) = js[cursor..].find("function ") {
            let pos = cursor + rel;
            let line_start = js[..pos].rfind('\n').map_or(0, |n| n + 1);
            let indent = &js[line_start..pos];
            let after = &js[pos + "function ".len()..];
            let name_end = after
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '$')
                .unwrap_or(after.len());
            let name = &after[..name_end];
            if !name.is_empty()
                && indent.chars().all(|c| c == ' ' || c == '\t')
                && indent.len() <= 4
                && let Some(body) = extract_js_function_body(js, name)
            {
                let hits = count_ident(body, "normalized");
                if hits > 0 {
                    let declared =
                        body.contains("const normalized") || body.contains("let normalized");
                    assert!(
                        declared,
                        "JS function `{name}` references `normalized` without declaring `const`/`let normalized`"
                    );
                    scoped_normalized_refs += hits;
                }
                let body_end = (body.as_ptr() as usize - js.as_ptr() as usize) + body.len();
                cursor = body_end;
                continue;
            }
            cursor = pos + "function ".len();
        }

        if let Some(render_candidates) = extract_js_function_body(js, "renderDiscoveredCandidates")
        {
            found_candidates = true;
            assert!(render_candidates.contains("preserveUrl: true"));
            assert!(render_candidates.contains("origin(svc.base_url) === currentOrigin"));
            assert!(render_candidates.contains("svc.source === 'saved'"));
            assert!(render_candidates.contains("svc.is_strata"));
        }
    }

    assert!(
        found_summary,
        "missing JS function renderActiveEngineSummary"
    );
    assert!(found_daily, "missing JS function renderDailyReviewConfig");
    assert!(
        found_candidates,
        "missing JS function renderDiscoveredCandidates"
    );
    assert_eq!(
        scoped_normalized_refs, total_normalized_refs,
        "found `normalized` identifier outside any top-level function declaring `const`/`let normalized`"
    );
    assert!(
        total_normalized_refs > 0,
        "expected valid `normalized` declarations in showMode"
    );
}

#[test]
fn external_local_rejects_live_non_openai_listener_on_test_and_save() -> Result<()> {
    let server_mock = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server_mock.server_addr().to_ip().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_worker = Arc::clone(&stop);
    let mock = thread::spawn(move || {
        while !stop_worker.load(Ordering::Relaxed) {
            let Ok(Some(req)) = server_mock.recv_timeout(Duration::from_millis(50)) else {
                continue;
            };
            let _ =
                req.respond(tiny_http::Response::from_string("not found").with_status_code(404));
        }
    });

    let dir = ScratchDir::new()?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);
    let url = format!("http://{addr}");

    let test_res = client.post(
        "/api/test-connection",
        json!({
            "mode": "external_local",
            "external_local": { "base_url": url }
        }),
    )?;
    assert_eq!(test_res["ok"], false, "expected test failure: {test_res}");
    let test_msg = test_res["message"].as_str().unwrap_or_default();
    assert!(
        test_msg.contains("OpenAI") && test_msg.contains("/v1") && test_msg.contains("404"),
        "unexpected test-connection message: {test_msg}"
    );

    client.expect_error(
        "/api/config",
        Some(json!({
            "mode": "external_local",
            "external_local": { "base_url": url, "model": "any" }
        })),
        400,
    )?;

    stop.store(true, Ordering::Relaxed);
    let _ = mock.join();
    Ok(())
}

#[test]
fn external_local_smoke_completion_retries_without_chat_template_kwargs() -> Result<()> {
    let server_mock = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server_mock.server_addr().to_ip().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_worker = Arc::clone(&stop);
    let seen_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_srv = Arc::clone(&seen_bodies);
    let mock = thread::spawn(move || {
        while !stop_worker.load(Ordering::Relaxed) {
            let Ok(Some(mut req)) = server_mock.recv_timeout(Duration::from_millis(50)) else {
                continue;
            };
            let json_hdr =
                tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap();
            match req.url() {
                "/v1/models" => {
                    let _ = req.respond(
                        tiny_http::Response::from_string(
                            r#"{"data":[{"id":"strict-model","loaded":true}]}"#,
                        )
                        .with_header(json_hdr),
                    );
                }
                "/v1/chat/completions" => {
                    let mut raw = String::new();
                    let _ = req.as_reader().read_to_string(&mut raw);
                    let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
                    let has_kwargs = parsed.get("chat_template_kwargs").is_some();
                    seen_srv.lock().unwrap().push(parsed);
                    if has_kwargs {
                        let _ = req.respond(
                            tiny_http::Response::from_string(
                                r#"{"error":{"message":"unsupported parameter chat_template_kwargs"}}"#,
                            )
                            .with_status_code(400)
                            .with_header(json_hdr),
                        );
                    } else {
                        let _ = req.respond(
                            tiny_http::Response::from_string(
                                r#"{"choices":[{"message":{"content":"ok"}}]}"#,
                            )
                            .with_header(json_hdr),
                        );
                    }
                }
                _ => {
                    let _ = req.respond(tiny_http::Response::from_string("").with_status_code(404));
                }
            }
        }
    });

    let dir = ScratchDir::new()?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);
    let url = format!("http://{addr}");

    let res = client.post(
        "/api/test-connection",
        json!({
            "mode": "external_local",
            "external_local": { "base_url": url, "model": "strict-model" }
        }),
    )?;
    assert_eq!(res["ok"], true, "expected retry success: {res}");
    assert!(
        res["meta"]["inference_ms"].is_number(),
        "expected numeric inference_ms: {res}"
    );
    let bodies = seen_bodies.lock().unwrap();
    assert_eq!(
        bodies.len(),
        2,
        "expected initial attempt + retry: {bodies:?}"
    );
    assert!(bodies[0].get("chat_template_kwargs").is_some());
    assert!(bodies[1].get("chat_template_kwargs").is_none());

    stop.store(true, Ordering::Relaxed);
    let _ = mock.join();
    Ok(())
}

#[test]
fn compile_streams_agent_trace_honors_analysis_think_and_enforces_privacy_lock_and_wipe()
-> Result<()> {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let seen_req = Arc::new(Mutex::new(None::<Value>));
    let seen_req_srv = Arc::clone(&seen_req);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    listener.set_nonblocking(true)?;
    let server_thread = thread::spawn(move || -> Result<()> {
        while !stop_srv.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(10));
                continue;
            };
            stream.set_nonblocking(false)?;
            let mut reader = BufReader::new(stream.try_clone()?);
            let mut request_line = String::new();
            if reader.read_line(&mut request_line)? == 0 {
                continue;
            }
            let mut content_len = 0usize;
            for line in (&mut reader).lines() {
                let line = line?;
                if line.is_empty() {
                    break;
                }
                if let Some((name, val)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    content_len = val.trim().parse().unwrap_or(0);
                }
            }
            let mut body_buf = vec![0u8; content_len];
            if content_len > 0 {
                reader.read_exact(&mut body_buf)?;
            }
            if request_line.starts_with("POST /v1/chat/completions") {
                let parsed: Value = serde_json::from_slice(&body_buf)?;
                *seen_req_srv.lock().unwrap() = Some(parsed);
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n"
                )?;
                let output_json = serde_json::json!({
                    "perspective": "daily",
                    "main_work": ["与 [P1] 推进联调并轮换 [SECRET]"],
                    "problems": [],
                    "side_tracks": []
                })
                .to_string();
                let frames = [
                    json!({"choices": [{"delta": {"reasoning_content": "先检查 [P1] 的进展"}}]}),
                    json!({"choices": [{"delta": {"content": output_json}, "finish_reason": "stop"}]}),
                ];
                for frame in frames {
                    write!(stream, "data: {frame}\n\n")?;
                    stream.flush()?;
                    thread::sleep(Duration::from_millis(5));
                }
                write!(stream, "data: [DONE]\n\n")?;
                stream.flush()?;
                break;
            } else if request_line.starts_with("GET /v1/models") {
                let body = r#"{"data":[{"id":"trace-test-model"}]}"#;
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
            } else {
                write!(
                    stream,
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )?;
            }
        }
        Ok(())
    });

    let dir = ScratchDir::new()?;
    let mut store = MemoryStore::open(dir.path())?;
    let secret_val = "sk-live-secret1234567890";
    let peer_real = "张测试";
    let commit_id = match store.insert_commit(&crate::store::NewCommit {
        timestamp_ms: 1_700_000_000_000,
        app: "chat.exe".into(),
        window_title: "联调群".into(),
        peer_name: Some(peer_real.into()),
        session_id: 42,
        origin: "ime".into(),
        reason: "enter".into(),
        text: format!("和 {peer_real} 对齐接口，临时密钥 {secret_val}"),
        dwell_ms: Some(3_000),
    })? {
        crate::store::InsertOutcome::Inserted { id, .. } => id,
        other => anyhow::bail!("expected inserted commit, got {other:?}"),
    };

    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);

    // Register peer entity -> [P1].
    let reg = client.post(
        "/api/vault/register",
        json!({ "kind": "person", "canonical": peer_real, "aliases": [] }),
    )?;
    let entity_token = reg["token"].as_str().unwrap().to_owned();

    // Configure external_local pointing to mock server with analysis_think = true.
    client.post(
        "/api/config",
        json!({
            "mode": "external_local",
            "analysis_think": true,
            "external_local": {
                "base_url": format!("http://{addr}"),
                "model": "trace-test-model"
            }
        }),
    )?;

    // Start compilation.
    let started = client.post(
        "/api/compile",
        json!({ "perspective": "daily", "range": "all" }),
    )?;
    assert_eq!(started["running"], true);

    // Wait for completion.
    let mut final_job = Value::Null;
    for _ in 0..100 {
        let cur = client.get("/api/compile")?;
        if cur["running"] == false {
            final_job = cur;
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    stop.store(true, Ordering::Relaxed);
    let _ = server_thread.join();

    assert_eq!(final_job["phase"], "ready", "{final_job}");
    let report_id = final_job["report"]["id"]
        .as_i64()
        .context("missing report id")?;

    // Verify outbound HTTP request really enabled streaming and thinking.
    let req_json = seen_req
        .lock()
        .unwrap()
        .clone()
        .context("mock server did not receive completion request")?;
    assert_eq!(req_json["stream"], true, "{req_json}");
    assert_eq!(
        req_json["chat_template_kwargs"]["enable_thinking"], true,
        "{req_json}"
    );

    // Verify trace content on GET /api/compile and GET /api/compile?report_id=<id>.
    let by_report = client.get(&format!("/api/compile?report_id={report_id}"))?;
    assert_eq!(by_report["has_trace"], true);
    let step = &by_report["trace"]["steps"][0];
    assert!(
        step["system_prompt"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    let user_payload = step["user_payload"].as_str().unwrap_or_default();
    assert!(user_payload.contains(&entity_token), "{user_payload}");
    assert!(user_payload.contains("[SECRET]"), "{user_payload}");
    assert!(!user_payload.contains(peer_real), "{user_payload}");
    assert!(!user_payload.contains(secret_val), "{user_payload}");
    assert!(
        step["thinking"]
            .as_str()
            .unwrap_or_default()
            .contains("先检查")
    );
    assert!(
        step["raw_output"]
            .as_str()
            .unwrap_or_default()
            .contains("main_work")
    );
    assert!(step["ttft_ms"].is_number());

    // entity_map contains pseudonym mapping ONLY, never [SECRET] or credential plaintext.
    let entity_map = &by_report["trace"]["entity_map"];
    assert_eq!(entity_map[&entity_token]["canonical"], peer_real);
    assert!(entity_map.get("[SECRET]").is_none());
    assert!(!entity_map.to_string().contains(secret_val));

    // Unlocked GET /api/state returns lightweight compile_job without full trace body.
    let state_open = client.get("/api/state")?;
    assert_eq!(state_open["compile_job"]["has_trace"], true);
    assert!(state_open["compile_job"].get("trace").is_none());
    assert!(
        state_open["trace_report_ids"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == report_id)
    );

    // Enable and lock privacy lock: /api/state hides trace, /api/compile returns 423.
    let pass = json!({ "password": "trace-lock-password" });
    client.post("/api/privacy-lock/enable", pass.clone())?;
    client.post("/api/privacy-lock/lock", json!({}))?;
    let state_locked = client.get("/api/state")?;
    assert_eq!(
        state_locked["compile_job"],
        json!({"running": false, "phase": "idle", "cancelling": false})
    );
    assert!(state_locked.get("trace_report_ids").is_none());
    client.expect_error("/api/compile", None, 423)?;
    client.expect_error(&format!("/api/compile?report_id={report_id}"), None, 423)?;

    // Unlock and delete commit -> in-memory trace wiped!
    client.post("/api/privacy-lock/unlock", pass)?;
    let del = client.post("/api/commits/delete", json!({ "id": commit_id }))?;
    assert_eq!(del["deleted"], true);
    client.expect_error(&format!("/api/compile?report_id={report_id}"), None, 404)?;
    let after_wipe = client.get("/api/compile")?;
    assert_eq!(after_wipe["has_trace"], false);
    assert!(after_wipe.get("trace").is_none());
    Ok(())
}

#[test]
fn newcomer_capture_page_and_rime_setup_all_contract() -> Result<()> {
    let dir = ScratchDir::new()?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);

    let html = client
        .agent
        .get(server.url())
        .call()?
        .body_mut()
        .read_to_string()?;
    for id in [
        "rime-hero-badge",
        "rime-setup-all",
        "rime-setup-grammar-wrap",
        "rime-setup-include-grammar",
        "rime-progress-wrap",
        "rime-progress-bar",
        "rime-maintenance-details",
        "fuzzy-horizontal-row",
        "fuzzy-advanced-details",
        "fuzzy-auto-pair-punct",
        "fuzzy-lock-half-shape",
    ] {
        assert!(html.contains(&format!(r#"id="{id}""#)), "missing #{id}");
    }

    // Default rime_fuzzy enables auto_pair_punct and lock_half_shape.
    let cfg = client.get("/api/config")?;
    assert_eq!(cfg["rime_fuzzy"]["auto_pair_punct"], true);
    assert_eq!(cfg["rime_fuzzy"]["lock_half_shape"], true);

    // Round-trip toggle update through POST /api/config.
    let updated = client.post(
        "/api/config",
        json!({
            "rime_fuzzy": {
                "auto_pair_punct": false,
                "lock_half_shape": false
            }
        }),
    )?;
    assert_eq!(updated["rime_fuzzy"]["auto_pair_punct"], false);
    assert_eq!(updated["rime_fuzzy"]["lock_half_shape"], false);

    // GET /api/rime/setup exposes progress and warning fields cleanly.
    let setup = client.get("/api/rime/setup")?;
    assert_eq!(setup["step_index"], 0);
    assert_eq!(setup["step_total"], 0);
    assert!(setup["step_label"].is_null());
    assert!(setup["warning"].is_null());

    // Validate POST /api/rime/setup-all request schema without triggering real installs/downloads.
    client.expect_error(
        "/api/rime/setup-all",
        Some(json!({ "include_grammar": "invalid" })),
        400,
    )?;
    Ok(())
}

#[test]
fn update_api_routes_work_while_locked_and_expose_update_tab() -> Result<()> {
    use sha2::{Digest, Sha256};

    let dir = ScratchDir::new()?;
    let payload = b"MZ-fake-installer-9.9.9".to_vec();
    let expected_sha = hex::encode(Sha256::digest(&payload));
    let sums = format!("{expected_sha}  Typeriary-Setup-9.9.9-x64.exe\n");

    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let base_url = format!("http://{addr}");
    let mock_server = tiny_http::Server::from_listener(listener, None)
        .map_err(|e| anyhow!("bind mock update server: {e}"))?;
    let base_clone = base_url.clone();
    let _mock_handle = std::thread::spawn(move || {
        for req in mock_server.incoming_requests() {
            match req.url() {
                "/api/releases/latest" => {
                    let body = json!({
                        "tag_name": "v9.9.9",
                        "draft": false,
                        "prerelease": false,
                        "published_at": "2026-12-28T03:00:00Z",
                        "body": "Mock release notes for v9.9.9",
                        "html_url": format!("{base_clone}/releases/tag/v9.9.9"),
                        "assets": [
                            {
                                "name": "Typeriary-Setup-9.9.9-x64.exe",
                                "browser_download_url": format!("{base_clone}/releases/download/v9.9.9/Typeriary-Setup-9.9.9-x64.exe"),
                                "size": payload.len()
                            },
                            {
                                "name": "SHA256SUMS.txt",
                                "browser_download_url": format!("{base_clone}/releases/download/v9.9.9/SHA256SUMS.txt"),
                                "size": sums.len()
                            }
                        ]
                    })
                    .to_string()
                    .into_bytes();
                    let _ = req.respond(tiny_http::Response::from_data(body));
                }
                "/releases/download/v9.9.9/SHA256SUMS.txt" => {
                    let _ = req.respond(tiny_http::Response::from_data(sums.clone().into_bytes()));
                }
                "/releases/download/v9.9.9/Typeriary-Setup-9.9.9-x64.exe" => {
                    let _ = req.respond(tiny_http::Response::from_data(payload.clone()));
                }
                _ => {
                    let _ = req.respond(tiny_http::Response::empty(404));
                }
            }
        }
    });

    let server = GuiServer::start_with_update_source(
        dir.path(),
        false,
        crate::updater::UpdateSourceConfig::for_test(&base_url),
    )?;
    let client = Client::new(&server);

    // 1. Verify UI tab and controls exist in served HTML.
    let html = client
        .agent
        .get(server.url())
        .call()?
        .body_mut()
        .read_to_string()?;
    for id in [
        "tab-update",
        "page-update",
        "update-nav-dot",
        "update-check",
        "update-download",
        "update-cancel",
        "update-install",
        "update-auto-check",
        "update-auto-download",
        "update-open-github",
    ] {
        assert!(html.contains(&format!(r#"id="{id}""#)), "missing #{id}");
    }

    // 2. Enable & lock privacy lock; update APIs & update config toggles MUST stay accessible.
    client.post(
        "/api/privacy-lock/enable",
        json!({ "password": "secret-pass" }),
    )?;
    client.post("/api/privacy-lock/lock", json!({}))?;

    let state = client.get("/api/state")?;
    assert_eq!(state["privacy_lock"]["locked"], true);
    assert_eq!(state["update"]["source"], "github_release");

    let cfg = client.post(
        "/api/config",
        json!({ "update": { "auto_check": true, "auto_download": true } }),
    )?;
    assert_eq!(cfg["update"]["auto_check"], true);
    assert_eq!(cfg["update"]["auto_download"], true);

    // 3. End-to-end check + auto-download + SHA-256 verification while locked.
    client.post("/api/update/check", json!({ "auto_download": true }))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let final_status = loop {
        let s = client.get("/api/update")?;
        let phase = s["phase"].as_str().unwrap_or("");
        if !matches!(phase, "checking" | "downloading" | "verifying") {
            break s;
        }
        assert!(Instant::now() < deadline, "update timed out: {s}");
        std::thread::sleep(Duration::from_millis(30));
    };
    assert_eq!(final_status["phase"], "ready_to_install", "{final_status}");
    assert_eq!(final_status["has_update"], true);
    assert_eq!(final_status["ready_to_install"], true);
    assert_eq!(final_status["latest_version"], "9.9.9");
    assert_eq!(final_status["expected_sha256"], expected_sha);

    // Cancel on ReadyToInstall is a safe no-op returning current state.
    let after_cancel = client.post("/api/update/cancel", json!({}))?;
    assert_eq!(after_cancel["phase"], "ready_to_install");

    // 4. Never auto-installed on check/download completion; /api/update/install requires explicit call.
    // Simulate busy compile task returning 409 with busy_tasks when force=false.
    server.state.compile.lock().unwrap().running = true;
    let (status, body) = client.post_raw("/api/update/install", json!({ "force": false }))?;
    assert_eq!(status, 409);
    assert_eq!(body["busy_tasks"][0], "隐私复盘分析");
    server.state.compile.lock().unwrap().running = false;
    Ok(())
}

#[test]
fn cloud_translate_state_validation_key_reuse_and_redaction() -> Result<()> {
    let dir = ScratchDir::new()?;
    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);
    let review_key = "sk-server-deepseek-key-8899";

    // 1. Configure DeepSeek review key; GET /api/state exposes metadata & reuse flag, never key.
    client.post(
        "/api/config",
        json!({
            "mode": "remote_api",
            "remote_api": {
                "endpoint": "https://api.deepseek.com/v1",
                "model": "deepseek-chat",
                "api_key": review_key,
            }
        }),
    )?;
    let state = client.get("/api/state")?;
    assert!(!state.to_string().contains(review_key));
    let providers = state["translate_cloud_providers"].as_array().unwrap();
    assert_eq!(providers.len(), 4);
    assert_eq!(providers[0]["fixed_model"], "doubao-seed-2-1-lite-260915");
    assert_eq!(providers[3]["id"], "custom");
    assert_eq!(providers[3]["pill_label"], "+ 自定义");
    assert_eq!(providers[3]["is_custom"], true);
    assert_eq!(
        state["config"]["translate"]["cloud"]["deepseek"]["can_reuse_review_key"],
        true
    );
    assert_eq!(
        state["config"]["translate"]["cloud"]["doubao"]["can_reuse_review_key"],
        false
    );

    // 2. Reject endpoint or model override on built-in provider with HTTP 400.
    let (status, _) = client.post_raw(
        "/api/config",
        json!({
            "translate": {
                "backend": "cloud",
                "cloud": { "provider": "deepseek", "endpoint": "https://evil.example/v1" }
            }
        }),
    )?;
    assert_eq!(status, 400);
    let (status, _) = client.post_raw(
        "/api/config",
        json!({
            "translate": {
                "backend": "cloud",
                "cloud": { "provider": "doubao", "model": "other-model" }
            }
        }),
    )?;
    assert_eq!(status, 400);

    // 3. Accept HTTP endpoint & model on `+ 自定义` channel without requiring API key.
    let custom_saved = client.post(
        "/api/config",
        json!({
            "translate": {
                "backend": "cloud",
                "cloud": {
                    "provider": "custom",
                    "endpoint": "http://127.0.0.1:8080/v1",
                    "model": "my-custom-model"
                }
            }
        }),
    )?;
    assert_eq!(
        custom_saved["translate"]["cloud"]["custom"]["endpoint"],
        "http://127.0.0.1:8080/v1"
    );
    assert_eq!(
        custom_saved["translate"]["cloud"]["custom"]["model"],
        "my-custom-model"
    );

    // 3. Reuse review key into DeepSeek cloud translation slot & verify active_translate_target.
    let saved = client.post(
        "/api/config",
        json!({
            "translate": {
                "backend": "cloud",
                "cloud": {
                    "provider": "deepseek",
                    "reuse_review_api_key": true,
                }
            }
        }),
    )?;
    assert!(!saved.to_string().contains(review_key));
    assert_eq!(saved["translate"]["backend"], "cloud");
    assert_eq!(saved["translate"]["cloud"]["deepseek"]["has_api_key"], true);
    let state_after = client.get("/api/state")?;
    assert_eq!(state_after["active_translate_target"]["kind"], "cloud");
    assert_eq!(
        state_after["active_translate_target"]["provider"],
        "deepseek"
    );
    assert_eq!(state_after["active_translate_target"]["available"], true);
    assert!(!state_after.to_string().contains(review_key));

    // 4. Secret draft is blocked locally even through /api/translate/test.
    let test_res = client.post(
        "/api/translate/test",
        json!({ "text": "my key is sk-proj-abc1234567890" }),
    )?;
    assert_eq!(test_res["ok"], false);
    assert_eq!(
        test_res["message"],
        crate::translate::CLOUD_SECRET_BLOCKED_MSG
    );
    Ok(())
}

fn strip_js_strings_and_comments_preserving_len(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = vec![b' '; bytes.len()];
    let mut i = 0usize;
    let mut in_quote: Option<u8> = None;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    while i < bytes.len() {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();
        if b == b'\n' {
            out[i] = b'\n';
            in_line_comment = false;
            i += 1;
            continue;
        }
        if in_line_comment {
            i += 1;
            continue;
        }
        if in_block_comment {
            if b == b'*' && next == Some(b'/') {
                in_block_comment = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if let Some(q) = in_quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'/' && next == Some(b'/') {
            in_line_comment = true;
            i += 2;
            continue;
        }
        if b == b'/' && next == Some(b'*') {
            in_block_comment = true;
            i += 2;
            continue;
        }
        if matches!(b, b'\'' | b'"' | b'`') {
            in_quote = Some(b);
            i += 1;
            continue;
        }
        out[i] = b;
        i += 1;
    }
    String::from_utf8(out).expect("ASCII masked JS")
}

fn find_first_tdz_violation_in_function(
    fn_header_and_body: &str,
) -> Option<(String, usize, usize)> {
    let masked = strip_js_strings_and_comments_preserving_len(fn_header_and_body);
    let bytes = masked.as_bytes();
    let is_ident_start = |b: u8| b.is_ascii_alphabetic() || b == b'_' || b == b'$';
    let is_ident_cont = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$';

    let open_brace = masked.find('{')?;
    let header = &masked[..open_brace];

    let has_standalone_ident =
        |haystack: &str, ident: &str, skip_prop_keys: bool| -> Option<usize> {
            let h = haystack.as_bytes();
            let needle = ident.as_bytes();
            let mut idx = 0usize;
            while idx + needle.len() <= h.len() {
                if &h[idx..idx + needle.len()] == needle {
                    let left_ok = idx == 0 || !is_ident_cont(h[idx - 1]);
                    let right_ok =
                        idx + needle.len() == h.len() || !is_ident_cont(h[idx + needle.len()]);
                    if left_ok && right_ok {
                        // Ignore member access (`obj.busy` or `obj?.busy`).
                        let prev_non_ws = h[..idx]
                            .iter()
                            .rposition(|c| !c.is_ascii_whitespace())
                            .map(|p| h[p]);
                        if prev_non_ws == Some(b'.') {
                            idx += needle.len();
                            continue;
                        }
                        if skip_prop_keys {
                            let next_non_ws = h[idx + needle.len()..]
                                .iter()
                                .position(|c| !c.is_ascii_whitespace())
                                .map(|p| h[idx + needle.len() + p]);
                            if next_non_ws == Some(b':') && prev_non_ws != Some(b'?') {
                                idx += needle.len();
                                continue;
                            }
                        }
                        return Some(idx);
                    }
                }
                idx += 1;
            }
            None
        };

    // Scan top-level declarations (`brace_depth == 1 && paren_depth == 0` inside the function body) for `const`/`let`.
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut i = open_brace;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'(' {
            paren_depth += 1;
            i += 1;
            continue;
        }
        if b == b')' {
            paren_depth = paren_depth.saturating_sub(1);
            i += 1;
            continue;
        }
        if b == b'{' {
            brace_depth += 1;
            i += 1;
            continue;
        }
        if b == b'}' {
            brace_depth = brace_depth.saturating_sub(1);
            if brace_depth == 0 {
                break;
            }
            i += 1;
            continue;
        }
        if brace_depth == 1
            && paren_depth == 0
            && is_ident_start(b)
            && (i == 0 || !is_ident_cont(bytes[i - 1]))
        {
            let start = i;
            while i < bytes.len() && is_ident_cont(bytes[i]) {
                i += 1;
            }
            let kw = &masked[start..i];
            if matches!(kw, "const" | "let") {
                let mut j = i;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && is_ident_start(bytes[j]) {
                    let id_start = j;
                    while j < bytes.len() && is_ident_cont(bytes[j]) {
                        j += 1;
                    }
                    let var_name = &masked[id_start..j];
                    let before_body = &masked[open_brace + 1..start];
                    let declared_in_params =
                        has_standalone_ident(header, var_name, false).is_some();
                    let declared_earlier = ["const ", "let ", "var ", "function "]
                        .iter()
                        .any(|prefix| before_body.contains(&format!("{prefix}{var_name}")));
                    if !declared_in_params
                        && !declared_earlier
                        && let Some(use_rel) = has_standalone_ident(before_body, var_name, true)
                    {
                        let use_line = masked[..open_brace + 1 + use_rel]
                            .bytes()
                            .filter(|&c| c == b'\n')
                            .count()
                            + 1;
                        let decl_line = masked[..start].bytes().filter(|&c| c == b'\n').count() + 1;
                        return Some((var_name.to_owned(), use_line, decl_line));
                    }
                }
            }
            continue;
        }
        i += 1;
    }
    None
}

#[test]
fn gui_html_has_no_tdz_before_initialization_and_isolates_refresh_sections() {
    // Self-check: ensure our TDZ detector catches the exact `busy` before initialization pattern.
    let buggy = "function renderRime(status, job) {\n  switchBtn.disabled = busy;\n  const busy = rimeStarting || job.running;\n}";
    assert_eq!(
        find_first_tdz_violation_in_function(buggy),
        Some(("busy".into(), 2, 3))
    );

    let html = include_str!("gui.html");
    let mut search_from = 0usize;
    let mut audited_functions = 0usize;
    let mut checked_render_rime = false;
    let mut checked_refresh_state = false;

    while let Some(rel) = html[search_from..].find("<script") {
        let script_start = search_from + rel;
        let js_start = html[script_start..].find('>').unwrap() + script_start + 1;
        let js_end = html[js_start..].find("</script>").unwrap() + js_start;
        let js = &html[js_start..js_end];
        search_from = js_end + "</script>".len();

        let mut cursor = 0usize;
        while let Some(fn_rel) = js[cursor..].find("function ") {
            let pos = cursor + fn_rel;
            let line_start = js[..pos].rfind('\n').map_or(0, |n| n + 1);
            let prefix = js[line_start..pos].trim();
            let indent_len = js[line_start..pos]
                .chars()
                .take_while(|c| *c == ' ' || *c == '\t')
                .count();
            let after = &js[pos + "function ".len()..];
            let name_end = after
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '$')
                .unwrap_or(after.len());
            let name = &after[..name_end];
            if !name.is_empty()
                && (prefix.is_empty() || prefix == "async")
                && indent_len <= 4
                && let Some(body) = extract_js_function_body(js, name)
            {
                let body_end = (body.as_ptr() as usize - js.as_ptr() as usize) + body.len();
                let full_fn = &js[pos..body_end];
                if let Some((var_name, use_line, decl_line)) =
                    find_first_tdz_violation_in_function(full_fn)
                {
                    panic!(
                        "JS TDZ violation in `{name}`: `{var_name}` referenced on relative line {use_line} before declaration on line {decl_line}"
                    );
                }
                if name == "renderRime" {
                    checked_render_rime = true;
                    let decl = body
                        .find("const busy =")
                        .expect("renderRime must declare const busy");
                    let first_use = body
                        .find("switchBtn.disabled = busy")
                        .expect("renderRime must bind switchBtn.disabled");
                    assert!(
                        decl < first_use,
                        "renderRime must initialize `busy` before `switchBtn.disabled = busy`"
                    );
                }
                if name == "refreshState" {
                    checked_refresh_state = true;
                    assert!(
                        body.contains("const runSection ="),
                        "refreshState must isolate independent section renders"
                    );
                }
                audited_functions += 1;
                cursor = body_end;
                continue;
            }
            cursor = pos + "function ".len();
        }
    }
    assert!(
        audited_functions >= 40,
        "expected to audit top-level JS functions, got {audited_functions}"
    );
    assert!(checked_render_rime, "renderRime not audited");
    assert!(checked_refresh_state, "refreshState not audited");
    assert!(
        html.contains("id=\"rime-signout-windows\"")
            && html.contains("/api/rime/signout-windows")
            && html.contains("weasel_ipc_warning"),
        "gui.html must expose Weasel IPC mismatch warning and one-click Windows sign-out"
    );
    assert!(
        html.contains("el(prefix === 'trace' ? 'trace-summary-model' : prefix + '-model')")
            && html.contains("function formatCoverageGap("),
        "gui.html must bind trace-summary-model and format coverage gap intervals"
    );
}

#[test]
fn external_local_compile_live_probes_512k_context_and_omits_schema_when_thinking() -> Result<()> {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let seen_chat_reqs = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_chat_srv = Arc::clone(&seen_chat_reqs);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    listener.set_nonblocking(true)?;
    let server_thread = thread::spawn(move || -> Result<()> {
        while !stop_srv.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(10));
                continue;
            };
            stream.set_nonblocking(false)?;
            let mut reader = BufReader::new(stream.try_clone()?);
            let mut request_line = String::new();
            if reader.read_line(&mut request_line)? == 0 {
                continue;
            }
            let mut content_len = 0usize;
            for line in (&mut reader).lines() {
                let line = line?;
                if line.is_empty() {
                    break;
                }
                if let Some((name, val)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    content_len = val.trim().parse().unwrap_or(0);
                }
            }
            let mut body_buf = vec![0u8; content_len];
            if content_len > 0 {
                reader.read_exact(&mut body_buf)?;
            }
            if request_line.starts_with("POST /v1/chat/completions") {
                let parsed: Value = serde_json::from_slice(&body_buf)?;
                seen_chat_srv.lock().unwrap().push(parsed);
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n"
                )?;
                let output_json = serde_json::json!({
                    "perspective": "daily",
                    "main_work": ["项目A：完成了 512K 上下文单次直出日报分析"],
                    "problems": [],
                    "side_tracks": []
                })
                .to_string();
                let frames = [
                    json!({"choices": [{"delta": {"reasoning_content": "梳理整天记录并按项目归纳"}}]}),
                    json!({"choices": [{"delta": {"content": output_json}, "finish_reason": "stop"}]}),
                ];
                for frame in frames {
                    write!(stream, "data: {frame}\n\n")?;
                    stream.flush()?;
                }
                write!(stream, "data: [DONE]\n\n")?;
                stream.flush()?;
            } else if request_line.starts_with("GET /v1/models") {
                let body =
                    r#"{"data":[{"id":"qwen3.5-512k","max_model_len":524288,"loaded":true}]}"#;
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
            } else if request_line.starts_with("GET /health") {
                let body = r#"{"service":"strata","model":"qwen3.5-512k","max_context":524288,"loaded":true}"#;
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
            } else {
                write!(
                    stream,
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )?;
            }
        }
        Ok(())
    });

    let dir = ScratchDir::new()?;
    let mut store = MemoryStore::open(dir.path())?;
    // Insert >10,000 tokens worth of commits (would split into 3+ chunks under 8K fallback,
    // but must compile in 1 direct pass when live-probed 512K context is respected!).
    let base_ts = 1_798_506_000_000u64;
    for i in 0..8u64 {
        store.insert_commit(&crate::store::NewCommit {
            timestamp_ms: base_ts + i * 1_800_000,
            app: "antigravity.exe".into(),
            window_title: format!("项目A 窗口 {i}"),
            peer_name: None,
            session_id: i + 1,
            origin: "ime".into(),
            reason: "enter".into(),
            text: format!(
                "第{i}段较长工作记录：{}",
                "推进核心功能与联调排查细节。".repeat(80)
            ),
            dwell_ms: Some(5_000),
        })?;
    }

    let server = GuiServer::start(dir.path(), false)?;
    let client = Client::new(&server);
    client.post(
        "/api/config",
        json!({
            "mode": "external_local",
            "analysis_think": true,
            "external_local": {
                "base_url": format!("http://{addr}"),
                "model": "qwen3.5-512k"
            }
        }),
    )?;

    let started = client.post(
        "/api/compile",
        json!({ "perspective": "daily", "range": "all" }),
    )?;
    assert_eq!(started["running"], true);

    let mut final_job = Value::Null;
    for _ in 0..100 {
        let cur = client.get("/api/compile")?;
        if cur["running"] == false {
            final_job = cur;
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    stop.store(true, Ordering::Relaxed);
    let _ = server_thread.join();

    assert_eq!(final_job["phase"], "ready", "{final_job}");
    assert_eq!(
        final_job["chunk_total"], 1,
        "512K ctx must use single direct pass: {final_job}"
    );

    let reqs = seen_chat_reqs.lock().unwrap();
    assert_eq!(
        reqs.len(),
        1,
        "expected exactly 1 single-pass completion request"
    );
    assert_eq!(reqs[0]["chat_template_kwargs"]["enable_thinking"], true);
    assert!(
        reqs[0].get("response_format").is_none(),
        "thinking mode must not attach unverified response_format: {}",
        reqs[0]
    );
    assert_eq!(
        reqs[0]["max_tokens"], 16_384,
        "512K ctx with thinking enabled must reserve 16K output tokens"
    );
    Ok(())
}

#[test]
fn gui_html_compliance_redesign_invariants() {
    let html = include_str!("gui.html");

    // 1. Every POST /api/config call must route through saveConfig() (which sends expected_revision & handles 409).
    let raw_config_posts = html.matches("api('/api/config'").count();
    assert_eq!(
        raw_config_posts, 1,
        "expected exactly 1 api('/api/config') call inside saveConfig(), found {raw_config_posts}"
    );
    assert!(html.contains("async function saveConfig(patch)"));
    assert!(html.contains("expected_revision: configRevision"));
    assert!(html.contains("error.status === 409"));

    // 2. Semantic WCAG & sidebar/canvas separation tokens must be wired cleanly.
    for token in [
        "var(--on-danger)",
        "var(--on-success)",
        "var(--sidebar-warning)",
        "var(--sidebar-dot-on)",
        "class=\"danger-subtle",
        "class=\"key-input-row\"",
        "class=\"review-rail\"",
        "class=\"report-toolbar\"",
        "class=\"columns translate-columns\"",
        "class=\"columns vault-columns\"",
        "class=\"columns privacy-columns\"",
        "class=\"api-model-row\"",
        "class=\"translate-timing-grid\"",
        "role=\"switch\"",
        "id=\"history-count\"",
        "id=\"voice-hold-current\"",
    ] {
        assert!(html.contains(token), "gui.html missing redesign marker: {token}");
    }

    // 3. Doctor panel localizes all modern Rust doctor.rs check names and summaries.
    for key in [
        "builtin_runtime:",
        "hardware:",
        "queue_storage:",
        "function formatDoctorSummary(check)",
    ] {
        assert!(html.contains(key), "gui.html missing doctor localization: {key}");
    }

    // 4. All built-in theme rules emit the new WCAG foreground/sidebar contrast tokens.
    let all_css = crate::theme::ThemeRegistry::builtins_only().render_all_themes_css();
    for css_var in [
        "--on-danger:",
        "--on-success:",
        "--sidebar-warning:",
        "--sidebar-dot-on:",
    ] {
        assert!(all_css.contains(css_var), "theme CSS missing {css_var}");
    }

    // 5. Minimal-label & instant-apply compliance: no duplicate engine banner, no manual apply for options,
    // clear active daily-review plan summary, plain-text report editor, and accessible sr-only filter labels.
    for removed in [
        "active-engine-banner",
        "id=\"prompt-help\"",
        "rime-theme-head",
        "theme-card-tags",
        "id=\"fuzzy-apply\"",
        "id=\"daily-review-save\"",
        "id=\"save-advanced\"",
        "id=\"save-retention\"",
        "id=\"builtin-save-settings\"",
        "id=\"report-save\"",
    ] {
        assert!(
            !html.contains(removed),
            "gui.html kept redundant label or manual-apply markup: {removed}"
        );
    }
    assert!(html.contains(r#"id="daily-review-plan-summary""#));
    assert!(html.contains(r#"class="report-editor""#));
    assert!(!html.contains(r#"class="report-editor mono""#));
    assert!(html.contains(r#"class="sr-only" for="query""#));
    assert!(html.contains(r#"class="sr-only" for="peer""#));
    assert!(html.contains(r#"class="sr-only" for="app""#));
}
