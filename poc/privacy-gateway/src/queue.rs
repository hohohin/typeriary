use std::{
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, anyhow, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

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
                        Err(error) => (
                            claim.payload.clone(),
                            Outcome::Terminal(sanitize_error(&error)),
                        ),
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

// ---------------------------------------------------------------------------
// QueueV2 & legacy queue quarantine (RFC-001 §8.3)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum JobStateV2 {
    Pending,
    Running,
    RetryWait,
    Cancelling,
    Cancelled,
    Done,
    Failed,
}

impl JobStateV2 {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "PENDING",
            Self::Running => "RUNNING",
            Self::RetryWait => "RETRY_WAIT",
            Self::Cancelling => "CANCELLING",
            Self::Cancelled => "CANCELLED",
            Self::Done => "DONE",
            Self::Failed => "FAILED",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "PENDING" => Ok(Self::Pending),
            "RUNNING" => Ok(Self::Running),
            "RETRY_WAIT" => Ok(Self::RetryWait),
            "CANCELLING" => Ok(Self::Cancelling),
            "CANCELLED" => Ok(Self::Cancelled),
            "DONE" => Ok(Self::Done),
            "FAILED" => Ok(Self::Failed),
            _ => Err(anyhow!("unknown queue-v2 job state: {value}")),
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Cancelled | Self::Done | Self::Failed)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct JobTarget {
    pub target_kind: String,
    pub service_identity: String,
    pub model_id: String,
    pub routing_revision: u64,
    pub auth_scope: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NewJobV2 {
    pub job_id: String,
    pub purpose: String,
    pub execution_source: String,
    pub target: JobTarget,
    pub range_start_ms: i64,
    pub range_end_ms: i64,
    pub tz_name: String,
    pub project_filter: Option<String>,
    pub perspective: String,
    pub prompt_version: String,
    pub privacy_revision: u64,
    pub source_revision: u64,
    pub source_refs_json: String,
    pub deadline_ms: i64,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct JobV2 {
    pub job_id: String,
    pub purpose: String,
    pub execution_source: String,
    pub target: JobTarget,
    pub range_start_ms: i64,
    pub range_end_ms: i64,
    pub tz_name: String,
    pub project_filter: Option<String>,
    pub perspective: String,
    pub prompt_version: String,
    pub privacy_revision: u64,
    pub source_revision: u64,
    pub source_refs_json: String,
    pub state: JobStateV2,
    pub attempts: u64,
    pub lease_generation: u64,
    pub due_at_ms: i64,
    pub lease_until_ms: Option<i64>,
    pub deadline_ms: i64,
    pub protected_intermediate_json: Option<String>,
    pub protected_result_json: Option<String>,
    pub last_error: Option<String>,
    pub created_at_ms: i64,
}

pub type ClaimedJobV2 = JobV2;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TargetHealth {
    pub target: JobTarget,
    pub offline: bool,
    pub last_error: Option<String>,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScheduledRun {
    pub id: i64,
    pub schedule_id: String,
    pub local_date: String,
    pub job_id: Option<String>,
    pub status: String,
    pub reason: Option<String>,
    pub range_start_ms: Option<i64>,
    pub range_end_ms: Option<i64>,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct LegacyQuarantineReport {
    pub existed: bool,
    pub quarantined_jobs: usize,
}

/// Quarantines a legacy `queue.sqlite3` database during upgrade to `queue-v2.sqlite3` (RFC-001 §8.3).
/// Marks unfinished `PENDING`, `RETRY_WAIT`, and `RUNNING` rows as `FAILED` and wipes `payload` to `""`.
/// Completed/failed historical rows are preserved.
pub fn quarantine_legacy_queue(
    legacy_queue_path: impl AsRef<Path>,
) -> Result<LegacyQuarantineReport> {
    let path = legacy_queue_path.as_ref();
    if !path.exists() {
        return Ok(LegacyQuarantineReport::default());
    }
    let mut db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(5))?;
    let journal_mode: String = db.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if !journal_mode.eq_ignore_ascii_case("delete") {
        db.pragma_update(None, "journal_mode", "DELETE")?;
    }
    db.execute_batch("PRAGMA secure_delete = ON;")?;
    let has_jobs_table: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'jobs')",
        [],
        |row| row.get(0),
    )?;
    if !has_jobs_table {
        return Ok(LegacyQuarantineReport {
            existed: true,
            quarantined_jobs: 0,
        });
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let quarantined_jobs = tx.execute(
        "UPDATE jobs
         SET state = 'FAILED',
             payload = '',
             due_at = 0,
             lease_until = NULL,
             last_error = 'quarantined during queue-v2 upgrade (RFC-001 §8.3)'
         WHERE state IN ('PENDING', 'RETRY_WAIT', 'RUNNING')",
        [],
    )?;
    tx.commit()?;
    Ok(LegacyQuarantineReport {
        existed: true,
        quarantined_jobs,
    })
}

pub struct QueueV2 {
    db: Connection,
}

impl QueueV2 {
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
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS jobs_v2 (
                job_id TEXT PRIMARY KEY,
                purpose TEXT NOT NULL,
                execution_source TEXT NOT NULL,
                target_kind TEXT NOT NULL,
                service_identity TEXT NOT NULL,
                model_id TEXT NOT NULL,
                routing_revision INTEGER NOT NULL,
                auth_scope TEXT NOT NULL,
                range_start_ms INTEGER NOT NULL,
                range_end_ms INTEGER NOT NULL,
                tz_name TEXT NOT NULL,
                project_filter TEXT,
                perspective TEXT NOT NULL,
                prompt_version TEXT NOT NULL,
                privacy_revision INTEGER NOT NULL,
                source_revision INTEGER NOT NULL,
                source_refs_json TEXT NOT NULL,
                state TEXT NOT NULL CHECK (state IN ('PENDING', 'RUNNING', 'RETRY_WAIT', 'CANCELLING', 'CANCELLED', 'DONE', 'FAILED')),
                attempts INTEGER NOT NULL DEFAULT 0,
                lease_generation INTEGER NOT NULL DEFAULT 0,
                due_at_ms INTEGER NOT NULL DEFAULT 0,
                lease_until_ms INTEGER,
                deadline_ms INTEGER NOT NULL,
                protected_intermediate_json TEXT,
                protected_result_json TEXT,
                last_error TEXT,
                created_at_ms INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_jobs_v2_target_state
                ON jobs_v2 (target_kind, service_identity, model_id, routing_revision, auth_scope, state, due_at_ms);

            CREATE TABLE IF NOT EXISTS queue_target_health (
                target_kind TEXT NOT NULL,
                service_identity TEXT NOT NULL,
                model_id TEXT NOT NULL,
                routing_revision INTEGER NOT NULL,
                auth_scope TEXT NOT NULL,
                offline INTEGER NOT NULL DEFAULT 0,
                last_error TEXT,
                updated_at_ms INTEGER NOT NULL,
                PRIMARY KEY (target_kind, service_identity, model_id, routing_revision, auth_scope)
            );

            CREATE TABLE IF NOT EXISTS scheduled_runs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                schedule_id TEXT NOT NULL,
                local_date TEXT NOT NULL,
                job_id TEXT,
                status TEXT NOT NULL,
                reason TEXT,
                range_start_ms INTEGER,
                range_end_ms INTEGER,
                created_at_ms INTEGER NOT NULL,
                UNIQUE(schedule_id, local_date)
            );",
        )?;
        Ok(Self { db })
    }

    pub fn enqueue(&self, job: &NewJobV2) -> Result<()> {
        ensure!(!job.job_id.trim().is_empty(), "job_id must be nonempty");
        ensure!(!job.purpose.trim().is_empty(), "purpose must be nonempty");
        ensure!(
            !job.execution_source.trim().is_empty(),
            "execution_source must be nonempty"
        );
        validate_target(&job.target)?;
        ensure!(
            job.range_end_ms >= job.range_start_ms,
            "range_end_ms must be >= range_start_ms"
        );
        ensure!(!job.tz_name.trim().is_empty(), "tz_name must be nonempty");
        ensure!(
            !job.perspective.trim().is_empty(),
            "perspective must be nonempty"
        );
        ensure!(
            !job.prompt_version.trim().is_empty(),
            "prompt_version must be nonempty"
        );
        ensure!(
            !contains_raw_secret(&job.source_refs_json),
            "source_refs_json must not contain raw credentials"
        );
        let _: serde_json::Value = serde_json::from_str(&job.source_refs_json)
            .map_err(|_| anyhow!("source_refs_json must be valid JSON"))?;
        self.db.execute(
            "INSERT INTO jobs_v2 (
                job_id, purpose, execution_source,
                target_kind, service_identity, model_id, routing_revision, auth_scope,
                range_start_ms, range_end_ms, tz_name, project_filter,
                perspective, prompt_version, privacy_revision, source_revision,
                source_refs_json, state, attempts, lease_generation,
                due_at_ms, lease_until_ms, deadline_ms,
                protected_intermediate_json, protected_result_json, last_error, created_at_ms
            ) VALUES (
                ?1, ?2, ?3,
                ?4, ?5, ?6, ?7, ?8,
                ?9, ?10, ?11, ?12,
                ?13, ?14, ?15, ?16,
                ?17, 'PENDING', 0, 0,
                0, NULL, ?18,
                NULL, NULL, NULL, ?19
            )",
            params![
                job.job_id,
                job.purpose,
                job.execution_source,
                job.target.target_kind,
                job.target.service_identity,
                job.target.model_id,
                i64::try_from(job.target.routing_revision)?,
                job.target.auth_scope,
                job.range_start_ms,
                job.range_end_ms,
                job.tz_name,
                job.project_filter,
                job.perspective,
                job.prompt_version,
                i64::try_from(job.privacy_revision)?,
                i64::try_from(job.source_revision)?,
                job.source_refs_json,
                job.deadline_ms,
                job.created_at_ms,
            ],
        )?;
        Ok(())
    }

    pub fn get(&self, job_id: &str) -> Result<Option<JobV2>> {
        self.db
            .query_row(
                "SELECT job_id, purpose, execution_source,
                        target_kind, service_identity, model_id, routing_revision, auth_scope,
                        range_start_ms, range_end_ms, tz_name, project_filter,
                        perspective, prompt_version, privacy_revision, source_revision,
                        source_refs_json, state, attempts, lease_generation,
                        due_at_ms, lease_until_ms, deadline_ms,
                        protected_intermediate_json, protected_result_json, last_error, created_at_ms
                 FROM jobs_v2 WHERE job_id = ?1",
                [job_id],
                row_to_job_v2,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Target-isolated atomic claim. Reclaims expired `RUNNING` leases before `deadline_ms`.
    /// NEVER claims or re-dispatches `CANCELLING`, `CANCELLED`, `DONE`, or `FAILED` jobs.
    pub fn claim(
        &self,
        target: &JobTarget,
        now_ms: i64,
        lease_ms: i64,
    ) -> Result<Option<ClaimedJobV2>> {
        let routing_revision = i64::try_from(target.routing_revision)?;
        let requested_until = now_ms.saturating_add(lease_ms.max(1));
        self.db
            .query_row(
                "UPDATE jobs_v2
                 SET state = 'RUNNING',
                     attempts = attempts + 1,
                     lease_generation = lease_generation + 1,
                     lease_until_ms = MIN(?1, deadline_ms)
                 WHERE job_id = (
                     SELECT job_id FROM jobs_v2
                     WHERE target_kind = ?2
                       AND service_identity = ?3
                       AND model_id = ?4
                       AND routing_revision = ?5
                       AND auth_scope = ?6
                       AND deadline_ms > ?7
                       AND (
                           (state IN ('PENDING', 'RETRY_WAIT') AND due_at_ms <= ?7)
                           OR (state = 'RUNNING' AND lease_until_ms <= ?7)
                       )
                     ORDER BY created_at_ms ASC, job_id ASC
                     LIMIT 1
                 )
                 RETURNING job_id, purpose, execution_source,
                           target_kind, service_identity, model_id, routing_revision, auth_scope,
                           range_start_ms, range_end_ms, tz_name, project_filter,
                           perspective, prompt_version, privacy_revision, source_revision,
                           source_refs_json, state, attempts, lease_generation,
                           due_at_ms, lease_until_ms, deadline_ms,
                           protected_intermediate_json, protected_result_json, last_error, created_at_ms",
                params![
                    requested_until,
                    target.target_kind,
                    target.service_identity,
                    target.model_id,
                    routing_revision,
                    target.auth_scope,
                    now_ms,
                ],
                row_to_job_v2,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Extends an active `RUNNING` lease for the matching target and generation, capped at `deadline_ms`.
    pub fn renew_lease(
        &self,
        job_id: &str,
        target: &JobTarget,
        lease_generation: u64,
        now_ms: i64,
        lease_ms: i64,
    ) -> Result<bool> {
        let routing_revision = i64::try_from(target.routing_revision)?;
        let lease_generation = i64::try_from(lease_generation)?;
        let requested_until = now_ms.saturating_add(lease_ms.max(1));
        let updated = self.db.execute(
            "UPDATE jobs_v2
             SET lease_until_ms = MIN(?1, deadline_ms)
             WHERE job_id = ?2
               AND target_kind = ?3
               AND service_identity = ?4
               AND model_id = ?5
               AND routing_revision = ?6
               AND auth_scope = ?7
               AND state = 'RUNNING'
               AND lease_generation = ?8
               AND deadline_ms > ?9
               AND lease_until_ms >= ?9",
            params![
                requested_until,
                job_id,
                target.target_kind,
                target.service_identity,
                target.model_id,
                routing_revision,
                target.auth_scope,
                lease_generation,
                now_ms,
            ],
        )?;
        Ok(updated != 0)
    }

    pub fn save_intermediate(
        &self,
        job_id: &str,
        target: &JobTarget,
        lease_generation: u64,
        protected_intermediate_json: &str,
    ) -> Result<bool> {
        let routing_revision = i64::try_from(target.routing_revision)?;
        let lease_generation = i64::try_from(lease_generation)?;
        let updated = self.db.execute(
            "UPDATE jobs_v2
             SET protected_intermediate_json = ?1
             WHERE job_id = ?2
               AND target_kind = ?3
               AND service_identity = ?4
               AND model_id = ?5
               AND routing_revision = ?6
               AND auth_scope = ?7
               AND state = 'RUNNING'
               AND lease_generation = ?8",
            params![
                protected_intermediate_json,
                job_id,
                target.target_kind,
                target.service_identity,
                target.model_id,
                routing_revision,
                target.auth_scope,
                lease_generation,
            ],
        )?;
        Ok(updated != 0)
    }

    pub fn complete(
        &self,
        job_id: &str,
        target: &JobTarget,
        lease_generation: u64,
        now_ms: i64,
        protected_result_json: &str,
    ) -> Result<bool> {
        let routing_revision = i64::try_from(target.routing_revision)?;
        let lease_generation = i64::try_from(lease_generation)?;
        let updated = self.db.execute(
            "UPDATE jobs_v2
             SET state = 'DONE',
                 protected_result_json = ?1,
                 lease_until_ms = NULL,
                 due_at_ms = 0,
                 last_error = NULL
             WHERE job_id = ?2
               AND target_kind = ?3
               AND service_identity = ?4
               AND model_id = ?5
               AND routing_revision = ?6
               AND auth_scope = ?7
               AND state = 'RUNNING'
               AND lease_generation = ?8
               AND lease_until_ms >= ?9",
            params![
                protected_result_json,
                job_id,
                target.target_kind,
                target.service_identity,
                target.model_id,
                routing_revision,
                target.auth_scope,
                lease_generation,
                now_ms,
            ],
        )?;
        Ok(updated != 0)
    }

    /// Transitions a `RUNNING` job to `RETRY_WAIT` if `due_at_ms < deadline_ms`, or `FAILED`
    /// if the retry would exceed the job deadline.
    pub fn mark_retry_wait(
        &self,
        job_id: &str,
        target: &JobTarget,
        lease_generation: u64,
        due_at_ms: i64,
        last_error: &str,
    ) -> Result<bool> {
        let routing_revision = i64::try_from(target.routing_revision)?;
        let lease_generation = i64::try_from(lease_generation)?;
        let scrubbed_error = crate::gateway::scrub_error_message(last_error, None);
        let updated = self.db.execute(
            "UPDATE jobs_v2
             SET state = CASE WHEN ?1 < deadline_ms THEN 'RETRY_WAIT' ELSE 'FAILED' END,
                 due_at_ms = CASE WHEN ?1 < deadline_ms THEN ?1 ELSE 0 END,
                 protected_intermediate_json = CASE WHEN ?1 < deadline_ms THEN protected_intermediate_json ELSE NULL END,
                 lease_until_ms = NULL,
                 last_error = ?2
             WHERE job_id = ?3
               AND target_kind = ?4
               AND service_identity = ?5
               AND model_id = ?6
               AND routing_revision = ?7
               AND auth_scope = ?8
               AND state = 'RUNNING'
               AND lease_generation = ?9",
            params![
                due_at_ms,
                scrubbed_error,
                job_id,
                target.target_kind,
                target.service_identity,
                target.model_id,
                routing_revision,
                target.auth_scope,
                lease_generation,
            ],
        )?;
        Ok(updated != 0)
    }

    pub fn mark_failed(
        &self,
        job_id: &str,
        target: &JobTarget,
        lease_generation: u64,
        last_error: &str,
    ) -> Result<bool> {
        let routing_revision = i64::try_from(target.routing_revision)?;
        let lease_generation = i64::try_from(lease_generation)?;
        let scrubbed_error = crate::gateway::scrub_error_message(last_error, None);
        let updated = self.db.execute(
            "UPDATE jobs_v2
             SET state = 'FAILED',
                 protected_intermediate_json = NULL,
                 lease_until_ms = NULL,
                 due_at_ms = 0,
                 last_error = ?1
             WHERE job_id = ?2
               AND target_kind = ?3
               AND service_identity = ?4
               AND model_id = ?5
               AND routing_revision = ?6
               AND auth_scope = ?7
               AND state = 'RUNNING'
               AND lease_generation = ?8",
            params![
                scrubbed_error,
                job_id,
                target.target_kind,
                target.service_identity,
                target.model_id,
                routing_revision,
                target.auth_scope,
                lease_generation,
            ],
        )?;
        Ok(updated != 0)
    }

    /// Idempotent cancellation request (RFC-001 §8.3 / §9.2):
    /// - Unknown ID -> `Ok(None)`
    /// - `PENDING` / `RETRY_WAIT` -> immediately `CANCELLED` (intermediate wiped)
    /// - `RUNNING` -> `CANCELLING` (will never be reclaimed or re-dispatched)
    /// - `CANCELLING` / `CANCELLED` / `DONE` / `FAILED` -> unchanged, returns current state
    pub fn request_cancel(&self, job_id: &str) -> Result<Option<JobStateV2>> {
        let state_str: Option<String> = self
            .db
            .query_row(
                "UPDATE jobs_v2
                 SET state = CASE
                         WHEN state IN ('PENDING', 'RETRY_WAIT') THEN 'CANCELLED'
                         WHEN state = 'RUNNING' THEN 'CANCELLING'
                         ELSE state
                     END,
                     protected_intermediate_json = CASE
                         WHEN state IN ('PENDING', 'RETRY_WAIT') THEN NULL
                         ELSE protected_intermediate_json
                     END,
                     protected_result_json = CASE
                         WHEN state IN ('PENDING', 'RETRY_WAIT') THEN NULL
                         ELSE protected_result_json
                     END,
                     lease_until_ms = CASE
                         WHEN state IN ('PENDING', 'RETRY_WAIT') THEN NULL
                         ELSE lease_until_ms
                     END,
                     due_at_ms = CASE
                         WHEN state IN ('PENDING', 'RETRY_WAIT') THEN 0
                         ELSE due_at_ms
                     END
                 WHERE job_id = ?1
                 RETURNING state",
                [job_id],
                |row| row.get(0),
            )
            .optional()?;
        state_str.as_deref().map(JobStateV2::parse).transpose()
    }

    /// Finalizes a cancelled job, wiping intermediate/result payloads.
    /// Does not overwrite `DONE`, `FAILED`, or already `CANCELLED` jobs.
    pub fn mark_cancelled(&self, job_id: &str, lease_generation: Option<u64>) -> Result<bool> {
        let updated = if let Some(generation) = lease_generation {
            let generation = i64::try_from(generation)?;
            self.db.execute(
                "UPDATE jobs_v2
                 SET state = 'CANCELLED',
                     protected_intermediate_json = NULL,
                     protected_result_json = NULL,
                     lease_until_ms = NULL,
                     due_at_ms = 0
                 WHERE job_id = ?1
                   AND state IN ('PENDING', 'RETRY_WAIT', 'RUNNING', 'CANCELLING')
                   AND lease_generation = ?2",
                params![job_id, generation],
            )?
        } else {
            self.db.execute(
                "UPDATE jobs_v2
                 SET state = 'CANCELLED',
                     protected_intermediate_json = NULL,
                     protected_result_json = NULL,
                     lease_until_ms = NULL,
                     due_at_ms = 0
                 WHERE job_id = ?1
                   AND state IN ('PENDING', 'RETRY_WAIT', 'RUNNING', 'CANCELLING')",
                [job_id],
            )?
        };
        Ok(updated != 0)
    }

    /// Invalidates unfinished jobs older than the given `privacy_revision` and/or `source_revision`,
    /// wiping `source_refs_json`, `protected_intermediate_json`, and `protected_result_json`.
    pub fn invalidate_by_revision(
        &self,
        min_privacy_revision: Option<u64>,
        min_source_revision: Option<u64>,
        target_filter: Option<&JobTarget>,
        reason: &str,
    ) -> Result<usize> {
        if min_privacy_revision.is_none() && min_source_revision.is_none() {
            return Ok(0);
        }
        let min_priv = min_privacy_revision.map(i64::try_from).transpose()?;
        let min_src = min_source_revision.map(i64::try_from).transpose()?;
        let scrubbed_reason = crate::gateway::scrub_error_message(reason, None)
            .unwrap_or_else(|| "invalidated by revision update".to_owned());

        let updated = if let Some(target) = target_filter {
            let routing_revision = i64::try_from(target.routing_revision)?;
            self.db.execute(
                "UPDATE jobs_v2
                 SET state = CASE WHEN state = 'CANCELLING' THEN 'CANCELLED' ELSE 'FAILED' END,
                     source_refs_json = '[]',
                     protected_intermediate_json = NULL,
                     protected_result_json = NULL,
                     lease_until_ms = NULL,
                     due_at_ms = 0,
                     last_error = ?1
                 WHERE state IN ('PENDING', 'RETRY_WAIT', 'RUNNING', 'CANCELLING')
                   AND target_kind = ?2
                   AND service_identity = ?3
                   AND model_id = ?4
                   AND routing_revision = ?5
                   AND auth_scope = ?6
                   AND (
                       (?7 IS NOT NULL AND privacy_revision < ?7)
                       OR (?8 IS NOT NULL AND source_revision < ?8)
                   )",
                params![
                    scrubbed_reason,
                    target.target_kind,
                    target.service_identity,
                    target.model_id,
                    routing_revision,
                    target.auth_scope,
                    min_priv,
                    min_src,
                ],
            )?
        } else {
            self.db.execute(
                "UPDATE jobs_v2
                 SET state = CASE WHEN state = 'CANCELLING' THEN 'CANCELLED' ELSE 'FAILED' END,
                     source_refs_json = '[]',
                     protected_intermediate_json = NULL,
                     protected_result_json = NULL,
                     lease_until_ms = NULL,
                     due_at_ms = 0,
                     last_error = ?1
                 WHERE state IN ('PENDING', 'RETRY_WAIT', 'RUNNING', 'CANCELLING')
                   AND (
                       (?2 IS NOT NULL AND privacy_revision < ?2)
                       OR (?3 IS NOT NULL AND source_revision < ?3)
                   )",
                params![scrubbed_reason, min_priv, min_src],
            )?
        };
        Ok(updated)
    }

    /// Invalidates all unfinished jobs belonging to `target` (e.g., on auth/routing revocation).
    pub fn invalidate_by_target(&self, target: &JobTarget, reason: &str) -> Result<usize> {
        let routing_revision = i64::try_from(target.routing_revision)?;
        let scrubbed_reason = crate::gateway::scrub_error_message(reason, None)
            .unwrap_or_else(|| "invalidated by target revocation".to_owned());
        let updated = self.db.execute(
            "UPDATE jobs_v2
             SET state = CASE WHEN state = 'CANCELLING' THEN 'CANCELLED' ELSE 'FAILED' END,
                 source_refs_json = '[]',
                 protected_intermediate_json = NULL,
                 protected_result_json = NULL,
                 lease_until_ms = NULL,
                 due_at_ms = 0,
                 last_error = ?1
             WHERE state IN ('PENDING', 'RETRY_WAIT', 'RUNNING', 'CANCELLING')
               AND target_kind = ?2
               AND service_identity = ?3
               AND model_id = ?4
               AND routing_revision = ?5
               AND auth_scope = ?6",
            params![
                scrubbed_reason,
                target.target_kind,
                target.service_identity,
                target.model_id,
                routing_revision,
                target.auth_scope,
            ],
        )?;
        Ok(updated)
    }

    /// Purges terminal jobs (`DONE`, `FAILED`, `CANCELLED`) created strictly before `cutoff_ms`.
    pub fn purge_older_than(&self, cutoff_ms: u64) -> Result<usize> {
        let Some(last) = cutoff_ms.checked_sub(1) else {
            return Ok(0);
        };
        let last = i64::try_from(last).unwrap_or(i64::MAX);
        Ok(self.db.execute(
            "DELETE FROM jobs_v2
             WHERE state IN ('DONE', 'FAILED', 'CANCELLED')
               AND created_at_ms <= ?1",
            [last],
        )?)
    }

    /// Updates per-target health. When transitioning from offline to online, fast-forwards only
    /// that target's `RETRY_WAIT` jobs.
    pub fn set_target_health(
        &mut self,
        target: &JobTarget,
        offline: bool,
        last_error: Option<&str>,
        now_ms: i64,
    ) -> Result<()> {
        let routing_revision = i64::try_from(target.routing_revision)?;
        let scrubbed_error =
            last_error.and_then(|err| crate::gateway::scrub_error_message(err, None));
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let prev_offline: Option<bool> = tx
            .query_row(
                "SELECT offline != 0 FROM queue_target_health
                 WHERE target_kind = ?1
                   AND service_identity = ?2
                   AND model_id = ?3
                   AND routing_revision = ?4
                   AND auth_scope = ?5",
                params![
                    target.target_kind,
                    target.service_identity,
                    target.model_id,
                    routing_revision,
                    target.auth_scope,
                ],
                |row| row.get(0),
            )
            .optional()?;
        tx.execute(
            "INSERT INTO queue_target_health (
                target_kind, service_identity, model_id, routing_revision, auth_scope,
                offline, last_error, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(target_kind, service_identity, model_id, routing_revision, auth_scope)
             DO UPDATE SET
                 offline = excluded.offline,
                 last_error = excluded.last_error,
                 updated_at_ms = excluded.updated_at_ms",
            params![
                target.target_kind,
                target.service_identity,
                target.model_id,
                routing_revision,
                target.auth_scope,
                i64::from(offline),
                scrubbed_error,
                now_ms,
            ],
        )?;
        if prev_offline == Some(true) && !offline {
            tx.execute(
                "UPDATE jobs_v2
                 SET due_at_ms = ?1
                 WHERE target_kind = ?2
                   AND service_identity = ?3
                   AND model_id = ?4
                   AND routing_revision = ?5
                   AND auth_scope = ?6
                   AND state = 'RETRY_WAIT'
                   AND due_at_ms > ?1
                   AND deadline_ms > ?1",
                params![
                    now_ms,
                    target.target_kind,
                    target.service_identity,
                    target.model_id,
                    routing_revision,
                    target.auth_scope,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn target_health(&self, target: &JobTarget) -> Result<Option<TargetHealth>> {
        let routing_revision = i64::try_from(target.routing_revision)?;
        self.db
            .query_row(
                "SELECT offline != 0, last_error, updated_at_ms
                 FROM queue_target_health
                 WHERE target_kind = ?1
                   AND service_identity = ?2
                   AND model_id = ?3
                   AND routing_revision = ?4
                   AND auth_scope = ?5",
                params![
                    target.target_kind,
                    target.service_identity,
                    target.model_id,
                    routing_revision,
                    target.auth_scope,
                ],
                |row| {
                    Ok(TargetHealth {
                        target: target.clone(),
                        offline: row.get(0)?,
                        last_error: row.get(1)?,
                        updated_at_ms: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    /// Atomically registers a scheduled daily review run keyed by `UNIQUE(schedule_id, local_date)`.
    /// Returns `Ok(true)` if inserted, or `Ok(false)` if this `(schedule_id, local_date)` already exists.
    #[allow(clippy::too_many_arguments)]
    pub fn try_register_scheduled_run(
        &self,
        schedule_id: &str,
        local_date: &str,
        job_id: Option<&str>,
        status: &str,
        reason: Option<&str>,
        range_start_ms: Option<i64>,
        range_end_ms: Option<i64>,
        now_ms: i64,
    ) -> Result<bool> {
        ensure!(
            !schedule_id.trim().is_empty(),
            "schedule_id must be nonempty"
        );
        ensure!(!local_date.trim().is_empty(), "local_date must be nonempty");
        ensure!(!status.trim().is_empty(), "status must be nonempty");
        let inserted = self.db.execute(
            "INSERT OR IGNORE INTO scheduled_runs (
                schedule_id, local_date, job_id, status, reason,
                range_start_ms, range_end_ms, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                schedule_id,
                local_date,
                job_id,
                status,
                reason,
                range_start_ms,
                range_end_ms,
                now_ms,
            ],
        )?;
        Ok(inserted != 0)
    }

    pub fn update_scheduled_run_status(
        &self,
        schedule_id: &str,
        local_date: &str,
        job_id: Option<&str>,
        status: &str,
        reason: Option<&str>,
    ) -> Result<bool> {
        let updated = self.db.execute(
            "UPDATE scheduled_runs
             SET job_id = COALESCE(?1, job_id),
                 status = ?2,
                 reason = ?3
             WHERE schedule_id = ?4 AND local_date = ?5",
            params![job_id, status, reason, schedule_id, local_date],
        )?;
        Ok(updated != 0)
    }

    pub fn scheduled_run(
        &self,
        schedule_id: &str,
        local_date: &str,
    ) -> Result<Option<ScheduledRun>> {
        self.db
            .query_row(
                "SELECT id, schedule_id, local_date, job_id, status, reason,
                        range_start_ms, range_end_ms, created_at_ms
                 FROM scheduled_runs
                 WHERE schedule_id = ?1 AND local_date = ?2",
                params![schedule_id, local_date],
                |row| {
                    Ok(ScheduledRun {
                        id: row.get(0)?,
                        schedule_id: row.get(1)?,
                        local_date: row.get(2)?,
                        job_id: row.get(3)?,
                        status: row.get(4)?,
                        reason: row.get(5)?,
                        range_start_ms: row.get(6)?,
                        range_end_ms: row.get(7)?,
                        created_at_ms: row.get(8)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }
}

fn validate_target(target: &JobTarget) -> Result<()> {
    ensure!(
        !target.target_kind.trim().is_empty(),
        "target_kind must be nonempty"
    );
    ensure!(
        !target.service_identity.trim().is_empty(),
        "service_identity must be nonempty"
    );
    ensure!(
        !target.model_id.trim().is_empty(),
        "model_id must be nonempty"
    );
    ensure!(
        !contains_raw_secret(&target.service_identity)
            && !contains_raw_secret(&target.model_id)
            && !contains_raw_secret(&target.auth_scope),
        "queue target fields must not contain raw credentials"
    );
    Ok(())
}

fn contains_raw_secret(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.contains("bearer ")
        || lower.contains("basic ")
        || lower.contains("private key")
        || lower.contains("sk-")
        || lower.contains("ghp_")
        || lower.contains("gho_")
        || lower.contains("ghu_")
        || lower.contains("ghs_")
        || lower.contains("ghr_")
        || lower.contains("xoxb-")
        || lower.contains("xoxp-")
        || value.contains("AKIA")
        || value.contains("ASIA")
}

fn row_to_job_v2(row: &rusqlite::Row<'_>) -> rusqlite::Result<JobV2> {
    let state_str: String = row.get(17)?;
    let state = JobStateV2::parse(&state_str).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(17, rusqlite::types::Type::Text, err.into())
    })?;
    let to_u64 = |idx: usize, val: i64| {
        u64::try_from(val).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(
                idx,
                rusqlite::types::Type::Integer,
                err.into(),
            )
        })
    };
    Ok(JobV2 {
        job_id: row.get(0)?,
        purpose: row.get(1)?,
        execution_source: row.get(2)?,
        target: JobTarget {
            target_kind: row.get(3)?,
            service_identity: row.get(4)?,
            model_id: row.get(5)?,
            routing_revision: to_u64(6, row.get(6)?)?,
            auth_scope: row.get(7)?,
        },
        range_start_ms: row.get(8)?,
        range_end_ms: row.get(9)?,
        tz_name: row.get(10)?,
        project_filter: row.get(11)?,
        perspective: row.get(12)?,
        prompt_version: row.get(13)?,
        privacy_revision: to_u64(14, row.get(14)?)?,
        source_revision: to_u64(15, row.get(15)?)?,
        source_refs_json: row.get(16)?,
        state,
        attempts: to_u64(18, row.get(18)?)?,
        lease_generation: to_u64(19, row.get(19)?)?,
        due_at_ms: row.get(20)?,
        lease_until_ms: row.get(21)?,
        deadline_ms: row.get(22)?,
        protected_intermediate_json: row.get(23)?,
        protected_result_json: row.get(24)?,
        last_error: row.get(25)?,
        created_at_ms: row.get(26)?,
    })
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
            queue
                .drain_with_clock(&vault, &backend, RUNNING_LEASE_MS, || 100)?
                .retry_wait,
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
            queue
                .drain_with_clock(&vault, &backend, RUNNING_LEASE_MS, || 3101)?
                .completed,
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
                .drain_with_clock(
                    &vault,
                    &MockBackend::default(),
                    RUNNING_LEASE_MS,
                    || expired + 1
                )?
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

        let report =
            queue.drain_with_clock(&vault, &MockBackend::default(), RUNNING_LEASE_MS, || 100)?;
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
        let (req, _) = PreparedCompilation::prepare(&vault, Perspective::Daily, &["work".into()])?;
        let id = queue.enqueue(&req)?;
        let gate = AuthGate(std::sync::atomic::AtomicBool::new(false));
        assert!(
            queue
                .drain_with_clock(&vault, &gate, RUNNING_LEASE_MS, || 100)
                .is_err()
        );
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
        let (req, _) = PreparedCompilation::prepare(&vault, Perspective::Daily, &["work".into()])?;
        let id = queue.enqueue(&req)?;
        let backend = FlakyCompile(std::sync::atomic::AtomicBool::new(false));

        assert_eq!(
            queue
                .drain_with_clock(&vault, &backend, RUNNING_LEASE_MS, || 100)?
                .retry_wait,
            [id]
        );
        assert_eq!(queue.job(id)?.unwrap().retry_at_ms, Some(1100));

        backend.0.store(true, Ordering::Relaxed);
        assert_eq!(
            queue
                .drain_with_clock(&vault, &backend, RUNNING_LEASE_MS, || 101)?
                .completed,
            [id]
        );
        assert_eq!(queue.job(id)?.unwrap().state, JobState::Done);
        Ok(())
    }

    fn sample_target(kind: &str, identity: &str, model: &str, rev: u64) -> JobTarget {
        JobTarget {
            target_kind: kind.into(),
            service_identity: identity.into(),
            model_id: model.into(),
            routing_revision: rev,
            auth_scope: "none".into(),
        }
    }

    fn sample_job(
        id: &str,
        target: JobTarget,
        privacy_rev: u64,
        source_rev: u64,
        created_at_ms: i64,
        deadline_ms: i64,
    ) -> NewJobV2 {
        NewJobV2 {
            job_id: id.into(),
            purpose: "compile".into(),
            execution_source: "manual_gui".into(),
            target,
            range_start_ms: 1_000,
            range_end_ms: 2_000,
            tz_name: "Asia/Shanghai".into(),
            project_filter: None,
            perspective: "daily".into(),
            prompt_version: "v1".into(),
            privacy_revision: privacy_rev,
            source_revision: source_rev,
            source_refs_json: r#"{"sessions":[1,2]}"#.into(),
            deadline_ms,
            created_at_ms,
        }
    }

    #[test]
    fn quarantine_legacy_queue_wipes_unfinished_payloads_and_keeps_history() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "typeriary-legacy-q-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("queue.sqlite3");

        let queue = Queue::open(&path)?;
        queue.db.execute(
            "INSERT INTO jobs (payload, state, due_at, lease_until) VALUES
                ('secret-pending', 'PENDING', 0, NULL),
                ('secret-retry', 'RETRY_WAIT', 500, NULL),
                ('secret-running', 'RUNNING', 0, 9999),
                ('hist-done', 'DONE', 0, NULL),
                ('hist-failed', 'FAILED', 0, NULL)",
            [],
        )?;
        drop(queue);

        let report = quarantine_legacy_queue(&path)?;
        assert_eq!(
            report,
            LegacyQuarantineReport {
                existed: true,
                quarantined_jobs: 3,
            }
        );

        let db = Connection::open(&path)?;
        let mut stmt = db.prepare("SELECT state, payload FROM jobs ORDER BY id")?;
        let rows: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(
            rows,
            vec![
                ("FAILED".into(), "".into()),
                ("FAILED".into(), "".into()),
                ("FAILED".into(), "".into()),
                ("DONE".into(), "hist-done".into()),
                ("FAILED".into(), "hist-failed".into()),
            ]
        );
        drop(stmt);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);

        let missing = quarantine_legacy_queue(dir.join("does-not-exist.sqlite3"))?;
        assert!(!missing.existed);
        assert_eq!(missing.quarantined_jobs, 0);
        Ok(())
    }

    #[test]
    fn queue_v2_enforces_target_isolation_and_secret_rejection() -> Result<()> {
        let q = QueueV2::in_memory()?;
        let local_a = sample_target("builtin_local", "http://127.0.0.1:8080", "qwen3.5-9b", 1);
        let local_b = sample_target("builtin_local", "http://127.0.0.1:8080", "qwen3.5-9b", 2);
        let remote = sample_target("remote_api", "https://api.example.com", "gpt-4o-mini", 1);

        q.enqueue(&sample_job("j1", local_a.clone(), 1, 1, 100, 10_000))?;
        q.enqueue(&sample_job("j2", remote.clone(), 1, 1, 101, 10_000))?;

        // Wrong routing_revision or different target cannot claim j1.
        assert!(q.claim(&local_b, 200, 1_000)?.is_none());

        let claimed = q.claim(&local_a, 200, 1_000)?.unwrap();
        assert_eq!(claimed.job_id, "j1");
        assert_eq!(claimed.attempts, 1);
        assert_eq!(claimed.lease_generation, 1);

        // Remote target can only claim its own job.
        let claimed_remote = q.claim(&remote, 200, 1_000)?.unwrap();
        assert_eq!(claimed_remote.job_id, "j2");

        // Reject raw credentials in target or source_refs_json.
        let mut bad = sample_job("j-bad", local_a.clone(), 1, 1, 102, 10_000);
        bad.source_refs_json = r#"{"key":"sk-live-123456"}"#.into();
        assert!(q.enqueue(&bad).is_err());

        let mut bad_target = local_a;
        bad_target.auth_scope = "Bearer secret".into();
        assert!(
            q.enqueue(&sample_job("j-bad2", bad_target, 1, 1, 102, 10_000))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn queue_v2_cancel_never_redispatches_on_lease_expiry_and_fences_completion() -> Result<()> {
        let q = QueueV2::in_memory()?;
        let target = sample_target("builtin_local", "http://127.0.0.1:8080", "qwen3.5-9b", 1);

        // Pending job cancels immediately.
        q.enqueue(&sample_job("jp", target.clone(), 1, 1, 100, 10_000))?;
        assert_eq!(q.request_cancel("jp")?, Some(JobStateV2::Cancelled));
        assert_eq!(q.request_cancel("jp")?, Some(JobStateV2::Cancelled));
        assert_eq!(q.request_cancel("unknown")?, None);

        // Running job transitions to CANCELLING and is NEVER reclaimed after lease expiry.
        q.enqueue(&sample_job("jr", target.clone(), 1, 1, 101, 10_000))?;
        let claim = q.claim(&target, 200, 500)?.unwrap();
        assert!(q.save_intermediate("jr", &target, claim.lease_generation, r#"{"part":1}"#)?);
        assert_eq!(q.request_cancel("jr")?, Some(JobStateV2::Cancelling));
        assert_eq!(q.request_cancel("jr")?, Some(JobStateV2::Cancelling));

        // Lease expires -> still must NOT be re-claimed or renewed or completed.
        assert!(q.claim(&target, 1_000, 500)?.is_none());
        assert!(!q.renew_lease("jr", &target, claim.lease_generation, 300, 500)?);
        assert!(!q.complete(
            "jr",
            &target,
            claim.lease_generation,
            300,
            r#"{"done":true}"#
        )?);

        // Wrong generation cannot finalize; matching generation wipes intermediate and cancels.
        assert!(!q.mark_cancelled("jr", Some(claim.lease_generation + 1))?);
        assert!(q.mark_cancelled("jr", Some(claim.lease_generation))?);
        let job = q.get("jr")?.unwrap();
        assert_eq!(job.state, JobStateV2::Cancelled);
        assert!(job.protected_intermediate_json.is_none());
        Ok(())
    }

    #[test]
    fn queue_v2_lease_renewal_and_retry_respect_deadline() -> Result<()> {
        let q = QueueV2::in_memory()?;
        let target = sample_target("external_local", "http://127.0.0.1:8080", "strata", 1);
        q.enqueue(&sample_job("j1", target.clone(), 1, 1, 100, 1_000))?;

        let c1 = q.claim(&target, 200, 600)?.unwrap();
        assert_eq!(c1.lease_until_ms, Some(800));
        // Renew caps at deadline_ms (1_000).
        assert!(q.renew_lease("j1", &target, c1.lease_generation, 500, 900)?);
        assert_eq!(q.get("j1")?.unwrap().lease_until_ms, Some(1_000));

        // Retry past deadline transitions straight to FAILED.
        assert!(q.mark_retry_wait("j1", &target, c1.lease_generation, 1_000, "timeout")?);
        assert_eq!(q.get("j1")?.unwrap().state, JobStateV2::Failed);
        assert!(q.claim(&target, 1_000, 500)?.is_none());
        Ok(())
    }

    #[test]
    fn queue_v2_invalidation_target_health_purge_and_scheduled_runs() -> Result<()> {
        let mut q = QueueV2::in_memory()?;
        let t1 = sample_target("builtin_local", "http://127.0.0.1:8080", "qwen3.5-9b", 1);
        let t2 = sample_target("remote_api", "https://api.example.com", "gpt-4o-mini", 1);

        // Revision invalidation wipes payloads and leaves newer jobs untouched.
        q.enqueue(&sample_job("old-priv", t1.clone(), 1, 5, 100, 10_000))?;
        q.enqueue(&sample_job("old-src", t2.clone(), 5, 1, 101, 10_000))?;
        q.enqueue(&sample_job("fresh", t1.clone(), 5, 5, 102, 10_000))?;
        let invalidated = q.invalidate_by_revision(Some(2), Some(2), None, "vault updated")?;
        assert_eq!(invalidated, 2);
        assert_eq!(q.get("old-priv")?.unwrap().source_refs_json, "[]");
        assert_eq!(q.get("old-priv")?.unwrap().state, JobStateV2::Failed);
        assert_eq!(q.get("old-src")?.unwrap().state, JobStateV2::Failed);
        assert_eq!(q.get("fresh")?.unwrap().state, JobStateV2::Pending);

        // Per-target health recovery fast-forwards only t1's retry-wait jobs.
        q.enqueue(&sample_job("t2-retry", t2.clone(), 5, 5, 103, 10_000))?;
        let c1 = q.claim(&t1, 200, 500)?.unwrap();
        let c2 = q.claim(&t2, 200, 500)?.unwrap();
        q.set_target_health(&t1, true, Some("offline sk-secret-123"), 200)?;
        q.set_target_health(&t2, true, Some("offline"), 200)?;
        assert!(
            !q.target_health(&t1)?
                .unwrap()
                .last_error
                .unwrap()
                .contains("sk-secret-123")
        );
        q.mark_retry_wait("fresh", &t1, c1.lease_generation, 9_000, "down")?;
        q.mark_retry_wait("t2-retry", &t2, c2.lease_generation, 9_000, "down")?;
        q.set_target_health(&t1, false, None, 250)?;
        assert_eq!(q.get("fresh")?.unwrap().due_at_ms, 250);
        assert_eq!(q.get("t2-retry")?.unwrap().due_at_ms, 9_000);

        // Purge removes only terminal jobs older than cutoff_ms.
        assert_eq!(q.purge_older_than(102)?, 2);
        assert!(q.get("old-priv")?.is_none());
        assert!(q.get("old-src")?.is_none());
        assert!(q.get("fresh")?.is_some());

        // scheduled_runs deduplication on UNIQUE(schedule_id, local_date).
        assert!(q.try_register_scheduled_run(
            "daily-default",
            "2026-12-24",
            Some("job-1"),
            "running",
            None,
            Some(0),
            Some(1000),
            1000,
        )?);
        assert!(!q.try_register_scheduled_run(
            "daily-default",
            "2026-12-24",
            Some("job-2"),
            "running",
            None,
            Some(0),
            Some(2000),
            2000,
        )?);
        assert!(q.try_register_scheduled_run(
            "daily-default",
            "2026-12-25",
            Some("job-3"),
            "skipped",
            Some("no records"),
            None,
            None,
            3000,
        )?);
        assert!(q.update_scheduled_run_status(
            "daily-default",
            "2026-12-24",
            None,
            "done",
            None,
        )?);
        let run = q.scheduled_run("daily-default", "2026-12-24")?.unwrap();
        assert_eq!(run.job_id.as_deref(), Some("job-1"));
        assert_eq!(run.status, "done");
        Ok(())
    }

    #[test]
    fn queue_v2_uses_delete_journal_and_secure_delete() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "typeriary-qv2-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("queue-v2.sqlite3");
        let q = QueueV2::open(&path)?;
        let mode: String =
            q.db.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
        let secure: i64 =
            q.db.pragma_query_value(None, "secure_delete", |r| r.get(0))?;
        assert!(mode.eq_ignore_ascii_case("delete"));
        assert_eq!(secure, 1);
        drop(q);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
