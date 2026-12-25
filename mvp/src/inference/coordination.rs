use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    inference::routing::ExecutionSource,
    keystore::atomic_write,
    net_util::{
        ProcessLiveness, acquire_named_mutex, current_process_create_time, query_process_liveness,
        scoped_object_name, unix_now_ms,
    },
};

const LEASE_FILE_NAME: &str = "compile-lease.json";
const LEASE_MUTEX_KIND: &str = "compile-lease";
const FAST_PAUSE_CACHE_TTL: Duration = Duration::from_millis(120);

struct FastPauseCacheEntry {
    checked_at: Instant,
    paused: bool,
}

fn fast_pause_cache() -> &'static Mutex<HashMap<String, FastPauseCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<String, FastPauseCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lease_cache_key(path: &Path) -> String {
    let dir = path.parent().unwrap_or(path);
    crate::net_util::normalize_data_dir_key(dir)
}

fn invalidate_fast_pause_cache_for_path(path: &Path) {
    let key = lease_cache_key(path);
    fast_pause_cache().lock().unwrap().remove(&key);
}

fn invalidate_fast_pause_cache_key(key: &str) {
    fast_pause_cache().lock().unwrap().remove(key);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompilePhase {
    Acquiring,
    Preparing,
    Running,
    Cancelling,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CompileLease {
    pub job_id: String,
    pub lease_generation: u64,
    pub source: ExecutionSource,
    pub phase: CompilePhase,
    pub owner_pid: u32,
    pub owner_create_time: u64,
    pub started_at_ms: u64,
    pub heartbeat_at_ms: u64,
    pub cancel_requested: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TranslatePauseReason {
    pub reason: String,
    pub job_id: String,
    pub lease_generation: u64,
    pub source: ExecutionSource,
    pub phase: CompilePhase,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelOutcome {
    Cancelling,
    AlreadyCancelling,
    NotFound,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct LeaseFileState {
    last_generation: u64,
    active: Option<CompileLease>,
}

/// Cross-process compile mutual exclusion and translation pause coordinator (RFC §5.1).
///
/// Uses `<data_dir>/compile-lease.json` serialized by a `(SID, normalized data_dir)` named mutex.
/// Every mutation/release is fenced by `(job_id, lease_generation)` so stale or crashed workers
/// can never clear a newer compile lease. `translate.enabled` and `resume_all` never bypass it.
#[derive(Clone, Debug)]
pub struct CompileCoordinator {
    data_dir: PathBuf,
    cache_key: String,
}

impl CompileCoordinator {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        let data_dir = data_dir.into();
        let cache_key = crate::net_util::normalize_data_dir_key(&data_dir);
        Self {
            data_dir,
            cache_key,
        }
    }

    pub fn lease_path(&self) -> PathBuf {
        self.data_dir.join(LEASE_FILE_NAME)
    }

    /// Acquires the exclusive cross-process compile lease.
    /// Automatically recovers stale leases whose owner PID exited or was reused.
    pub fn acquire(&self, job_id: &str, source: ExecutionSource) -> Result<CompileLeaseGuard> {
        let job_id = job_id.trim();
        ensure!(!job_id.is_empty(), "compile lease job_id must not be empty");
        fs::create_dir_all(&self.data_dir).context("create data directory for compile lease")?;
        let mutex_name = scoped_object_name(LEASE_MUTEX_KIND, &self.data_dir)?;
        let _guard = acquire_named_mutex(&mutex_name, 10_000)?;

        let mut state = read_lease_file(&self.lease_path())?;
        if let Some(existing) = state.active.as_ref() {
            if is_lease_alive(existing) {
                bail!(
                    "compile already in progress (job_id={}, generation={}, phase={:?})",
                    existing.job_id,
                    existing.lease_generation,
                    existing.phase
                );
            }
            // Stale lease (dead PID or PID reused with different creation time): reclaim safely.
            state.active = None;
        }

        let now_ms = unix_now_ms();
        let next_gen = state.last_generation.saturating_add(1);
        let lease = CompileLease {
            job_id: job_id.to_owned(),
            lease_generation: next_gen,
            source,
            phase: CompilePhase::Acquiring,
            owner_pid: std::process::id(),
            owner_create_time: current_process_create_time(),
            started_at_ms: now_ms,
            heartbeat_at_ms: now_ms,
            cancel_requested: false,
        };
        state.last_generation = next_gen;
        state.active = Some(lease.clone());
        write_lease_file(&self.lease_path(), &state)?;
        invalidate_fast_pause_cache_key(&self.cache_key);

        Ok(CompileLeaseGuard {
            coordinator: self.clone(),
            lease,
            released: false,
        })
    }

    /// Returns the currently active live compile lease, or `None` if empty or stale/crashed.
    pub fn current_lease(&self) -> Option<CompileLease> {
        let state = read_lease_file(&self.lease_path()).ok()?;
        let active = state.active?;
        is_lease_alive(&active).then_some(active)
    }

    /// Returns `true` while any live cross-process compile lease is active (RFC §5.1).
    /// Completely independent of `translate.enabled` or `resume_all`.
    pub fn is_translation_paused_by_compile(&self) -> bool {
        self.current_lease().is_some()
    }

    /// Fast TTL-cached (120 ms) check for UI/HUD polling paths.
    /// Invalidated immediately inside `write_lease_file`, so any in-process lease
    /// mutation propagates with zero delay; pre-flight network fencing should
    /// continue using uncached `is_translation_paused_by_compile`.
    pub fn is_translation_paused_by_compile_fast(&self) -> bool {
        {
            let cache = fast_pause_cache().lock().unwrap();
            if let Some(entry) = cache.get(&self.cache_key)
                && entry.checked_at.elapsed() < FAST_PAUSE_CACHE_TTL
            {
                return entry.paused;
            }
        }
        let paused = self.is_translation_paused_by_compile();
        fast_pause_cache().lock().unwrap().insert(
            self.cache_key.clone(),
            FastPauseCacheEntry {
                checked_at: Instant::now(),
                paused,
            },
        );
        paused
    }

    pub fn active_pause_reason(&self) -> Option<TranslatePauseReason> {
        let lease = self.current_lease()?;
        Some(TranslatePauseReason {
            reason: "compile_in_progress".into(),
            job_id: lease.job_id,
            lease_generation: lease.lease_generation,
            source: lease.source,
            phase: lease.phase,
        })
    }

    /// Checks whether translation may run right now, enforcing that user `translate.enabled`
    /// or `resume_all` can NEVER clear an active compile lease.
    pub fn can_resume_translation(
        &self,
        user_translate_enabled: bool,
        session_paused: bool,
        privacy_locked: bool,
    ) -> bool {
        user_translate_enabled
            && !session_paused
            && !privacy_locked
            && !self.is_translation_paused_by_compile()
    }

    /// Fenced phase update: returns `Ok(false)` if `(job_id, lease_generation)` does not match.
    pub fn update_phase(
        &self,
        job_id: &str,
        lease_generation: u64,
        phase: CompilePhase,
    ) -> Result<bool> {
        let mutex_name = scoped_object_name(LEASE_MUTEX_KIND, &self.data_dir)?;
        let _guard = acquire_named_mutex(&mutex_name, 10_000)?;
        let mut state = read_lease_file(&self.lease_path())?;
        let Some(active) = state.active.as_mut() else {
            return Ok(false);
        };
        if active.job_id != job_id || active.lease_generation != lease_generation {
            return Ok(false);
        }
        active.phase = phase;
        active.heartbeat_at_ms = unix_now_ms();
        write_lease_file(&self.lease_path(), &state)?;
        invalidate_fast_pause_cache_key(&self.cache_key);
        Ok(true)
    }

    /// Fenced heartbeat update.
    pub fn heartbeat(&self, job_id: &str, lease_generation: u64) -> Result<bool> {
        let mutex_name = scoped_object_name(LEASE_MUTEX_KIND, &self.data_dir)?;
        let _guard = acquire_named_mutex(&mutex_name, 10_000)?;
        let mut state = read_lease_file(&self.lease_path())?;
        let Some(active) = state.active.as_mut() else {
            return Ok(false);
        };
        if active.job_id != job_id || active.lease_generation != lease_generation {
            return Ok(false);
        }
        active.heartbeat_at_ms = unix_now_ms();
        write_lease_file(&self.lease_path(), &state)?;
        invalidate_fast_pause_cache_key(&self.cache_key);
        Ok(true)
    }

    /// Idempotent cancellation request scoped by `job_id`.
    /// Does NOT release the lease; translation remains paused until cleanup finishes (RFC §5.1).
    pub fn request_cancel(&self, job_id: &str) -> Result<CancelOutcome> {
        let mutex_name = scoped_object_name(LEASE_MUTEX_KIND, &self.data_dir)?;
        let _guard = acquire_named_mutex(&mutex_name, 10_000)?;
        let mut state = read_lease_file(&self.lease_path())?;
        let Some(active) = state.active.as_mut() else {
            return Ok(CancelOutcome::NotFound);
        };
        if !is_lease_alive(active) || active.job_id != job_id {
            return Ok(CancelOutcome::NotFound);
        }
        if active.cancel_requested && active.phase == CompilePhase::Cancelling {
            return Ok(CancelOutcome::AlreadyCancelling);
        }
        active.cancel_requested = true;
        active.phase = CompilePhase::Cancelling;
        active.heartbeat_at_ms = unix_now_ms();
        write_lease_file(&self.lease_path(), &state)?;
        invalidate_fast_pause_cache_key(&self.cache_key);
        Ok(CancelOutcome::Cancelling)
    }

    /// Fenced release: only clears the active lease if BOTH `job_id` AND `lease_generation` match.
    pub fn release(&self, job_id: &str, lease_generation: u64) -> Result<bool> {
        let mutex_name = scoped_object_name(LEASE_MUTEX_KIND, &self.data_dir)?;
        let _guard = acquire_named_mutex(&mutex_name, 10_000)?;
        let mut state = read_lease_file(&self.lease_path())?;
        let matches = state.active.as_ref().is_some_and(|active| {
            active.job_id == job_id && active.lease_generation == lease_generation
        });
        if !matches {
            return Ok(false);
        }
        state.active = None;
        write_lease_file(&self.lease_path(), &state)?;
        invalidate_fast_pause_cache_key(&self.cache_key);
        Ok(true)
    }

    /// Reclaims a crashed/dead/PID-reused lease without disturbing a live one.
    pub fn clear_stale_lease(&self) -> Result<bool> {
        let mutex_name = scoped_object_name(LEASE_MUTEX_KIND, &self.data_dir)?;
        let _guard = acquire_named_mutex(&mutex_name, 10_000)?;
        let mut state = read_lease_file(&self.lease_path())?;
        let Some(active) = state.active.as_ref() else {
            return Ok(false);
        };
        if is_lease_alive(active) {
            return Ok(false);
        }
        state.active = None;
        write_lease_file(&self.lease_path(), &state)?;
        invalidate_fast_pause_cache_key(&self.cache_key);
        Ok(true)
    }
}

/// RAII guard for an acquired compile lease. Automatically releases with `(job_id, lease_generation)` fencing on drop.
pub struct CompileLeaseGuard {
    coordinator: CompileCoordinator,
    lease: CompileLease,
    released: bool,
}

impl CompileLeaseGuard {
    pub fn job_id(&self) -> &str {
        &self.lease.job_id
    }

    pub fn lease_generation(&self) -> u64 {
        self.lease.lease_generation
    }

    pub fn lease(&self) -> &CompileLease {
        &self.lease
    }

    pub fn set_phase(&mut self, phase: CompilePhase) -> Result<bool> {
        let ok = self.coordinator.update_phase(
            &self.lease.job_id,
            self.lease.lease_generation,
            phase,
        )?;
        if ok {
            self.lease.phase = phase;
        }
        Ok(ok)
    }

    pub fn heartbeat(&self) -> Result<bool> {
        self.coordinator
            .heartbeat(&self.lease.job_id, self.lease.lease_generation)
    }

    pub fn is_cancel_requested(&self) -> bool {
        self.coordinator.current_lease().is_some_and(|cur| {
            cur.job_id == self.lease.job_id
                && cur.lease_generation == self.lease.lease_generation
                && cur.cancel_requested
        })
    }

    pub fn release(mut self) -> Result<bool> {
        self.released = true;
        self.coordinator
            .release(&self.lease.job_id, self.lease.lease_generation)
    }
}

impl Drop for CompileLeaseGuard {
    fn drop(&mut self) {
        if !self.released {
            let _ = self
                .coordinator
                .release(&self.lease.job_id, self.lease.lease_generation);
            self.released = true;
        }
    }
}

fn is_lease_alive(lease: &CompileLease) -> bool {
    match query_process_liveness(lease.owner_pid) {
        ProcessLiveness::Alive(actual_create_time) => actual_create_time == lease.owner_create_time,
        ProcessLiveness::Dead => false,
        // Fail closed when process handle cannot be queried (prevents double-execution).
        ProcessLiveness::Inaccessible => true,
    }
}

fn read_lease_file(path: &Path) -> Result<LeaseFileState> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(LeaseFileState::default()),
        Err(err) => return Err(err).context("read compile lease file"),
    };
    serde_json::from_slice(&bytes).map_err(|_| anyhow!("invalid compile lease file"))
}

fn write_lease_file(path: &Path, state: &LeaseFileState) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(state)?;
    atomic_write(path, &bytes, true).context("write compile lease file")?;
    invalidate_fast_pause_cache_for_path(path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::ScratchDir;

    #[test]
    fn exclusive_lease_pauses_translation_and_blocks_second_compile() -> Result<()> {
        let dir = ScratchDir::new()?;
        let coord = CompileCoordinator::new(dir.path());
        assert!(!coord.is_translation_paused_by_compile());
        assert!(coord.can_resume_translation(true, false, false));

        let mut guard = coord.acquire("job-1", ExecutionSource::ManualGui)?;
        assert!(coord.is_translation_paused_by_compile());
        // Even with translate.enabled=true and not session-paused or locked, resume is blocked!
        assert!(!coord.can_resume_translation(true, false, false));

        // Second concurrent compile must fail.
        assert!(coord.acquire("job-2", ExecutionSource::Cli).is_err());

        guard.set_phase(CompilePhase::Running)?;
        let reason = coord.active_pause_reason().unwrap();
        assert_eq!(reason.job_id, "job-1");
        assert_eq!(reason.phase, CompilePhase::Running);
        assert_eq!(reason.source, ExecutionSource::ManualGui);

        // Idempotent cancellation keeps lease active until worker releases!
        assert_eq!(coord.request_cancel("wrong-job")?, CancelOutcome::NotFound);
        assert_eq!(coord.request_cancel("job-1")?, CancelOutcome::Cancelling);
        assert_eq!(
            coord.request_cancel("job-1")?,
            CancelOutcome::AlreadyCancelling
        );
        assert!(guard.is_cancel_requested());
        assert!(coord.is_translation_paused_by_compile());

        // Releasing clears pause and allows resume according to user flags.
        assert!(guard.release()?);
        assert!(!coord.is_translation_paused_by_compile());
        assert!(coord.can_resume_translation(true, false, false));
        assert!(!coord.can_resume_translation(false, false, false));
        Ok(())
    }

    #[test]
    fn generation_fencing_prevents_stale_worker_from_clearing_new_lease() -> Result<()> {
        let dir = ScratchDir::new()?;
        let coord = CompileCoordinator::new(dir.path());

        let g1 = coord.acquire("job-1", ExecutionSource::Cli)?;
        let gen1 = g1.lease_generation();
        assert!(g1.release()?);

        let g2 = coord.acquire("job-2", ExecutionSource::Mcp)?;
        let gen2 = g2.lease_generation();
        assert!(gen2 > gen1);

        // Stale release/update from job-1 (even with same job_id or old generation) MUST be rejected!
        assert!(!coord.release("job-1", gen1)?);
        assert!(!coord.release("job-2", gen1)?);
        assert!(!coord.update_phase("job-2", gen1, CompilePhase::Cancelling)?);
        assert!(!coord.heartbeat("job-2", gen1)?);
        assert!(coord.is_translation_paused_by_compile());
        assert_eq!(coord.current_lease().unwrap().job_id, "job-2");

        // Drop releases g2 cleanly.
        drop(g2);
        assert!(!coord.is_translation_paused_by_compile());
        Ok(())
    }

    #[test]
    fn crash_recovery_reclaims_dead_and_pid_reused_leases() -> Result<()> {
        let dir = ScratchDir::new()?;
        let coord = CompileCoordinator::new(dir.path());

        // Simulate a crashed process using current PID with a WRONG creation time (PID reuse!).
        let fake_reused = LeaseFileState {
            last_generation: 7,
            active: Some(CompileLease {
                job_id: "crashed-job".into(),
                lease_generation: 7,
                source: ExecutionSource::ScheduledDaily,
                phase: CompilePhase::Running,
                owner_pid: std::process::id(),
                owner_create_time: current_process_create_time().wrapping_add(999_999),
                started_at_ms: 1,
                heartbeat_at_ms: 1,
                cancel_requested: false,
            }),
        };
        write_lease_file(&coord.lease_path(), &fake_reused)?;

        // Must be detected as stale immediately!
        assert!(!coord.is_translation_paused_by_compile());

        // Acquiring succeeds and bumps generation strictly above 7.
        let g = coord.acquire("fresh-job", ExecutionSource::ManualGui)?;
        assert_eq!(g.lease_generation(), 8);
        assert!(coord.is_translation_paused_by_compile());
        drop(g);

        // Simulate dead PID 0.
        let fake_dead = LeaseFileState {
            last_generation: 8,
            active: Some(CompileLease {
                job_id: "dead-job".into(),
                lease_generation: 8,
                source: ExecutionSource::Cli,
                phase: CompilePhase::Preparing,
                owner_pid: 0,
                owner_create_time: 123,
                started_at_ms: 1,
                heartbeat_at_ms: 1,
                cancel_requested: false,
            }),
        };
        write_lease_file(&coord.lease_path(), &fake_dead)?;
        assert!(coord.clear_stale_lease()?);
        assert!(!coord.is_translation_paused_by_compile());
        Ok(())
    }
}
