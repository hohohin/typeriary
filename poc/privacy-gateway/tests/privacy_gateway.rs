use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;

use anyhow::{Result, ensure};
use rusqlite::Connection;
use serde_json::{Value, json};
use typeriary_poc_privacy_gateway::{
    compiler::{Compilation, Perspective, PreparedCompilation},
    gateway::{BackendResult, InferenceBackend, MockBackend, OpenAiCompatBackend},
    ingest::{
        CapturedCommit, format_sessions, is_noise_commit, read_ndjson_file,
        render_compilation_markdown, should_coalesce_draft,
    },
    queue::{JobState, Queue},
    scrubber::RuleSource,
    vault::{EntityKind, Vault},
};

const SECRETS: &[&str] = &[
    "sk-syntheticBilingualTest8fGx42",
    "ghp_syntheticBilingualTest7Pq92",
    "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJmYWtlIn0.fakeSignature123",
    "H9vDpbF2yW7qrX4tNc6kJ0sZ",
    "+86 138-0013-8000",
    "11010519491231002X",
    "6222 0212 3456 7890 123",
    "-----BEGIN PRIVATE KEY-----\nZmFrZSBrZXk=\n-----END PRIVATE KEY-----",
];
const ENTITIES: &[&str] = &[
    "张三",
    "张总",
    "张",
    "张三丰",
    "核心项目X",
    "项目",
    "Project Atlas",
    "Atlas Pilot",
    "Alice Morgan",
    "Captain North",
];

fn fixture(vault: &mut Vault) -> Result<Vec<String>> {
    assert_eq!(
        vault.register(EntityKind::Person, "张三", &["张总"])?,
        "[P1]"
    );
    assert_eq!(vault.register(EntityKind::Person, "张", &[])?, "[P2]");
    assert_eq!(vault.register(EntityKind::Person, "张三丰", &[])?, "[P3]");
    assert_eq!(
        vault.register(EntityKind::Person, "Alice Morgan", &["Captain North"])?,
        "[P4]"
    );
    assert_eq!(
        vault.register(
            EntityKind::Project,
            "核心项目X",
            &["Project Atlas", "Atlas Pilot"]
        )?,
        "[PROJ_1]"
    );
    assert_eq!(
        vault.register(EntityKind::Project, "项目", &[])?,
        "[PROJ_2]"
    );

    Ok(vec![
        format!(
            "09:00 微信：张总与张三丰审核核心项目X，张确认项目。\n我会明天给张三发核对清单。\n密钥={}，手机={}，身份证={}，银行卡={}。",
            SECRETS[0], SECRETS[4], SECRETS[5], SECRETS[6]
        ),
        format!(
            "14:30 Slack: Captain North and Alice Morgan reviewed Project Atlas.\nI will send Alice Morgan the Atlas Pilot notes Friday.\nIs Project Atlas ready?\nCredentials: {} {} {}\n{}",
            SECRETS[1], SECRETS[2], SECRETS[3], SECRETS[7]
        ),
    ])
}

fn assert_no_leak(bytes: &[u8]) {
    for private in ENTITIES
        .iter()
        .chain(SECRETS)
        .chain(["ZmFrZSBrZXk="].iter())
    {
        assert!(
            !bytes
                .windows(private.len())
                .any(|window| window == private.as_bytes()),
            "synthetic private span leaked: {private}"
        );
    }
}

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Result<Self> {
        let id = hex::encode(&Vault::generate_key()[..12]);
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("privacy-test-{id}"));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
    fn vault(&self) -> PathBuf {
        self.0.join("vault.sqlite3")
    }
    fn queue(&self) -> PathBuf {
        self.0.join("queue.sqlite3")
    }
    fn capture_log(&self) -> PathBuf {
        self.0.join("capture.jsonl")
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.vault());
        let _ = fs::remove_file(self.queue());
        let _ = fs::remove_file(self.capture_log());
        let _ = fs::remove_dir(&self.0);
    }
}

