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
