mod support;

use std::{
    fs,
    process::{Command, Output},
};

use anyhow::Result;
use rusqlite::Connection;
use serde_json::Value;
use support::ScratchDir;
use typeriary::{
    compile::{CompileRange, CompileSettings, compile_memories_in_range},
    store::MemoryStore,
};
use typeriary_poc_privacy_gateway::{
    compiler::{Compilation, Perspective, PreparedCompilation},
    gateway::{BackendResult, InferenceBackend, MockBackend},
    queue::Queue,
    vault::Vault,
};

const SECRET: &str = "sk-fixture_Key12Zx";
const OTHER_LINE: &str = "Architecture agenda stays local to the report";
const FIXTURE: &str = concat!(
    r#"{"type":"commit","timestamp_ms":1000,"data":{"session_id":1,"text":"我会给张三发结算","reason":"IdleTimeout","origin":"Typing","context":{"process_name":"Weixin.exe","peer_name":"张三","window_title":"微信"}}}"#,
    "\n",
    r#"{"type":"commit","timestamp_ms":2000,"data":{"session_id":2,"text":"Architecture agenda stays local to the report","reason":"SendClear","origin":"Typing","context":{"process_name":"editor.exe","window_title":"Design notes"}}}"#,
    "\n",
    r#"{"type":"commit","timestamp_ms":3000,"data":{"session_id":1,"text":"我会给张三发结算清单，测试凭据 sk-fixture_Key12Zx","reason":"SendClear","origin":"VisualOcr","context":{"process_name":"Weixin.exe","peer_name":"张三","window_title":"微信"}}}"#,
    "\n",
    r#"{"type":"commit","timestamp_ms":4000,"data":{"session_id":3,"text":"李四，你来确认交付时间吗？","reason":"SendClear","origin":"Typing","context":{"process_name":"dingtalk.exe","peer_name":"李四","window_title":"钉钉"}}}"#,
    "\n",
);

fn cli(data: &ScratchDir) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_typeriary"));
    command
        .arg("--data-dir")
        .arg(data.path())
        .env_remove("TYPERIARY_VAULT_KEY");
    command
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn import_fixture(data: &ScratchDir) -> Result<()> {
    let path = data.path().join("中文记录.ndjson");
    fs::write(&path, FIXTURE)?;
    let output = cli(data).arg("import-ndjson").arg(path).output()?;
    assert_success(&output);
    let stats: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(stats["parsed"], 4);
    assert_eq!(stats["inserted"], 4);
    assert_eq!(stats["superseded"], 1);
    assert_eq!(stats["active_commits"], 3);
    Ok(())
}

fn assert_protected(payload: &str) {
    for token in ["[P1]", "[P2]", "[SECRET]"] {
        assert!(payload.contains(token), "missing {token} in {payload}");
    }
    for raw in ["张三", "李四", SECRET] {
        assert!(
            !payload.contains(raw),
            "outbound payload includes an original span"
        );
    }
}

#[derive(Default)]
struct InspectingMock(MockBackend);

impl InferenceBackend for InspectingMock {
    fn health_check(&self) -> BackendResult<()> {
        self.0.health_check()
    }

    fn compile(&self, request: &PreparedCompilation) -> BackendResult<Compilation> {
        let payload = serde_json::to_string(request).expect("serialize request");
        assert_protected(&payload);
        assert_eq!(request.sessions().len(), 3);
        assert!(payload.contains("结算清单"));
        self.0.compile(request)
    }
}