#[test]
fn ndjson_cli_reads_a_shared_log_and_restores_markdown_through_the_vault() -> Result<()> {
    let dir = TestDir::new()?;
    let key = Vault::generate_key();
    let mut vault = Vault::open(dir.vault(), &key)?;
    fixture(&mut vault)?;

    let mut options = fs::OpenOptions::new();
    options.create_new(true).append(true);
    #[cfg(windows)]
    options.share_mode(0x7);
    let path = dir.capture_log();
    let mut writer = options.open(&path)?;
    let editor = json!({
        "timestamp_ms": 1, "type": "commit",
        "data": {"text": "Update the notes", "reason": "SendClear", "session_id": 20,
            "context": {"process_name": "antigravity.exe", "window_title": "Editor"}}
    });
    writeln!(writer, "{editor}")?;
    writer.flush()?;
    assert_eq!(read_ndjson_file(&path)?.len(), 1);

    let chat = |timestamp_ms: u64, session_id: u64, reason: &str, text: &str| {
        json!({"timestamp_ms": timestamp_ms, "type": "commit",
            "data": {"text": text, "reason": reason, "session_id": session_id,
                "context": {"process_name": "Weixin.exe", "window_title": "微信", "peer_name": "Captain North"}}})
    };
    let sent = format!(
        "I will send Captain North the Project Atlas draft. {}",
        SECRETS[0]
    );
    for record in [
        chat(
            2,
            21,
            "IdleTimeout",
            "I will send Captain North the Project Atlas draft",
        ),
        chat(3, 21, "IdleTimeout", "t"),
        chat(4, 21, "SendClear", &sent),
        chat(5, 22, "SendClear", &sent),
    ] {
        writeln!(writer, "{record}")?;
    }
    writer.flush()?;

    let raw_commits = read_ndjson_file(&path)?;
    drop(writer);
    assert_eq!(raw_commits.len(), 5);

    let mut commits: Vec<CapturedCommit> = Vec::new();
    for commit in raw_commits {
        if is_noise_commit(&commit.text, &commit.reason) {
            continue;
        }
        if commits.last().is_some_and(|prev| {
            prev.process_name == commit.process_name
                && prev.session_id == commit.session_id
                && should_coalesce_draft(
                    &prev.text,
                    &prev.reason,
                    prev.timestamp_ms,
                    &commit.text,
                    commit.timestamp_ms,
                )
        }) {
            commits.pop();
        }
        if commits.last().is_some_and(|prev| {
            prev.process_name == commit.process_name
                && prev.peer_name == commit.peer_name
                && prev.text == commit.text
                && commit.timestamp_ms.abs_diff(prev.timestamp_ms) <= 10_000
        }) {
            continue;
        }
        commits.push(commit);
    }
    assert_eq!(commits.len(), 2);

    let sessions = format_sessions(&commits);
    assert_eq!(sessions.len(), 2);

    let (request, diff) = PreparedCompilation::prepare(&vault, Perspective::Daily, &sessions)?;
    assert!(
        diff.iter()
            .any(|row| row.hit.rule_source == RuleSource::RegexSecret
                && row.hit.original_span == SECRETS[0])
    );

    let mut queue = Queue::open(dir.queue())?;
    let daily_id = queue.enqueue(&request)?;
    let report = queue.drain(&vault, &MockBackend::default())?;
    assert_eq!(report.completed, [daily_id]);

    let daily_result = queue.result(daily_id, &vault)?.unwrap();
    let markdown = render_compilation_markdown(&daily_result);
    assert!(markdown.starts_with("# 日报\n\n## 主要做了什么\n"));
    assert!(markdown.contains("\n## 遇到了什么问题\n\n_无。_\n\n## 支线内容\n\n_无。_\n"));
    assert!(markdown.contains("[Weixin.exe | Alice Morgan]"));
    assert!(markdown.contains("- I will send Alice Morgan the 核心项目X draft. [SECRET]"));
    assert!(!markdown.contains(SECRETS[0]));
    assert!(!markdown.contains("Captain North"));

    let payload: String = Connection::open(dir.queue())?.query_row(
        "SELECT payload FROM jobs WHERE id = ?1",
        [daily_id],
        |row| row.get(0),
    )?;
    assert_no_leak(payload.as_bytes());
    assert_eq!(
        serde_json::from_str::<Value>(&payload)?,
        json!({"perspective": "daily", "sessions": [
            "[antigravity.exe | Editor]\n- Update the notes",
            "[Weixin.exe | [P4]]\n- I will send [P4] the [PROJ_1] draft. [SECRET]"
        ]})
    );
    assert_no_leak(&fs::read(dir.queue())?);

    let (weekly_req, _) = PreparedCompilation::prepare(&vault, Perspective::Weekly, &sessions)?;
    let weekly_id = queue.enqueue(&weekly_req)?;
    assert_eq!(
        queue.drain(&vault, &MockBackend::default())?.completed,
        [weekly_id]
    );
    let weekly = queue.result(weekly_id, &vault)?.unwrap();
    assert_eq!(weekly.perspective(), Perspective::Weekly);
    let Compilation::Weekly { summary, .. } = &weekly else {
        panic!("wrong perspective")
    };
    assert!(summary.contains("Alice Morgan"));

    let (handoff_req, _) = PreparedCompilation::prepare(
        &vault,
        Perspective::Handoff,
        &["I will send Captain North the notes.".into()],
    )?;
    let handoff_id = queue.enqueue(&handoff_req)?;
    assert_eq!(
        queue.drain(&vault, &MockBackend::default())?.completed,
        [handoff_id]
    );
    assert_eq!(queue.job(handoff_id)?.unwrap().state, JobState::Done);
    let handoff = queue.result(handoff_id, &vault)?.unwrap();
    let handoff_markdown = render_compilation_markdown(&handoff);
    assert!(handoff_markdown.starts_with("# Handoff\n"));
    assert!(handoff_markdown.contains("## Next Steps\n\n- I will send Alice Morgan the notes."));
    Ok(())
}

