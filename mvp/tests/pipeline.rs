mod support;

use std::{
    fs,
    process::{Command, Output},
};

use anyhow::Result;
use rusqlite::Connection;
use serde_json::Value;
use support::ScratchDir;
use typeriary::{compile::compile_memories, store::MemoryStore};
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
    command.arg("--data-dir").arg(data.path());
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
            compile_memories(
                &store,
                &mut vault,
                &mut queue,
                &backend,
                perspective,
                true,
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
    let missing_key = cli(&data)
        .arg("compile")
        .env_remove("TYPERIARY_VAULT_KEY")
        .output()?;
    assert!(!missing_key.status.success());
    assert!(String::from_utf8(missing_key.stderr)?.contains("TYPERIARY_VAULT_KEY is required"));

    let key = cli(&data).arg("generate-vault-key").output()?;
    assert_success(&key);
    let key = String::from_utf8(key.stdout)?;
    assert_eq!(hex::decode(key.trim())?.len(), 32);
    let output = cli(&data)
        .args(["compile", "--audit", "--format", "json", "--register-peers"])
        .env("TYPERIARY_VAULT_KEY", key.trim())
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
