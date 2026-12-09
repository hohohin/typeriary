use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use typeriary_poc_privacy_gateway::{
    compiler::{Perspective, PreparedCompilation, SessionDiff},
    gateway::{InferenceBackend, OllamaBackend, OpenAiCompatBackend},
    ingest::{self, CapturedCommit},
    queue::Queue,
    scrubber::RuleSource,
    vault::{EntityKind, Vault},
};
use zeroize::Zeroizing;

use crate::{
    config::{BackendMode, GuiConfig},
    store::{MemoryStore, StoredCompilation, StoredFocusDwell},
    unix_time_ms,
};

const MAX_COMPILE_SESSION_BYTES: usize = 120_000;
pub const DAY_MS: u64 = 86_400_000;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompileWindow {
    #[default]
    All,
    Today,
    #[serde(rename = "last_7_days", alias = "last7_days")]
    Last7Days,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CompileRange {
    pub since_ms: Option<u64>,
    pub until_ms: Option<u64>,
}

impl CompileRange {
    pub fn all() -> Self {
        Self::default()
    }

    pub fn for_window(window: CompileWindow, now_ms: u64) -> Self {
        let since_ms = match window {
            CompileWindow::All => return Self::all(),
            CompileWindow::Today => now_ms - now_ms % DAY_MS,
            CompileWindow::Last7Days => now_ms.saturating_sub(7 * DAY_MS),
        };
        Self {
            since_ms: Some(since_ms),
            until_ms: Some(now_ms),
        }
    }

    /// Explicit endpoints override the corresponding edge of the UTC window.
    pub fn resolve(
        window: CompileWindow,
        since_ms: Option<u64>,
        until_ms: Option<u64>,
    ) -> Result<Self> {
        let defaults = Self::for_window(window, unix_time_ms());
        let range = Self {
            since_ms: since_ms.or(defaults.since_ms),
            until_ms: until_ms.or(defaults.until_ms),
        };
        ensure!(
            !matches!((range.since_ms, range.until_ms), (Some(s), Some(u)) if s > u),
            "since_ms must not exceed until_ms"
        );
        Ok(range)
    }
}

pub fn configured_backend(config: &GuiConfig) -> Result<Box<dyn InferenceBackend>> {
    let timeout = Duration::from_secs(config.timeout_secs);
    Ok(match config.mode {
        BackendMode::LocalOllama => {
            crate::ollama::parse_base_url(&config.ollama_base_url)
                .map_err(|_| anyhow!("invalid Ollama base URL"))?;
            Box::new(
                OllamaBackend::new(&config.ollama_base_url, &config.local_model, timeout)?
                    .with_prompts(config.prompts.clone()),
            )
        }
        BackendMode::CustomApi => Box::new(
            OpenAiCompatBackend::new(
                &config.api_endpoint,
                config.api_key.as_deref(),
                &config.api_model,
                timeout,
                None,
            )?
            .with_prompts(config.prompts.clone()),
        ),
    })
}

fn select_commits_within_budget(
    commits: Vec<CapturedCommit>,
    max_bytes: usize,
) -> Vec<CapturedCommit> {
    let mut selected = Vec::new();
    let mut bytes = 0;
    for commit in commits.into_iter().rev() {
        let size = commit.text.len()
            + commit.process_name.len()
            + commit.window_title.len()
            + commit.peer_name.as_deref().map_or(0, str::len)
            + 32;
        if !selected.is_empty() && bytes + size > max_bytes {
            break;
        }
        bytes += size;
        selected.push(commit);
    }
    selected.reverse();
    selected
}

pub fn compile_memories(
    store: &MemoryStore,
    vault: &mut Vault,
    queue: &mut Queue,
    backend: &dyn InferenceBackend,
    perspective: Perspective,
    register_peers: bool,
    audit: impl FnOnce(&[SessionDiff]) -> Result<()>,
) -> Result<StoredCompilation> {
    compile_memories_in_range(
        store,
        vault,
        queue,
        backend,
        perspective,
        CompileRange::all(),
        register_peers,
        audit,
    )
}

fn format_focus_dwells(dwells: &[StoredFocusDwell]) -> String {
    let mut groups = BTreeMap::new();
    for dwell in dwells {
        let app = dwell.app.as_str();
        let label = [
            dwell.peer_name.as_deref(),
            Some(dwell.window_title.as_str()),
        ]
        .into_iter()
        .flatten()
        .find(|s| !s.trim().is_empty())
        .unwrap_or(app);
        let (duration, sessions, commits) =
            groups.entry((app, label)).or_insert((0u64, 0usize, 0usize));
        *duration = duration.saturating_add(dwell.duration_ms);
        *sessions += 1;
        *commits = commits.saturating_add(dwell.commit_count);
    }
    let mut summary = String::from("[思考停留汇总]");
    for ((app, label), (duration, sessions, commits)) in groups {
        write!(
            summary,
            "\n- {app} | {label}: 停留 {}（{sessions} 次聚焦，发送 {commits} 条）",
            ingest::format_dwell_duration(duration)
        )
        .expect("writing to String");
    }
    summary
}

pub fn compile_memories_in_range(
    store: &MemoryStore,
    vault: &mut Vault,
    queue: &mut Queue,
    backend: &dyn InferenceBackend,
    perspective: Perspective,
    range: CompileRange,
    register_peers: bool,
    audit: impl FnOnce(&[SessionDiff]) -> Result<()>,
) -> Result<StoredCompilation> {
    let commits: Vec<CapturedCommit> = store
        .active_commits_in_range(range.since_ms, range.until_ms, None)?
        .into_iter()
        .map(Into::into)
        .collect();
    let commits = select_commits_within_budget(commits, MAX_COMPILE_SESSION_BYTES);
    ensure!(!commits.is_empty(), "no active memories to compile");
    let dwells = store.focus_dwells_in_range(range.since_ms, range.until_ms, None)?;
    let has_dwell_context = !dwells.is_empty() || commits.iter().any(|c| c.dwell_ms.is_some());
    let peers: BTreeSet<_> = commits
        .iter()
        .filter_map(|c| c.peer_name.as_deref())
        .chain(dwells.iter().filter_map(|d| d.peer_name.as_deref()))
        .filter(|p| !p.trim().is_empty())
        .collect();
    let mut anonymous_peers = BTreeSet::new();
    if register_peers {
        for &peer in &peers {
            let protected = vault.protect(peer)?;
            if has_dwell_context && protected.diff.iter().any(|hit| hit.rule_source.is_secret()) {
                // Adapter labels can themselves contain credentials. Never register those.
                anonymous_peers.insert(peer);
                continue;
            }
            let already_registered = protected.diff.iter().any(|hit| {
                hit.rule_source == RuleSource::EntityPerson
                    && hit.start_byte == 0
                    && hit.end_byte == peer.len()
            });
            if !already_registered {
                vault
                    .register(EntityKind::Person, peer, &[])
                    .context("register captured peer in vault")?;
            }
        }
    } else if has_dwell_context {
        anonymous_peers = peers;
    }
    let mut sessions = Zeroizing::new(ingest::format_sessions(&commits));
    if !dwells.is_empty() {
        sessions.push(format_focus_dwells(&dwells));
    }
    let mut anonymous_diff = if !anonymous_peers.is_empty() {
        ingest::mask_unregistered_peers(vault, &mut sessions, &anonymous_peers)?
    } else {
        Vec::new()
    };
    let (prepared, mut diff) = PreparedCompilation::prepare(vault, perspective, &sessions)?;
    if !anonymous_diff.is_empty() {
        diff.append(&mut anonymous_diff);
        diff.sort_by_key(|row| (row.session_index, row.hit.start_byte));
    }
    audit(&diff)?;
    let id = queue.enqueue(&prepared)?;
    queue.drain(vault, backend)?;
    let Some(report) = queue.result(id, vault)? else {
        let job = queue
            .job(id)?
            .ok_or_else(|| anyhow!("compilation job {id} is missing"))?;
        let reason = job.last_error.as_deref().unwrap_or("result is not ready");
        bail!("compilation job {id} is {:?} ({reason})", job.state);
    };
    store.save_compilation(unix_time_ms(), commits.len(), &report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(timestamp_ms: u64, text: &str) -> CapturedCommit {
        CapturedCommit {
            timestamp_ms,
            dwell_ms: None,
            text: text.into(),
            process_name: "app".into(),
            window_title: "会".into(),
            peer_name: Some("人".into()),
            origin: String::new(),
            reason: String::new(),
            session_id: 1,
        }
    }

    #[test]
    fn keeps_all_commits_in_order_when_they_fit() {
        let commits = vec![commit(1, "a"), commit(2, "b")];
        assert_eq!(select_commits_within_budget(commits.clone(), 84), commits);
    }

    #[test]
    fn keeps_only_the_newest_contiguous_commits_in_order() {
        let commits = vec![
            commit(1, "a"),
            commit(2, "older"),
            commit(3, "c"),
            commit(4, "d"),
        ];
        assert_eq!(
            select_commits_within_budget(commits.clone(), 126),
            commits[2..]
        );
    }

    #[test]
    fn keeps_the_newest_commit_even_if_it_exceeds_the_budget() {
        let latest = commit(2, "latest");
        assert_eq!(
            select_commits_within_budget(vec![commit(1, "a"), latest.clone()], 1),
            [latest]
        );
    }

    #[test]
    fn utc_windows_include_now_and_saturate_at_epoch() {
        let now = DAY_MS * 10 + 123;
        assert_eq!(
            CompileRange::for_window(CompileWindow::All, now),
            CompileRange::all()
        );
        assert_eq!(
            CompileRange::all(),
            CompileRange {
                since_ms: None,
                until_ms: None
            }
        );
        for (window, now, since) in [
            (CompileWindow::Today, now, 10 * DAY_MS),
            (CompileWindow::Today, DAY_MS, DAY_MS),
            (CompileWindow::Last7Days, now, 3 * DAY_MS + 123),
            (CompileWindow::Last7Days, 42, 0),
        ] {
            assert_eq!(
                CompileRange::for_window(window, now),
                CompileRange {
                    since_ms: Some(since),
                    until_ms: Some(now)
                }
            );
        }
    }

    #[test]
    fn compilation_queues_only_masked_in_range_dwell_totals() -> Result<()> {
        use crate::store::NewFocusDwell;
        use typeriary_poc_privacy_gateway::gateway::MockBackend;
        let dir = crate::test_support::ScratchDir::new()?;
        let mut store = MemoryStore::open(dir.path())?;
        let mut memory = commit(1000, "周报");
        memory.peer_name = None;
        store.insert_commit(&memory.into())?;
        let queue_path = dir.path().join("queue.sqlite3");
        let mut queue = Queue::open(&queue_path)?;
        let db = rusqlite::Connection::open(queue_path)?;
        let payload = || -> Result<Vec<String>> {
            let json: String = db.query_row(
                "SELECT payload FROM jobs ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )?;
            Ok(
                serde_json::from_str::<serde_json::Value>(&json)?["sessions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|s| s.as_str().unwrap().to_owned())
                    .collect(),
            )
        };
        let backend = MockBackend::default();
        let mut vault = Vault::in_memory(&Vault::generate_key())?;
        let range = CompileRange {
            since_ms: Some(1000),
            until_ms: Some(7000),
        };
        compile_memories_in_range(
            &store,
            &mut vault,
            &mut queue,
            &backend,
            Perspective::Daily,
            range,
            true,
            |_| Ok(()),
        )?;
        assert_eq!(payload()?, ["[app | 会]\n- 周报"]);
        for (end, duration, peer, title, count) in [
            (2000, 1000, Some("合成甲"), "标题一", 0),
            (4000, 2000, Some("合成甲"), "标题二", 2),
            (5000, 1000, None, "sk-testFixture01", 0),
            (6000, 1000, None, "", 0),
            (7000, 1500, Some("测试 sk-privateFixture02"), "", 1),
            (8000, 2000, Some("范围外"), "", 1),
        ] {
            store.insert_focus_dwell(&NewFocusDwell {
                started_at_ms: end - duration,
                ended_at_ms: end,
                duration_ms: duration,
                peer_name: peer.map(str::to_owned),
                app: "chat".into(),
                control_id: 1,
                window_title: title.into(),
                commit_count: count,
            })?;
        }
        for (register, label) in [(false, "[SECRET]"), (true, "[P1]")] {
            compile_memories_in_range(
                &store,
                &mut vault,
                &mut queue,
                &backend,
                Perspective::Daily,
                range,
                register,
                |diff| {
                    assert!(diff.iter().any(|d| d.session_index == 1
                        && d.hit.original_span == "合成甲"
                        && d.hit.masked_token == label));
                    Ok(())
                },
            )?;
            let sessions = payload()?;
            assert_eq!(sessions.len(), 2);
            let summary = &sessions[1];
            assert!(summary.starts_with("[思考停留汇总]\n"));
            assert!(summary.contains(&format!("- chat | {label}: 停留 3s（2 次聚焦，发送 2 条）")));
            assert!(summary.contains("- chat | [SECRET]: 停留 1s（1 次聚焦，发送 0 条）"));
            assert!(summary.contains("- chat | chat: 停留 1s（1 次聚焦，发送 0 条）"));
            assert!(summary.contains("- chat | [SECRET]: 停留 1s（1 次聚焦，发送 1 条）"));
            for private in [
                "合成甲",
                "sk-testFixture01",
                "sk-privateFixture02",
                "范围外",
                "标题",
            ] {
                assert!(!summary.contains(private));
            }
            assert_eq!(vault.list_entities()?.len(), usize::from(register));
        }
        let err = compile_memories_in_range(
            &store,
            &mut vault,
            &mut queue,
            &backend,
            Perspective::Daily,
            CompileRange {
                since_ms: Some(8000),
                until_ms: None,
            },
            true,
            |_| panic!("empty commit range reached audit"),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "no active memories to compile");
        Ok(())
    }

    #[test]
    fn only_in_range_commits_reach_registration_audit_and_report() -> Result<()> {
        use typeriary_poc_privacy_gateway::gateway::MockBackend;
        let dir = crate::test_support::ScratchDir::new()?;
        let mut store = MemoryStore::open(dir.path())?;
        for (ts, peer) in [(1, "Outside"), (2, "Inside")] {
            let mut c = commit(ts, &format!("Meet with {peer}"));
            c.peer_name = Some(peer.into());
            store.insert_commit(&c.into())?;
        }
        let mut vault = Vault::in_memory(&Vault::generate_key())?;
        let mut queue = Queue::in_memory()?;
        let backend = MockBackend::default();
        let report = compile_memories_in_range(
            &store,
            &mut vault,
            &mut queue,
            &backend,
            Perspective::Daily,
            CompileRange {
                since_ms: Some(2),
                until_ms: Some(2),
            },
            true,
            |diff| {
                assert!(diff.iter().any(|row| row.hit.original_span == "Inside"));
                Ok(())
            },
        )?;
        assert_eq!(report.commit_count, 1);
        assert!(report.report_markdown.contains("Inside"));
        assert!(!report.report_markdown.contains("Outside"));
        assert_eq!(vault.list_entities()?.len(), 1);
        assert!(
            compile_memories_in_range(
                &store,
                &mut vault,
                &mut queue,
                &backend,
                Perspective::Daily,
                CompileRange {
                    since_ms: Some(3),
                    until_ms: None
                },
                true,
                |_| panic!("unexpected audit")
            )
            .is_err()
        );
        assert_eq!(store.list_compilations(None, 10)?.len(), 1);
        Ok(())
    }
}