#[test]
fn imports_multiple_apps_and_saves_rehydrated_daily_and_handoff_reports() -> Result<()> {
    let data = ScratchDir::new()?;
    import_fixture(&data)?;
    let store = MemoryStore::open(data.path())?;
    let mut vault = Vault::open(data.path().join("vault.sqlite3"), &Vault::generate_key())?;
    let queue_path = data.path().join("queue.sqlite3");
    let mut queue = Queue::open(&queue_path)?;
    let backend = InspectingMock::default();
    for perspective in [Perspective::Daily, Perspective::Handoff] {
        let report =
            compile_memories_in_range(
                &store,
                &mut vault,
                &mut queue,
                &backend,
                CompileSettings {
                    perspective,
                    range: CompileRange::all(),
                    register_peers: true,
                    ..Default::default()
                },
                |diff| {
                    assert!(diff.iter().any(|entry| entry.hit.original_span == "张三"
                        && entry.hit.masked_token == "[P1]"));
                    assert!(diff.iter().any(|entry| entry.hit.original_span == "李四"
                        && entry.hit.masked_token == "[P2]"));
                    assert!(diff.iter().any(|entry| entry.hit.rule_source.is_secret()));
                    Ok(())
                },
            )?;
        assert_eq!(report.perspective, perspective.to_string());
        assert_eq!(report.commit_count, 3);
        assert_eq!(report.date_label.len(), 10);
        let restored: Compilation = serde_json::from_str(&report.report_json)?;
        assert_eq!(restored.perspective(), perspective);
        for local_report in [&report.report_json, &report.report_markdown] {
            assert!(local_report.contains("张三"));
            assert!(local_report.contains("李四"));
            assert!(local_report.contains("[SECRET]"));
            assert!(local_report.contains(OTHER_LINE));
            assert!(!local_report.contains(SECRET));
        }
        assert_eq!(store.latest_compilation(Some(perspective))?, Some(report));
    }
    let queue_sql = Connection::open(&queue_path)?;
    let payloads = queue_sql
        .prepare("SELECT payload FROM jobs WHERE state = 'DONE'")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(payloads.len(), 2);
    for payload in payloads {
        assert_protected(&payload);
    }
    drop(store);
    let store = MemoryStore::open(data.path())?;
    assert_eq!(
        store.latest_compilation(None)?.unwrap().perspective,
        "handoff"
    );
    assert!(
        store
            .latest_compilation(Some(Perspective::Daily))?
            .is_some()
    );
    Ok(())
}

#[test]
fn cli_keeps_audit_on_stderr_and_prints_compilation_json() -> Result<()> {
    let data = ScratchDir::new()?;
    let help = cli(&data).arg("--help").output()?;
    assert_success(&help);
    assert!(String::from_utf8(help.stdout)?.starts_with("Typeriary local capture and memory"));
    import_fixture(&data)?;
    let compiled = cli(&data).arg("compile").output()?;
    assert_success(&compiled);
    let key_file = data.path().join("vault.key");
    let first = fs::read(&key_file)?;
    assert_success(&cli(&data).arg("compile").output()?);
    assert!(first == fs::read(&key_file)?);
    let invalid = cli(&data)
        .arg("compile")
        .env("TYPERIARY_VAULT_KEY", SECRET)
        .output()?;
    assert!(!invalid.status.success());
    let error = String::from_utf8(invalid.stderr)?;
    assert!(error.contains("64 hex digits") && !error.contains(SECRET));

    let key = cli(&data).arg("generate-vault-key").output()?;
    assert_success(&key);
    let key = String::from_utf8(key.stdout)?;
    assert_eq!(hex::decode(key.trim())?.len(), 32);
    let output = cli(&data)
        .args(["compile", "--audit", "--format", "json", "--register-peers"])
        .output()?;
    assert_success(&output);
    let audit = String::from_utf8(output.stderr)?;
    assert!(audit.contains("Outbound Privacy Diff (local)"));
    assert!(audit.contains("\"张三\"\t[P1]"));
    assert!(audit.contains("[credential hidden]"));
    assert!(!audit.contains(SECRET));
    assert!(!audit.contains("结算清单"));
    assert!(!audit.contains(OTHER_LINE));
    let report: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report["perspective"], "daily");
    assert!(
        report["main_work"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line.as_str().unwrap().contains("张三"))
    );

    let recall = cli(&data).args(["recall", "--peer", "张三"]).output()?;
    assert_success(&recall);
    let recall = String::from_utf8(recall.stdout)?;
    assert!(recall.contains("3000 ms | Weixin.exe | 张三"));
    assert!(recall.contains("结算清单"));
    assert!(!recall.contains(OTHER_LINE));
    let stats = cli(&data).arg("stats").output()?;
    assert_success(&stats);
    let stats = String::from_utf8(stats.stdout)?;
    assert!(stats.contains("Contacts: 2"));
    assert!(stats.contains("Weixin.exe: 1 active / 2 stored"));
    Ok(())
}