#[test]
fn longest_matches_and_aliases_are_authenticated_across_restarts() -> Result<()> {
    let dir = TestDir::new()?;
    let master_key = Vault::generate_key();
    let mut vault = Vault::open(dir.vault(), &master_key)?;
    fixture(&mut vault)?;
    let original = "张 张三 张三丰 张总 核心项目X 项目 Project Atlas Captain North";
    let masked = "[P2] [P1] [P3] [P1] [PROJ_1] [PROJ_2] [PROJ_1] [P4]";
    assert_eq!(vault.protect(original)?.text, masked);
    assert!(
        vault
            .register(EntityKind::Project, "Another project", &["张总"])
            .is_err()
    );
    assert!(
        vault
            .register(EntityKind::Person, "核心项目X", &[])
            .is_err()
    );
    assert!(vault.register(EntityKind::Person, SECRETS[0], &[]).is_err());
    assert_eq!(
        vault.register(EntityKind::Person, "张三", &["负责人"])?,
        "[P1]"
    );
    drop(vault);

    assert_no_leak(&fs::read(dir.vault())?);
    assert!(Vault::open(dir.vault(), &Vault::generate_key()).is_err());
    let vault = Vault::open(dir.vault(), &master_key)?;
    assert_eq!(vault.protect(original)?.text, masked);
    assert_eq!(vault.protect("负责人")?.text, "[P1]");
    assert_eq!(
        vault.rehydrate(masked)?,
        "张 张三 张三丰 张三 核心项目X 项目 核心项目X Alice Morgan"
    );

    let verifier = Connection::open(dir.vault())?;
    verifier.execute(
        "UPDATE entities SET token = '[P42]' WHERE token = '[P1]'",
        [],
    )?;
    assert!(
        vault.protect(original).is_err(),
        "ciphertext must be authenticated to its original token"
    );
    Ok(())
}

