use std::{collections::BTreeSet, time::Duration};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use typeriary_poc_privacy_gateway::{
    compiler::{Perspective, PreparedCompilation, SessionDiff},
    gateway::{InferenceBackend, OllamaBackend, OpenAiCompatBackend},
    ingest::{CapturedCommit, format_sessions},
    queue::Queue,
    scrubber::RuleSource,
    vault::{EntityKind, Vault},
};
use zeroize::Zeroizing;

use crate::{
    config::{BackendMode, GuiConfig},
    store::{MemoryStore, StoredCompilation},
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
    if register_peers {
        let peers: BTreeSet<_> = commits
            .iter()
            .filter_map(|commit| commit.peer_name.as_deref())
            .collect();
        for peer in peers {
            let protected = vault.protect(peer)?;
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
    }
    let sessions = Zeroizing::new(format_sessions(&commits));
    let (prepared, diff) = PreparedCompilation::prepare(vault, perspective, &sessions)?;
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