fn json_command(data: &ScratchDir, args: &[&str]) -> Result<Value> {
    let output = cli(data).args(args).output()?;
    assert_success(&output);
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[test]
fn cli_json_storage_config_vault_and_diagnostics() -> Result<()> {
    let data = ScratchDir::new()?;
    import_fixture(&data)?;
    assert_eq!(
        json_command(&data, &["stats", "--json"])?["active_commits"],
        3
    );
    let hits = json_command(
        &data,
        &["recall", "architecture", "--app", "editor.exe", "--json"],
    )?;
    assert_eq!(hits[0]["text"], OTHER_LINE);
    let id = hits[0]["id"].as_i64().unwrap().to_string();
    assert_eq!(
        json_command(&data, &["vault", "list", "--json"])?,
        serde_json::json!([])
    );
    assert_eq!(
        json_command(
            &data,
            &[
                "vault", "register", "--kind", "project", "Mercury", "--alias", "M", "--alias",
                "水星", "--json"
            ]
        )?,
        "[PROJ_1]"
    );
    let list = json_command(&data, &["vault", "list", "--json"])?;
    assert_eq!(
        list[0],
        serde_json::json!({"kind":"project","token":"[PROJ_1]","canonical":"Mercury","aliases":["M","水星"]})
    );
    assert_eq!(
        json_command(&data, &["vault", "forget", "水星", "--json"])?,
        true
    );
    assert_eq!(
        json_command(&data, &["vault", "forget", "水星", "--json"])?,
        false
    );
    let rejected_key = cli(&data)
        .args([
            "config",
            "set",
            &serde_json::json!({"api_key":SECRET,"mode":"remote_api"}).to_string(),
        ])
        .output()?;
    assert!(!rejected_key.status.success());
    let rejected_err = String::from_utf8(rejected_key.stderr)?;
    assert!(rejected_err.contains("api_key") && !rejected_err.contains(SECRET));
    let patch = serde_json::json!({"mode":"remote_api","remote_api":{"model":"fixture","endpoint":"https://example.invalid/v1"},"retention_days":7});
    let public = json_command(&data, &["config", "set", &patch.to_string(), "--json"])?;
    assert_eq!(public["mode"], "remote_api");
    assert_eq!(public["remote_api"]["model"], "fixture");
    assert_eq!(
        public["remote_api"]["endpoint"],
        "https://example.invalid/v1"
    );
    assert_eq!(public["remote_api"]["has_api_key"], false);
    assert!(public.get("api_key").is_none() && !public.to_string().contains(SECRET));
    assert_eq!(public, json_command(&data, &["config", "show", "--json"])?);
    let bad = cli(&data)
        .args([
            "config",
            "set",
            &serde_json::json!({"retention_days":SECRET}).to_string(),
        ])
        .output()?;
    assert!(!bad.status.success());
    assert!(!String::from_utf8(bad.stderr)?.contains(SECRET));
    let doctor = json_command(&data, &["doctor", "--json"])?;
    assert_eq!(doctor["ok"], true);
    assert!(!doctor.to_string().contains(SECRET));
    #[cfg(windows)]
    assert!(json_command(&data, &["rime", "status", "--json"])?["weasel_installed"].is_boolean());
    assert_eq!(
        json_command(&data, &["memory", "delete", &id, "--json"])?,
        true
    );
    assert_eq!(
        json_command(&data, &["memory", "delete", &id, "--json"])?,
        false
    );
    assert_eq!(
        json_command(
            &data,
            &["memory", "purge", "--older-than-days", "1", "--json"]
        )?,
        3
    );
    assert_eq!(json_command(&data, &["stats", "--json"])?["raw_commits"], 0);
    Ok(())
}

#[test]
fn cli_compile_windows_and_explicit_endpoints() -> Result<()> {
    let data = ScratchDir::new()?;
    import_fixture(&data)?;
    for range in ["today", "last_7_days"] {
        let output = cli(&data).args(["compile", "--range", range]).output()?;
        assert!(!output.status.success());
        assert!(String::from_utf8(output.stderr)?.contains("no active memories"));
    }
    let report = json_command(
        &data,
        &[
            "compile",
            "--range",
            "all",
            "--since-ms",
            "2000",
            "--until-ms",
            "2000",
            "--format",
            "json",
        ],
    )?;
    let lines = report["main_work"].as_array().unwrap();
    assert!(
        lines
            .iter()
            .any(|v| v.as_str().unwrap().contains(OTHER_LINE))
    );
    assert!(!report.to_string().contains("结算清单"));
    Ok(())
}

#[test]
fn configured_cli_backends_receive_masked_sessions_and_prompt_overrides() -> Result<()> {
    use serde_json::json;
    use std::time::Duration;
    use tiny_http::{Response, Server};

    // Legacy modes must be rejected by v2 config validation.
    for legacy_mode in ["legacy_unknown_mode", "custom_api"] {
        let data = ScratchDir::new()?;
        let rejected = cli(&data)
            .args(["config", "set", &json!({"mode": legacy_mode}).to_string()])
            .output()?;
        assert!(
            !rejected.status.success(),
            "expected legacy mode {legacy_mode} to be rejected"
        );
    }

    let data = ScratchDir::new()?;
    import_fixture(&data)?;
    let mock = Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
    let endpoint = format!("http://{}/v1", mock.server_addr());
    let config = json!({
        "mode": "external_local",
        "external_local": {
            "base_url": endpoint,
            "model": "fixture",
        },
        "analysis_think": true,
        "translate": { "think": false },
        "timeout_secs": 3,
        "prompts": { "daily": "Highlight decisions." }
    });
    json_command(&data, &["config", "set", &config.to_string(), "--json"])?;
    let worker = std::thread::spawn(move || -> Result<()> {
        let mut saw_models = false;
        let mut chat = None;
        for _ in 0..8 {
            let req = mock
                .recv_timeout(Duration::from_secs(8))?
                .ok_or_else(|| anyhow::anyhow!("missing backend request"))?;
            match req.url() {
                "/v1/models" => {
                    saw_models = true;
                    req.respond(Response::from_string(
                        r#"{"data":[{"id":"fixture","max_model_len":32768}]}"#,
                    ))?;
                }
                "/health" | "/v1/status" | "/props" => {
                    req.respond(Response::from_string("{}"))?;
                }
                "/v1/chat/completions" => {
                    chat = Some(req);
                    break;
                }
                other => anyhow::bail!("unexpected backend request path: {other}"),
            }
        }
        assert!(
            saw_models,
            "expected /v1/models probe before /v1/chat/completions"
        );
        let mut chat =
            chat.ok_or_else(|| anyhow::anyhow!("missing /v1/chat/completions request"))?;
        let payload: Value = serde_json::from_reader(chat.as_reader())?;
        assert_eq!(payload["model"], "fixture");
        assert!(payload.get("think").is_none());
        assert!(
            payload["messages"][0]["content"]
                .as_str()
                .unwrap()
                .ends_with("Highlight decisions.")
        );
        assert_protected(payload["messages"][1]["content"].as_str().unwrap());
        let report = json!({
            "perspective": "daily",
            "main_work": ["configured report"],
            "problems": [],
            "side_tracks": []
        });
        let message = json!({"content": report.to_string()});
        let result = json!({"choices": [{"message": message, "finish_reason": "stop"}]});
        chat.respond(Response::from_string(result.to_string()))?;
        Ok(())
    });
    let output = cli(&data)
        .args([
            "compile",
            "--use-config",
            "--register-peers",
            "--format",
            "json",
        ])
        .output()?;
    worker.join().unwrap()?;
    assert_success(&output);
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout)?["main_work"][0],
        "configured report"
    );
    Ok(())
}

#[test]
fn cli_mcp_flushes_each_reply_while_stdin_is_open() -> Result<()> {
    use std::{
        io::{BufRead, BufReader, Write},
        process::Stdio,
    };
    let data = ScratchDir::new()?;
    let mut child = cli(&data)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    writeln!(
        input,
        "{}",
        serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    )?;
    writeln!(
        input,
        "{}",
        serde_json::json!({"jsonrpc":"2.0","method":"ping","id":42})
    )?;
    let mut line = String::new();
    output.read_line(&mut line)?;
    assert_eq!(
        serde_json::from_str::<Value>(&line)?,
        serde_json::json!({"jsonrpc":"2.0","id":42,"result":{}})
    );
    drop(input);
    assert!(child.wait()?.success());
    Ok(())
}
