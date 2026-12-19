use std::{
    fs,
    io::{self, BufRead, Write},
    path::Path,
};

use anyhow::{Result, anyhow};
use serde::Deserialize;
use serde_json::{Value, json};
use typeriary_poc_privacy_gateway::{
    compiler::Perspective,
    gateway::{InferenceBackend, MockBackend},
    queue::Queue,
    vault::EntityKind,
};

use crate::{
    compile::{CompileRange, CompileSettings, CompileWindow, compile_memories_in_range},
    config::{GuiConfig, open_vault},
    doctor::run_doctor,
    store::MemoryStore,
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

fn scrub_saved_keys(data_dir: &Path, message: &str) -> String {
    let config = GuiConfig::load(data_dir).ok().or_else(|| {
        fs::read(data_dir.join("config.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<GuiConfig>(&bytes).ok())
    });
    let Some(config) = config else {
        return message.to_owned();
    };
    let mut secrets: Vec<&str> = [config.api_key.as_deref(), config.translate.api_key.as_deref()]
        .into_iter()
        .flatten()
        .flat_map(|key| {
            let trimmed = key.strip_prefix("Bearer ").unwrap_or(key);
            [key, trimmed]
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
            "Compile a privacy-filtered report. Defaults to offline inference and peer masking. Explicit timestamps override the local-time window bounds.",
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
                let loaded_config = if use_config.unwrap_or(false) {
                    Some(GuiConfig::load(dir)?)
                } else {
                    None
                };
                let backend: Box<dyn InferenceBackend> = match &loaded_config {
                    Some(cfg) => cfg.analysis_backend()?,
                    None => Box::new(MockBackend::default()),
                };
                let custom_prompt = loaded_config
                    .as_ref()
                    .and_then(|cfg| cfg.prompts.for_perspective(perspective));
                let lease_ms = loaded_config
                    .as_ref()
                    .map(|cfg| cfg.timeout_secs.saturating_add(60).saturating_mul(1000) as i64);
                serde_json::to_value(compile_memories_in_range(
                    &store()?,
                    &mut open_vault(dir)?,
                    &mut Queue::open(dir.join("queue.sqlite3"))?,
                    backend.as_ref(),
                    CompileSettings {
                        perspective,
                        range,
                        register_peers: register_peers.unwrap_or(false),
                        custom_prompt,
                        lease_ms,
                    },
                    |_| Ok(()),
                )?)?
            }
            Self::VaultList {} => serde_json::to_value(open_vault(dir)?.list_entities()?)?,
            Self::VaultRegister {
                kind,
                canonical,
                aliases,
            } => {
                let aliases = aliases.unwrap_or_default();
                json!(open_vault(dir)?.register(
                    kind,
                    &canonical,
                    &aliases.iter().map(String::as_str).collect::<Vec<_>>()
                )?)
            }
            Self::VaultForget { selector } => json!(open_vault(dir)?.forget(&selector)?),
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
    use crate::{store::NewCommit, test_support::ScratchDir};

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
        GuiConfig {
            mode: crate::config::BackendMode::CustomApi,
            ..Default::default()
        }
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
        assert!(open_vault(dir2.path())?.list_entities()?.is_empty());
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
    fn tool_errors_scrub_saved_api_keys() -> Result<()> {
        let dir = ScratchDir::new()?;
        let main_key = "sk-mcp-main-secret-1111";
        let translate_key = "sk-mcp-translate-secret-2222";
        GuiConfig {
            api_key: Some(main_key.into()),
            translate: crate::config::TranslateConfig {
                api_key: Some(translate_key.into()),
                ..Default::default()
            },
            ..Default::default()
        }
        .save(dir.path())?;
        let scrubbed = scrub_saved_keys(
            dir.path(),
            &format!("upstream failed with Bearer {main_key} and {translate_key}"),
        );
        assert!(!scrubbed.contains(main_key));
        assert!(!scrubbed.contains(translate_key));
        assert!(scrubbed.contains("[credential hidden]"));
        Ok(())
    }
}