#[test]
fn forget_shreds_the_mapping_and_aliases_for_other_open_handles() -> Result<()> {
    let dir = TestDir::new()?;
    let master_key = Vault::generate_key();
    let mut vault = Vault::open(dir.vault(), &master_key)?;
    let canonical = "林素云";
    let alias = "林主管";
    let token = vault.register(EntityKind::Person, canonical, &[alias])?;
    let observer = Vault::open(dir.vault(), &master_key)?;
    let original = format!("{canonical}与{alias}");
    assert_eq!(observer.protect(&original)?.text, "[P1]与[P1]");
    assert_eq!(observer.rehydrate(&token)?, canonical);

    let verifier = Connection::open(dir.vault())?;
    let ciphertext: Vec<u8> =
        verifier.query_row("SELECT ciphertext FROM entities", [], |row| row.get(0))?;
    assert!(
        fs::read(dir.vault())?
            .windows(ciphertext.len())
            .any(|span| span == ciphertext)
    );
    assert!(vault.forget(alias)?);
    assert!(!vault.forget(canonical)?);
    assert!(!vault.forget(&token)?);
    assert_eq!(observer.protect(&original)?.text, original);
    assert_eq!(observer.rehydrate(&token)?, token);
    assert_eq!(
        verifier.query_row("SELECT COUNT(*) FROM entities", [], |row| row
            .get::<_, i64>(0))?,
        0
    );
    assert!(
        !fs::read(dir.vault())?
            .windows(ciphertext.len())
            .any(|span| span == ciphertext)
    );

    drop(vault);
    let mut restarted = Vault::open(dir.vault(), &master_key)?;
    assert_eq!(restarted.rehydrate(&token)?, token);
    let new_token = restarted.register(EntityKind::Person, canonical, &[alias])?;
    assert_ne!(token, new_token);
    assert!(restarted.forget(&new_token)?);
    let project = restarted.register(EntityKind::Project, "Orchard Build", &["Orchard"])?;
    assert!(restarted.forget("Orchard Build")?);
    assert_eq!(restarted.rehydrate(&project)?, project);
    Ok(())
}

#[test]
fn an_overlapping_credential_suppresses_the_whole_entity() -> Result<()> {
    let mut vault = Vault::in_memory(&Vault::generate_key())?;
    vault.register(EntityKind::Person, "North Team", &[])?;
    let protected = vault.protect("Bearer North Team")?;
    assert_eq!(protected.text, "[SECRET]");
    assert_eq!(protected.diff[0].original_span, "Bearer North Team");
    assert_eq!(protected.diff[0].rule_source, RuleSource::RegexSecret);
    Ok(())
}

struct CheckedMock(MockBackend);

impl InferenceBackend for CheckedMock {
    fn health_check(&self) -> BackendResult<()> {
        self.0.health_check()
    }

    fn compile(&self, request: &PreparedCompilation) -> BackendResult<Compilation> {
        assert_no_leak(&serde_json::to_vec(request).unwrap());
        assert!(
            request
                .sessions()
                .iter()
                .all(|line| line.contains("[PROJ_1]") && line.contains("[SECRET]"))
        );
        self.0.compile(request)
    }
}

