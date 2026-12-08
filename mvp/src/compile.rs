use std::collections::BTreeSet;

use anyhow::{Context, Result, anyhow, bail, ensure};
use typeriary_poc_privacy_gateway::{
    compiler::{Perspective, PreparedCompilation, SessionDiff},
    gateway::InferenceBackend,
    ingest::{CapturedCommit, format_sessions},
    queue::Queue,
    scrubber::RuleSource,
    vault::{EntityKind, Vault},
};
use zeroize::Zeroizing;

use crate::{
    store::{MemoryStore, StoredCompilation},
    unix_time_ms,
};

const MAX_COMPILE_SESSION_BYTES: usize = 120_000;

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
    let commits: Vec<CapturedCommit> = store
        .active_commits(None)?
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
}
