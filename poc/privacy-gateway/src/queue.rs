use std::{
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, anyhow};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;

use crate::{
    compiler::{Compilation, PreparedCompilation},
    gateway::{BackendError, InferenceBackend},
    vault::Vault,
};

const RUNNING_LEASE_MS: i64 = 5 * 60 * 1000;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum JobState {
    Pending,
    Running,
    Done,
    RetryWait,
    Failed,
}

#[derive(Debug, Serialize)]
pub struct Job {
    pub id: i64,
    pub state: JobState,
    pub attempts: i64,
    pub retry_at_ms: Option<i64>,
    pub last_error: Option<String>,
}

#[derive(Default, Serialize)]
pub struct DrainReport {
    pub completed: Vec<i64>,
    pub retry_wait: Vec<i64>,
    pub failed: Vec<i64>,
}

pub struct Queue {
    db: Connection,
}

struct Claim {
    id: i64,
    payload: String,
    attempt: i64,
}

impl Queue {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::initialize(Connection::open(path)?)
    }

    pub fn in_memory() -> Result<Self> {
        Self::initialize(Connection::open_in_memory()?)
    }

    fn initialize(db: Connection) -> Result<Self> {
        db.busy_timeout(Duration::from_secs(5))?;
        let journal_mode: String = db.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        if !journal_mode.eq_ignore_ascii_case("delete") {
            db.pragma_update(None, "journal_mode", "DELETE")?;
        }
        db.execute_batch("PRAGMA secure_delete = ON;")?;
        let schema_ready: bool = db.query_row(
            "SELECT COUNT(*) = 2 FROM sqlite_schema
             WHERE type = 'table' AND name IN ('jobs', 'queue_health')",
            [],
            |row| row.get(0),
        )?;
        if !schema_ready {
            db.execute_batch(
                "CREATE TABLE IF NOT EXISTS jobs (
                    id INTEGER PRIMARY KEY,
                    payload TEXT NOT NULL,
                    state TEXT NOT NULL CHECK (state IN ('PENDING', 'RUNNING', 'DONE', 'RETRY_WAIT', 'FAILED')),
                    attempts INTEGER NOT NULL DEFAULT 0,
                    due_at INTEGER NOT NULL DEFAULT 0,
                    lease_until INTEGER,
                    result TEXT,
                    last_error TEXT,
                    created_at_ms INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE IF NOT EXISTS queue_health (
                    id INTEGER PRIMARY KEY CHECK (id = 1), offline INTEGER NOT NULL
                );
                INSERT OR IGNORE INTO queue_health VALUES (1, 0);",
            )?;
        }
        let has_created_at: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('jobs') WHERE name = 'created_at_ms')",
            [],
            |row| row.get(0),
        )?;
        if !has_created_at {
            db.execute(
                "ALTER TABLE jobs ADD COLUMN created_at_ms INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        Ok(Self { db })
    }

    pub fn enqueue(&self, request: &PreparedCompilation) -> Result<i64> {
        let payload = serde_json::to_string(request)?;
        let id = self.db.query_row(
            "INSERT INTO jobs (payload, state, created_at_ms) VALUES (?1, 'PENDING', ?2) RETURNING id",
            params![payload, unix_ms()],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    pub fn job(&self, id: i64) -> Result<Option<Job>> {
        let row: Option<(String, i64, i64, Option<String>)> = self
            .db
            .query_row(
                "SELECT state, attempts, due_at, last_error FROM jobs WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        row.map(|(state, attempts, due_at, last_error)| {
            let state = match state.as_str() {
                "PENDING" => JobState::Pending,
                "RUNNING" => JobState::Running,
                "DONE" => JobState::Done,
                "RETRY_WAIT" => JobState::RetryWait,
                "FAILED" => JobState::Failed,
                _ => return Err(anyhow!("unknown job state")),
            };
            Ok(Job {
                id,
                state,
                attempts,
                retry_at_ms: (state == JobState::RetryWait).then_some(due_at),
                last_error,
            })
        })
        .transpose()
    }

    pub fn result(&self, id: i64, vault: &Vault) -> Result<Option<Compilation>> {
        let stored: Option<String> = self
            .db
            .query_row(
                "SELECT result FROM jobs WHERE id = ?1 AND state = 'DONE'",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        stored
            .map(|json| {
                let mut result: Compilation = serde_json::from_str(&json)?;
                result.rehydrate(vault)?;
                Ok(result)
            })
            .transpose()
    }

    pub fn delete_job(&self, id: i64) -> Result<bool> {
        Ok(self.db.execute("DELETE FROM jobs WHERE id = ?1", [id])? != 0)
    }

    /// Discards stale retry-waiting jobs before an interactive compilation so outages do not replay N duplicate LLM runs.
    pub fn cancel_retry_wait(&self) -> Result<usize> {
        Ok(self
            .db
            .execute("DELETE FROM jobs WHERE state = 'RETRY_WAIT'", [])?)
    }

    /// Purges completed, failed, and retry-waiting jobs created at or before `cutoff_ms` (including legacy 0 timestamps).
    pub fn purge_older_than(&self, cutoff_ms: u64) -> Result<usize> {
        let Some(last) = cutoff_ms.checked_sub(1) else {
            return Ok(0);
        };
        let last = i64::try_from(last).unwrap_or(i64::MAX);
        Ok(self.db.execute(
            "DELETE FROM jobs WHERE state IN ('DONE', 'FAILED', 'RETRY_WAIT') AND created_at_ms <= ?1",
            [last],
        )?)
    }

    pub fn drain(&mut self, vault: &Vault, backend: &dyn InferenceBackend) -> Result<DrainReport> {
        self.drain_with_lease(vault, backend, RUNNING_LEASE_MS)
    }

    pub fn drain_with_lease(
        &mut self,
        vault: &Vault,
        backend: &dyn InferenceBackend,
        lease_ms: i64,
    ) -> Result<DrainReport> {
        let lease_ms = lease_ms.max(RUNNING_LEASE_MS);
        self.drain_with_clock(vault, backend, lease_ms, unix_ms)
    }

    fn drain_with_clock(
        &mut self,
        vault: &Vault,
        backend: &dyn InferenceBackend,
        lease_ms: i64,
        now: impl Fn() -> i64,
    ) -> Result<DrainReport> {
        enum Outcome {
            Done(String),
            Retryable(BackendError),
            Terminal(String),
        }

        let health = backend.health_check();
        if let Err(error) = &health
            && !error.retryable()
        {
            return Err(error.clone().into());
        }
        let cutoff = now();
        self.record_health(health.as_ref(), cutoff)?;
        let last_id: i64 =
            self.db
                .query_row("SELECT COALESCE(MAX(id), 0) FROM jobs", [], |row| {
                    row.get(0)
                })?;
        let mut report = DrainReport::default();

        while let Some(claim) = self.claim(cutoff, last_id, now(), lease_ms)? {
            let (payload, outcome) = match &health {
                Err(error) => (claim.payload.clone(), Outcome::Retryable(error.clone())),
                Ok(()) => {
                    // Use the current vault, including any aliases registered since enqueue.
                    match PreparedCompilation::load(vault, &claim.payload) {
                        Err(error) => {
                            (claim.payload.clone(), Outcome::Terminal(sanitize_error(&error)))
                        }
                        Ok(request) => {
                            let payload = serde_json::to_string(&request)?;
                            let outcome = match backend.compile(&request) {
                                Ok(mut result) if result.perspective() == request.perspective() => {
                                    result.protect(vault)?;
                                    Outcome::Done(serde_json::to_string(&result)?)
                                }
                                Ok(_) => {
                                    Outcome::Terminal(BackendError::InvalidResponse.to_string())
                                }
                                Err(error) if error.retryable() => Outcome::Retryable(error),
                                Err(error) => Outcome::Terminal(error.to_string()),
                            };
                            (payload, outcome)
                        }
                    }
                }
            };
            let (state, due_at, result, error, ids) = match outcome {
                Outcome::Done(result) => ("DONE", 0, Some(result), None, &mut report.completed),
                Outcome::Retryable(error) => {
                    self.db
                        .execute("UPDATE queue_health SET offline = 1 WHERE id = 1", [])?;
                    (
                        "RETRY_WAIT",
                        now() + backoff_ms(claim.attempt),
                        None,
                        Some(error.to_string()),
                        &mut report.retry_wait,
                    )
                }
                Outcome::Terminal(message) => {
                    ("FAILED", 0, None, Some(message), &mut report.failed)
                }
            };
            let saved = self.db.execute(
                "UPDATE jobs SET state = ?1, due_at = ?2, result = ?3, last_error = ?4,
                     payload = ?5, lease_until = NULL
                 WHERE id = ?6 AND state = 'RUNNING' AND attempts = ?7",
                params![
                    state,
                    due_at,
                    result,
                    error,
                    payload,
                    claim.id,
                    claim.attempt
                ],
            )?;
            if saved != 0 {
                ids.push(claim.id);
            }
        }
        Ok(report)
    }

    fn record_health(
        &mut self,
        health: std::result::Result<&(), &BackendError>,
        now: i64,
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        match health {
            Ok(&()) => {
                if tx.execute(
                    "UPDATE queue_health SET offline = 0 WHERE id = 1 AND offline = 1",
                    [],
                )? != 0
                {
                    tx.execute(
                        "UPDATE jobs SET due_at = ?1 WHERE state = 'RETRY_WAIT' AND due_at > ?1",
                        [now],
                    )?;
                }
            }
            Err(error) if error.retryable() => {
                tx.execute("UPDATE queue_health SET offline = 1 WHERE id = 1", [])?;
            }
            Err(_) => {}
        }
        tx.commit()?;
        Ok(())
    }

    fn claim(&self, cutoff: i64, last_id: i64, now: i64, lease_ms: i64) -> Result<Option<Claim>> {
        // One UPDATE acts as a compare-and-set across processes. Expired leases are
        // reclaimed after a crash. The attempt counter fences late completions.
        let claim = self
            .db
            .query_row(
                "UPDATE jobs SET state = 'RUNNING', attempts = attempts + 1, lease_until = ?1
             WHERE id = (
                 SELECT id FROM jobs WHERE id <= ?2 AND (
                     (state IN ('PENDING', 'RETRY_WAIT') AND due_at <= ?3)
                     OR (state = 'RUNNING' AND lease_until <= ?3)
                 ) ORDER BY id LIMIT 1
             )
             RETURNING id, payload, attempts",
                params![now.saturating_add(lease_ms), last_id, cutoff],
                |row| {
                    Ok(Claim {
                        id: row.get(0)?,
                        payload: row.get(1)?,
                        attempt: row.get(2)?,
                    })
                },
            )
            .optional()?;
        Ok(claim)
    }
}

fn sanitize_error(error: &anyhow::Error) -> String {
    crate::gateway::scrub_error_message(&error.to_string(), None)
        .unwrap_or_else(|| "invalid queued compilation payload".to_owned())
}

fn backoff_ms(attempt: i64) -> i64 {
    (1_000 << (attempt.max(1) - 1).min(9)).min(300_000)
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        compiler::Perspective,
        gateway::{BackendResult, MockBackend},
    };

    #[test]
    fn exponential_delays_and_early_recovery_after_failed_health_check() -> Result<()> {
        let vault = Vault::in_memory(&Vault::generate_key())?;
        let mut queue = Queue::in_memory()?;
        let (request, _) =
            PreparedCompilation::prepare(&vault, Perspective::Daily, &["work".into()])?;
        let id = queue.enqueue(&request)?;
        let backend = MockBackend::new(false);
        assert_eq!(queue.job(id)?.unwrap().state, JobState::Pending);
        assert_eq!(
            queue.drain_with_clock(&vault, &backend, RUNNING_LEASE_MS, || 100)?.retry_wait,
            [id]
        );
        assert_eq!(queue.job(id)?.unwrap().retry_at_ms, Some(1100));
        assert!(
            queue
                .drain_with_clock(&vault, &backend, RUNNING_LEASE_MS, || 1099)?
                .retry_wait
                .is_empty()
        );
        assert_eq!(
            queue
                .drain_with_clock(&vault, &backend, RUNNING_LEASE_MS, || 1100)?
                .retry_wait,
            [id]
        );
        assert_eq!(queue.job(id)?.unwrap().retry_at_ms, Some(3100));
        assert_eq!(
            queue
                .drain_with_clock(&vault, &backend, RUNNING_LEASE_MS, || 3100)?
                .retry_wait,
            [id]
        );
        assert_eq!(queue.job(id)?.unwrap().retry_at_ms, Some(7100));
        assert_eq!(backoff_ms(100), 300_000);
        backend.set_online(true);
        assert_eq!(
            queue.drain_with_clock(&vault, &backend, RUNNING_LEASE_MS, || 3101)?.completed,
            [id]
        );
        assert_eq!(queue.job(id)?.unwrap().state, JobState::Done);
        Ok(())
    }

    #[test]
    fn expired_running_job_is_reclaimed_and_permanent_error_is_terminal() -> Result<()> {
        struct Unauthorized;

        impl InferenceBackend for Unauthorized {
            fn health_check(&self) -> BackendResult<()> {
                Ok(())
            }
            fn compile(&self, _: &PreparedCompilation) -> BackendResult<Compilation> {
                Err(BackendError::Http(401))
            }
        }

        let vault = Vault::in_memory(&Vault::generate_key())?;
        let mut queue = Queue::in_memory()?;
        let (request, _) =
            PreparedCompilation::prepare(&vault, Perspective::Handoff, &["work".into()])?;
        let id = queue.enqueue(&request)?;
        let claim = queue.claim(200, id, 200, RUNNING_LEASE_MS)?.unwrap();
        assert_eq!(claim.attempt, 1);
        assert_eq!(queue.job(id)?.unwrap().state, JobState::Running);
        assert!(
            queue
                .drain_with_clock(&vault, &Unauthorized, RUNNING_LEASE_MS, || 201)?
                .failed
                .is_empty()
        );
        let expired = 200 + RUNNING_LEASE_MS;
        assert_eq!(
            queue
                .drain_with_clock(&vault, &Unauthorized, RUNNING_LEASE_MS, || expired)?
                .failed,
            [id]
        );
        let job = queue.job(id)?.unwrap();
        assert_eq!(job.state, JobState::Failed);
        assert_eq!(job.attempts, 2);
        assert_eq!(job.last_error.as_deref(), Some("backend HTTP 401"));
        assert!(
            queue
                .drain_with_clock(&vault, &MockBackend::default(), RUNNING_LEASE_MS, || expired + 1)?
                .completed
                .is_empty()
        );
        assert!(queue.result(id, &vault)?.is_none());
        Ok(())
    }

    #[test]
    fn backoff_guards_nonpositive_attempts() {
        assert_eq!(backoff_ms(-10), 1_000);
        assert_eq!(backoff_ms(0), 1_000);
        assert_eq!(backoff_ms(1), 1_000);
        assert_eq!(backoff_ms(2), 2_000);
    }

    #[test]
    fn corrupt_queued_payload_fails_only_that_job_and_continues_drain() -> Result<()> {
        let vault = Vault::in_memory(&Vault::generate_key())?;
        let mut queue = Queue::in_memory()?;
        queue.db.execute(
            "INSERT INTO jobs (payload, state) VALUES (?1, 'PENDING')",
            ["{not-valid-json"],
        )?;
        let bad_id = queue.db.last_insert_rowid();
        let (good_req, _) =
            PreparedCompilation::prepare(&vault, Perspective::Daily, &["valid work".into()])?;
        let good_id = queue.enqueue(&good_req)?;

        let report = queue.drain_with_clock(&vault, &MockBackend::default(), RUNNING_LEASE_MS, || 100)?;
        assert_eq!(report.failed, [bad_id]);
        assert_eq!(report.completed, [good_id]);
        let bad_job = queue.job(bad_id)?.unwrap();
        assert_eq!(bad_job.state, JobState::Failed);
        assert!(bad_job.last_error.is_some());
        assert_eq!(queue.job(good_id)?.unwrap().state, JobState::Done);
        Ok(())
    }

    #[test]
    fn non_retryable_health_check_preserves_queued_jobs_for_recovery() -> Result<()> {
        struct AuthGate(std::sync::atomic::AtomicBool);

        impl InferenceBackend for AuthGate {
            fn health_check(&self) -> BackendResult<()> {
                if self.0.load(Ordering::Relaxed) {
                    Ok(())
                } else {
                    Err(BackendError::Http(401))
                }
            }
            fn compile(&self, request: &PreparedCompilation) -> BackendResult<Compilation> {
                MockBackend::default().compile(request)
            }
        }

        use std::sync::atomic::Ordering;
        let vault = Vault::in_memory(&Vault::generate_key())?;
        let mut queue = Queue::in_memory()?;
        let (req, _) =
            PreparedCompilation::prepare(&vault, Perspective::Daily, &["work".into()])?;
        let id = queue.enqueue(&req)?;
        let gate = AuthGate(std::sync::atomic::AtomicBool::new(false));
        assert!(queue.drain_with_clock(&vault, &gate, RUNNING_LEASE_MS, || 100).is_err());
        assert_eq!(queue.job(id)?.unwrap().state, JobState::Pending);

        gate.0.store(true, Ordering::Relaxed);
        let report = queue.drain_with_clock(&vault, &gate, RUNNING_LEASE_MS, || 101)?;
        assert_eq!(report.completed, [id]);
        assert_eq!(queue.job(id)?.unwrap().state, JobState::Done);
        Ok(())
    }

    #[test]
    fn retryable_compile_error_marks_offline_for_fast_forward_recovery() -> Result<()> {
        struct FlakyCompile(std::sync::atomic::AtomicBool);

        impl InferenceBackend for FlakyCompile {
            fn health_check(&self) -> BackendResult<()> {
                Ok(())
            }
            fn compile(&self, request: &PreparedCompilation) -> BackendResult<Compilation> {
                if self.0.load(Ordering::Relaxed) {
                    MockBackend::default().compile(request)
                } else {
                    Err(BackendError::Unavailable)
                }
            }
        }

        use std::sync::atomic::Ordering;
        let vault = Vault::in_memory(&Vault::generate_key())?;
        let mut queue = Queue::in_memory()?;
        let (req, _) =
            PreparedCompilation::prepare(&vault, Perspective::Daily, &["work".into()])?;
        let id = queue.enqueue(&req)?;
        let backend = FlakyCompile(std::sync::atomic::AtomicBool::new(false));

        assert_eq!(
            queue.drain_with_clock(&vault, &backend, RUNNING_LEASE_MS, || 100)?.retry_wait,
            [id]
        );
        assert_eq!(queue.job(id)?.unwrap().retry_at_ms, Some(1100));

        backend.0.store(true, Ordering::Relaxed);
        assert_eq!(
            queue.drain_with_clock(&vault, &backend, RUNNING_LEASE_MS, || 101)?.completed,
            [id]
        );
        assert_eq!(queue.job(id)?.unwrap().state, JobState::Done);
        Ok(())
    }
}