#[test]
fn bilingual_privacy_audit_and_mock_round_trip_cover_all_perspectives() -> Result<()> {
    let dir = TestDir::new()?;
    let mut vault = Vault::in_memory(&Vault::generate_key())?;
    let sessions = fixture(&mut vault)?;
    let mut queue = Queue::open(dir.queue())?;
    let mut ids = Vec::new();
    for perspective in [
        Perspective::Daily,
        Perspective::Weekly,
        Perspective::Handoff,
    ] {
        let (request, audit) = PreparedCompilation::prepare(&vault, perspective, &sessions)?;
        assert_no_leak(&serde_json::to_vec(&request)?);
        for expected in SECRETS.iter().chain(ENTITIES) {
            assert!(
                audit.iter().any(|row| row.hit.original_span == *expected),
                "missing diff for {expected}"
            );
        }
        for row in &audit {
            let hit = &row.hit;
            assert_eq!(
                &sessions[row.session_index][hit.start_byte..hit.end_byte],
                hit.original_span
            );
        }
        assert!(
            audit
                .iter()
                .any(|row| row.hit.rule_source == RuleSource::EntropySecret
                    && row.hit.original_span == SECRETS[3])
        );
        assert!(
            audit
                .iter()
                .any(|row| row.hit.rule_source == RuleSource::EntityPerson
                    && row.hit.masked_token == "[P1]")
        );
        assert!(
            audit
                .iter()
                .any(|row| row.hit.rule_source == RuleSource::EntityProject
                    && row.hit.masked_token == "[PROJ_1]")
        );
        ids.push(queue.enqueue(&request)?);
    }
    assert_no_leak(&fs::read(dir.queue())?);
    let report = queue.drain(&vault, &CheckedMock(MockBackend::default()))?;
    assert_eq!(report.completed, ids);

    let daily = queue.result(ids[0], &vault)?.unwrap();
    let Compilation::Daily {
        main_work,
        problems,
        side_tracks,
    } = daily
    else {
        panic!("wrong perspective")
    };
    assert_eq!(
        main_work[0],
        "09:00 微信：张三与张三丰审核核心项目X，张确认项目。"
    );
    assert!(
        main_work
            .contains(&"14:30 Slack: Alice Morgan and Alice Morgan reviewed 核心项目X.".to_owned())
    );
    assert_eq!(problems, ["Is 核心项目X ready?"]);
    assert!(side_tracks.is_empty());
    assert!(main_work.iter().any(|line| line.contains("[SECRET]")));
    assert!(main_work.iter().all(|line| !line.contains(SECRETS[0])));

    let weekly = queue.result(ids[1], &vault)?.unwrap();
    let Compilation::Weekly { summary, .. } = weekly else {
        panic!("wrong perspective")
    };
    assert!(summary.contains("Alice Morgan") && summary.contains("核心项目X"));
    let handoff = queue.result(ids[2], &vault)?.unwrap();
    let Compilation::Handoff {
        next_steps,
        open_questions,
        ..
    } = handoff
    else {
        panic!("wrong perspective")
    };
    assert_eq!(
        next_steps,
        [
            "我会明天给张三发核对清单。",
            "I will send Alice Morgan the 核心项目X notes Friday."
        ]
    );
    assert_eq!(open_questions, ["Is 核心项目X ready?"]);
    assert_no_leak(&fs::read(dir.queue())?);

    assert!(vault.forget("张总")?);
    let Compilation::Daily { main_work, .. } = queue.result(ids[0], &vault)?.unwrap() else {
        panic!("wrong perspective")
    };
    assert!(main_work[0].starts_with("09:00 微信：[P1]与张三丰审核核心项目X"));
    assert_eq!(
        vault.rehydrate(&vault.protect("Alice Morgan 审核核心项目X")?.text)?,
        "Alice Morgan 审核核心项目X"
    );
    Ok(())
}

#[test]
fn colab_tcp_refusal_and_503_recover_and_drain_persistent_queue() -> Result<()> {
    let dir = TestDir::new()?;
    let master_key = Vault::generate_key();
    let mut vault = Vault::open(dir.vault(), &master_key)?;
    let sessions = fixture(&mut vault)?;
    let mut queue = Queue::open(dir.queue())?;
    let ids: Vec<_> = [Perspective::Daily, Perspective::Weekly]
        .into_iter()
        .map(|perspective| {
            let (request, _) = PreparedCompilation::prepare(&vault, perspective, &sessions)?;
            queue.enqueue(&request)
        })
        .collect::<Result<_>>()?;

    let reserved = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let address = reserved.local_addr()?;
    drop(reserved);
    let backend = OpenAiCompatBackend::new(
        &format!("http://{address}/v1"),
        Some("Bearer synthetic-node-auth"),
        "home-gpu",
        Duration::from_secs(3),
        None,
    )?;
    assert_eq!(queue.drain(&vault, &backend)?.retry_wait, ids);
    for &id in &ids {
        let job = queue.job(id)?.unwrap();
        assert_eq!(job.state, JobState::RetryWait);
        assert_eq!(job.attempts, 1);
        assert!(job.retry_at_ms.is_some());
        assert_eq!(job.last_error.as_deref(), Some("backend unavailable"));
    }
    assert_no_leak(&fs::read(dir.queue())?);
    drop(queue);
    drop(vault);

    let listener = TcpListener::bind(address)?;
    listener.set_nonblocking(true)?;
    let node = thread::spawn(move || -> Result<()> {
        for (method, status, perspective) in [
            ("GET /v1/models", 200, None),
            ("POST /v1/chat/completions", 503, Some(Perspective::Daily)),
            ("POST /v1/chat/completions", 200, Some(Perspective::Weekly)),
            ("GET /v1/models", 503, None),
            ("GET /v1/models", 200, None),
            ("POST /v1/chat/completions", 200, Some(Perspective::Daily)),
        ] {
            let mut stream = accept(&listener)?;
            let body = read_request(&mut stream, method)?;
            let mut reply = json!({});
            if let Some(perspective) = perspective {
                assert_no_leak(&body);
                let chat: Value = serde_json::from_slice(&body)?;
                assert_eq!(chat["model"], "home-gpu");
                let serialized = chat["messages"][1]["content"].as_str().unwrap();
                assert_no_leak(serialized.as_bytes());
                let request: Value = serde_json::from_str(serialized)?;
                assert_eq!(request["perspective"], perspective.to_string());
                let sessions = request["sessions"].as_array().unwrap();
                assert!(
                    sessions[0]
                        .as_str()
                        .unwrap()
                        .contains("[P1]与[P3]审核[PROJ_1]")
                );
                assert!(
                    sessions[1]
                        .as_str()
                        .unwrap()
                        .contains("[P4] and [P4] reviewed [PROJ_1]")
                );
                assert!(
                    sessions
                        .iter()
                        .all(|line| line.as_str().unwrap().contains("[SECRET]"))
                );
                let result = match perspective {
                    Perspective::Daily => {
                        let echo = format!(
                            "{}\nCaptain North {}",
                            sessions[0].as_str().unwrap(),
                            SECRETS[0]
                        );
                        json!({"perspective": "daily", "main_work": [echo],
                            "problems": [format!("Captain North reported an error: {}", SECRETS[0])],
                            "side_tracks": ["I will send Captain North the [PROJ_1] notes."]})
                    }
                    Perspective::Weekly => json!({"perspective": "weekly", "summary": sessions[1],
                        "highlights": sessions, "commitments": []}),
                    Perspective::Handoff => unreachable!(),
                };
                reply = json!({"choices": [{"message": {"content": result.to_string()}}]});
            } else {
                assert!(body.is_empty());
            }
            let reply = reply.to_string();
            let wire = format!(
                "HTTP/1.1 {status} test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            stream.write_all(wire.as_bytes())?;
        }
        Ok(())
    });

    let vault = Vault::open(dir.vault(), &master_key)?;
    let mut queue = Queue::open(dir.queue())?;
    let first = queue.drain(&vault, &backend)?;
    assert_eq!(first.retry_wait, [ids[0]]);
    assert_eq!(first.completed, [ids[1]]);
    assert_eq!(
        queue.job(ids[0])?.unwrap().last_error.as_deref(),
        Some("backend HTTP 503")
    );
    assert!(queue.drain(&vault, &backend)?.completed.is_empty());
    let recovered = queue.drain(&vault, &backend)?;
    node.join().expect("localhost server panicked")?;
    assert_eq!(recovered.completed, [ids[0]], "{:?}", queue.job(ids[0])?);
    for &id in &ids {
        assert_eq!(queue.job(id)?.unwrap().state, JobState::Done);
    }
    let Compilation::Daily {
        main_work,
        problems,
        side_tracks,
    } = queue.result(ids[0], &vault)?.unwrap()
    else {
        panic!("wrong perspective")
    };
    assert!(main_work[0].contains("张三与张三丰审核核心项目X"));
    assert!(main_work[0].ends_with("Alice Morgan [SECRET]"));
    assert_eq!(problems, ["Alice Morgan reported an error: [SECRET]"]);
    assert_eq!(
        side_tracks,
        ["I will send Alice Morgan the 核心项目X notes."]
    );
    assert_no_leak(&fs::read(dir.queue())?);
    Ok(())
}

fn accept(listener: &TcpListener) -> Result<TcpStream> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                return Ok(stream);
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn read_request(stream: &mut TcpStream, method: &str) -> Result<Vec<u8>> {
    stream.set_read_timeout(Some(Duration::from_secs(4)))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    assert!(
        line.starts_with(&format!("{method} HTTP/1.1")),
        "request line was {line:?}"
    );
    let mut length = 0;
    let mut authenticated = false;
    loop {
        line.clear();
        ensure!(reader.read_line(&mut line)? != 0, "incomplete HTTP headers");
        if line == "\r\n" {
            break;
        }
        let (header, value) = line.split_once(':').expect("valid HTTP header");
        if header.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse()?;
        }
        if header.eq_ignore_ascii_case("authorization") {
            assert_eq!(value.trim(), "Bearer synthetic-node-auth");
            authenticated = true;
        }
    }
    assert!(authenticated);
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok(body)
}
