use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params, params_from_iter};
use serde::Serialize;
use typeriary_poc_hud_win::recall_store::{Memory, RecallStore, Status};
use typeriary_poc_privacy_gateway::{
    compiler::{Compilation, Perspective},
    ingest::{self, CapturedCommit},
    queue::Queue,
};

pub const MIN_FOCUS_DWELL_MS: u64 = 1_000;
const COMMIT_COLUMNS: &str = "id, timestamp_ms, app, window_title, peer_name, session_id, origin, reason, text, superseded_by, dwell_ms";
const COMPILATION_COLUMNS: &str =
    "id, created_at_ms, perspective, date_label, commit_count, report_json, report_markdown, edited_markdown";
const REPEAT_WINDOW_MS: i64 = 10_000;

// Use Rust's Unicode lowercase expansion for both the index and final scoring.
// FTS5's MATCH parser treats a NUL as the end of its input.
fn indexed_text(value: &str) -> String {
    value.to_lowercase().replace('\0', " ")
}

fn index_commit(
    db: &Connection,
    id: i64,
    text: &str,
    peer: Option<&str>,
    title: &str,
    app: &str,
) -> Result<()> {
    db.prepare_cached(
        "INSERT INTO commits_fts(rowid,text,peer_name,window_title,app) VALUES (?1,?2,?3,?4,?5)",
    )?
    .execute(params![
        id,
        indexed_text(text),
        peer.map(indexed_text),
        indexed_text(title),
        indexed_text(app)
    ])?;
    Ok(())
}

fn initialize_fts(db: &mut Connection) -> Result<bool> {
    let fts_exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'commits_fts')",
        [],
        |row| row.get(0),
    )?;
    if fts_exists {
        let secure_delete_enabled: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM commits_fts_config WHERE k='secure-delete' AND v=1)",
                [],
                |row| row.get(0),
            )
            .unwrap_or(false);
        // Fast index-only parity check avoids scanning every row on every GUI poll open.
        let (commit_count, commit_max): (i64, i64) = db.query_row(
            "SELECT COUNT(*), COALESCE(MAX(id), 0) FROM commits",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let (fts_count, fts_max): (i64, i64) = db.query_row(
            "SELECT COUNT(*), COALESCE(MAX(rowid), 0) FROM commits_fts",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let counts_match = commit_count == fts_count && commit_max == fts_max;
        if secure_delete_enabled && counts_match {
            return Ok(true);
        }
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    match tx.execute_batch("CREATE VIRTUAL TABLE IF NOT EXISTS commits_fts USING fts5(text,peer_name,window_title,app,tokenize='trigram')") {
        Ok(()) => {}
        Err(rusqlite::Error::SqliteFailure(_, Some(msg))) if msg == "no such module: fts5" || msg == "no such tokenizer: trigram" => return Ok(false),
        Err(error) => return Err(error.into()),
    }
    // Remove obsolete tokens from the FTS segments as well as the content table.
    tx.execute("INSERT INTO commits_fts(commits_fts,rank) SELECT 'secure-delete',1
                WHERE NOT EXISTS (SELECT 1 FROM commits_fts_config WHERE k='secure-delete' AND v=1)", [])?;
    {
        let mut stmt = tx.prepare(
            "SELECT id,text,peer_name,window_title,app FROM commits WHERE id IN
            (SELECT id FROM commits EXCEPT SELECT rowid FROM commits_fts)",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            index_commit(
                &tx,
                row.get(0)?,
                row.get_ref(1)?.as_str()?,
                row.get::<_, Option<String>>(2)?.as_deref(),
                row.get_ref(3)?.as_str()?,
                row.get_ref(4)?.as_str()?,
            )?;
        }
    }
    tx.commit()?;
    Ok(true)
}

fn unsigned_column<T: TryFrom<i64>>(row: &Row<'_>, index: usize) -> rusqlite::Result<T> {
    let value = row.get::<_, i64>(index)?;
    T::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

fn range_params(since: Option<u64>, until: Option<u64>, limit: Option<usize>) -> Option<[i64; 3]> {
    Some([
        limit.map_or(-1, |n| i64::try_from(n).unwrap_or(i64::MAX)),
        match since {
            Some(ms) => i64::try_from(ms).ok()?,
            None => i64::MIN,
        },
        i64::try_from(until.unwrap_or(u64::MAX)).unwrap_or(i64::MAX),
    ])
}

#[derive(Debug, PartialEq, Eq)]
pub struct NewCommit {
    pub timestamp_ms: u64,
    pub dwell_ms: Option<u64>,
    pub app: String,
    pub window_title: String,
    pub peer_name: Option<String>,
    pub session_id: u64,
    pub origin: String,
    pub reason: String,
    pub text: String,
}

impl From<CapturedCommit> for NewCommit {
    fn from(commit: CapturedCommit) -> Self {
        Self {
            timestamp_ms: commit.timestamp_ms,
            dwell_ms: commit.dwell_ms,
            app: commit.process_name,
            window_title: commit.window_title,
            peer_name: commit.peer_name,
            session_id: commit.session_id,
            origin: commit.origin,
            reason: commit.reason,
            text: commit.text,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct StoredCommit {
    pub id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dwell_ms: Option<u64>,
    pub timestamp_ms: u64,
    pub app: String,
    pub window_title: String,
    pub peer_name: Option<String>,
    pub session_id: u64,
    pub origin: String,
    pub reason: String,
    pub text: String,
    pub superseded_by: Option<i64>,
}

impl StoredCommit {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            timestamp_ms: unsigned_column(row, 1)?,
            app: row.get(2)?,
            window_title: row.get(3)?,
            peer_name: row.get(4)?,
            session_id: row.get::<_, i64>(5)? as u64,
            origin: row.get(6)?,
            reason: row.get(7)?,
            text: row.get(8)?,
            superseded_by: row.get(9)?,
            dwell_ms: row
                .get::<_, Option<i64>>(10)?
                .map(|v| {
                    u64::try_from(v).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(10, v))
                })
                .transpose()?,
        })
    }
}

impl From<StoredCommit> for CapturedCommit {
    fn from(commit: StoredCommit) -> Self {
        Self {
            timestamp_ms: commit.timestamp_ms,
            dwell_ms: commit.dwell_ms,
            process_name: commit.app,
            window_title: commit.window_title,
            peer_name: commit.peer_name,
            session_id: commit.session_id,
            origin: commit.origin,
            reason: commit.reason,
            text: commit.text,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum InsertOutcome {
    Noise,
    Duplicate { superseded: usize },
    Inserted { id: i64, superseded: usize },
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct ImportStats {
    pub parsed: usize,
    pub inserted: usize,
    pub duplicates: usize,
    pub superseded: usize,
    pub active_commits: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct NewFocusDwell {
    pub started_at_ms: u64,
    pub ended_at_ms: u64,
    pub duration_ms: u64,
    pub app: String,
    pub window_title: String,
    pub peer_name: Option<String>,
    pub control_id: u64,
    pub commit_count: usize,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct StoredFocusDwell {
    pub id: i64,
    pub started_at_ms: u64,
    pub ended_at_ms: u64,
    pub duration_ms: u64,
    pub app: String,
    pub window_title: String,
    pub peer_name: Option<String>,
    pub control_id: u64,
    pub commit_count: usize,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct AppBreakdown {
    pub app: String,
    pub raw_count: usize,
    pub active_count: usize,
    pub dwell_sessions: usize,
    pub total_dwell_ms: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct StoreStats {
    pub raw_commits: usize,
    pub active_commits: usize,
    pub dwell_sessions: usize,
    pub total_dwell_ms: u64,
    pub by_app: Vec<AppBreakdown>,
    pub peers: Vec<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct StoredCompilation {
    pub id: i64,
    pub created_at_ms: u64,
    pub perspective: String,
    pub date_label: String,
    pub commit_count: usize,
    pub report_json: String,
    pub report_markdown: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_markdown: Option<String>,
}

impl StoredCompilation {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            created_at_ms: unsigned_column(row, 1)?,
            perspective: row.get(2)?,
            date_label: row.get(3)?,
            commit_count: unsigned_column(row, 4)?,
            report_json: row.get(5)?,
            report_markdown: row.get(6)?,
            edited_markdown: row.get(7)?,
        })
    }
}

pub struct MemoryStore {
    data_dir: PathBuf,
    db: Connection,
    has_fts: bool,
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;

impl MemoryStore {
    pub fn open(data_dir: &Path) -> Result<Self> {
        fs::create_dir_all(data_dir)
            .with_context(|| format!("create data directory {}", data_dir.display()))?;
        let path = data_dir.join("memory.sqlite3");
        let mut db = Connection::open(&path)
            .with_context(|| format!("open memory database {}", path.display()))?;
        db.busy_timeout(Duration::from_secs(5))?;
        let journal_mode: String = db.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            db.pragma_update(None, "journal_mode", "WAL")?;
        }
        db.execute_batch(
            "PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA secure_delete = ON;
             PRAGMA journal_size_limit = 16777216;
             PRAGMA temp_store = MEMORY;",
        )?;
        let schema_ready: bool = db.query_row(
            "SELECT COUNT(*) = 14 FROM sqlite_schema
             WHERE (type = 'table' AND name IN ('commits', 'focus_dwells', 'duplicate_commits', 'compilations'))
                OR (type = 'index' AND name IN (
                    'idx_commits_session',
                    'idx_focus_dwells_time',
                    'idx_commits_repeat',
                    'idx_commits_active_time',
                    'idx_commits_superseded_by',
                    'idx_commits_app_active',
                    'idx_commits_active_peer',
                    'idx_focus_dwells_app_dur',
                    'idx_compilations_created',
                    'idx_duplicate_commits_commit_id'
                ))",
            [],
            |row| row.get(0),
        )?;
        if !schema_ready {
            db.execute_batch(
                "CREATE TABLE IF NOT EXISTS commits (
                     id INTEGER PRIMARY KEY,
                     timestamp_ms INTEGER NOT NULL,
                     app TEXT NOT NULL,
                     window_title TEXT NOT NULL,
                     peer_name TEXT,
                     session_id INTEGER NOT NULL,
                     origin TEXT NOT NULL,
                     reason TEXT NOT NULL,
                     text TEXT NOT NULL,
                     superseded_by INTEGER REFERENCES commits(id),
                     dwell_ms INTEGER,
                     UNIQUE (timestamp_ms, app, session_id, text)
                 );
                 CREATE INDEX IF NOT EXISTS idx_commits_session ON commits(app, session_id, timestamp_ms);
                 CREATE TABLE IF NOT EXISTS focus_dwells (
                     id INTEGER PRIMARY KEY,
                     started_at_ms INTEGER NOT NULL,
                     ended_at_ms INTEGER NOT NULL,
                     duration_ms INTEGER NOT NULL,
                     app TEXT NOT NULL,
                     window_title TEXT NOT NULL,
                     peer_name TEXT,
                     control_id INTEGER NOT NULL DEFAULT 0,
                     commit_count INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE INDEX IF NOT EXISTS idx_focus_dwells_time ON focus_dwells(ended_at_ms, app);
                 CREATE INDEX IF NOT EXISTS idx_commits_repeat
                     ON commits(app, peer_name, text, timestamp_ms) WHERE superseded_by IS NULL;
                 CREATE INDEX IF NOT EXISTS idx_commits_active_time
                     ON commits(timestamp_ms DESC, id DESC) WHERE superseded_by IS NULL;
                 CREATE INDEX IF NOT EXISTS idx_commits_superseded_by
                     ON commits(superseded_by) WHERE superseded_by IS NOT NULL;
                 CREATE INDEX IF NOT EXISTS idx_commits_app_active
                     ON commits(app, superseded_by);
                 CREATE INDEX IF NOT EXISTS idx_commits_active_peer
                     ON commits(peer_name) WHERE superseded_by IS NULL AND peer_name IS NOT NULL;
                 CREATE INDEX IF NOT EXISTS idx_focus_dwells_app_dur
                     ON focus_dwells(app, duration_ms);
                 CREATE TABLE IF NOT EXISTS duplicate_commits (
                     timestamp_ms INTEGER NOT NULL,
                     session_id INTEGER NOT NULL,
                     commit_id INTEGER NOT NULL REFERENCES commits(id),
                     PRIMARY KEY (timestamp_ms, session_id, commit_id)
                 );
                 CREATE INDEX IF NOT EXISTS idx_duplicate_commits_commit_id
                     ON duplicate_commits(commit_id);
                 CREATE TABLE IF NOT EXISTS compilations (
                     id INTEGER PRIMARY KEY,
                     created_at_ms INTEGER NOT NULL,
                     perspective TEXT NOT NULL,
                     date_label TEXT NOT NULL,
                     commit_count INTEGER NOT NULL,
                     report_json TEXT NOT NULL,
                     report_markdown TEXT NOT NULL,
                     edited_markdown TEXT
                 );
                 CREATE INDEX IF NOT EXISTS idx_compilations_created
                     ON compilations(created_at_ms DESC, id DESC);",
            )?;
        }
        let has_dwell_ms: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('commits') WHERE name = 'dwell_ms')",
            [],
            |row| row.get(0),
        )?;
        if !has_dwell_ms {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let has_dwell_ms: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('commits') WHERE name = 'dwell_ms')",
                [],
                |row| row.get(0),
            )?;
            if !has_dwell_ms {
                tx.execute("ALTER TABLE commits ADD COLUMN dwell_ms INTEGER", [])?;
            }
            tx.commit()?;
        }
        let has_edited_md: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('compilations') WHERE name = 'edited_markdown')",
            [],
            |row| row.get(0),
        )?;
        if !has_edited_md {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let has_edited_md: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('compilations') WHERE name = 'edited_markdown')",
                [],
                |row| row.get(0),
            )?;
            if !has_edited_md {
                tx.execute("ALTER TABLE compilations ADD COLUMN edited_markdown TEXT", [])?;
            }
            tx.commit()?;
        }
        let has_fts = initialize_fts(&mut db)?;
        Ok(Self {
            data_dir: data_dir.to_owned(),
            db,
            has_fts,
        })
    }

    pub fn insert_commit(&mut self, commit: &NewCommit) -> Result<InsertOutcome> {
        if ingest::is_noise_commit(&commit.text, &commit.reason) {
            return Ok(InsertOutcome::Noise);
        }
        let timestamp_ms = i64::try_from(commit.timestamp_ms)
            .context("commit timestamp exceeds SQLite INTEGER range")?;
        // Session IDs are opaque, so retain all 64 bits in SQLite's signed INTEGER.
        let session_id = commit.session_id as i64;
        let peer = commit
            .peer_name
            .as_deref()
            .filter(|name| !name.trim().is_empty());
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let already_seen = tx.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM commits
                     WHERE timestamp_ms = ?1 AND app = ?2 AND session_id = ?3 AND text = ?4
                 UNION ALL
                 SELECT 1 FROM duplicate_commits d JOIN commits c ON c.id = d.commit_id
                     WHERE d.timestamp_ms = ?1 AND c.app = ?2 AND d.session_id = ?3 AND c.text = ?4
             )",
            params![timestamp_ms, commit.app, session_id, commit.text],
            |row| row.get::<_, bool>(0),
        )?;
        if already_seen {
            return Ok(InsertOutcome::Duplicate { superseded: 0 });
        }

        let previous = tx
            .query_row(
                "SELECT id, timestamp_ms, text, reason FROM commits
                 WHERE app = ?1 AND session_id = ?2 AND timestamp_ms <= ?3 AND superseded_by IS NULL
                 ORDER BY timestamp_ms DESC, id DESC LIMIT 1",
                params![commit.app, session_id, timestamp_ms],
                |row| {
                    Ok((
                        row.get(0)?,
                        unsigned_column(row, 1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?;
        let previous_draft: Option<i64> = previous
            .filter(|(_, ts, text, reason)| {
                // An identical idle sample within the repeat window can keep the existing draft.
                (commit.reason != "IdleTimeout"
                    || *text != commit.text
                    || commit.timestamp_ms - ts > REPEAT_WINDOW_MS as u64)
                    && ingest::should_coalesce_draft(
                        text,
                        reason,
                        *ts,
                        &commit.text,
                        commit.timestamp_ms,
                    )
            })
            .map(|(id, ..)| id);

        let repeat = tx
            .query_row(
                "SELECT id FROM commits
                 WHERE app = ?1 AND peer_name IS ?2 AND text = ?3
                   AND timestamp_ms BETWEEN ?4 AND ?5 AND id IS NOT ?6 AND superseded_by IS NULL
                 ORDER BY timestamp_ms DESC, id DESC LIMIT 1",
                params![
                    commit.app,
                    peer,
                    commit.text,
                    timestamp_ms.saturating_sub(REPEAT_WINDOW_MS),
                    timestamp_ms.saturating_add(REPEAT_WINDOW_MS),
                    previous_draft,
                ],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        let (id, draft_already_superseded) = if let Some(id) = repeat {
            // Remember skipped identities even if the matching row is superseded later.
            tx.execute(
                "INSERT INTO duplicate_commits (timestamp_ms, session_id, commit_id) VALUES (?1, ?2, ?3)",
                params![timestamp_ms, session_id, id],
            )?;
            (id, false)
        } else {
            let following = tx
                .query_row(
                    "SELECT id, timestamp_ms, text FROM commits
                     WHERE app = ?1 AND session_id = ?2 AND timestamp_ms > ?3 AND superseded_by IS NULL
                     ORDER BY timestamp_ms, id LIMIT 1",
                    params![commit.app, session_id, timestamp_ms],
                    |row| Ok((row.get::<_, i64>(0)?, unsigned_column(row, 1)?, row.get::<_, String>(2)?)),
                )
                .optional()?;
            let superseded_by = following
                .filter(|(_, ts, text)| {
                    ingest::should_coalesce_draft(
                        &commit.text,
                        &commit.reason,
                        commit.timestamp_ms,
                        text,
                        *ts,
                    )
                })
                .map(|(id, ..)| id);
            let id = tx.query_row(
                "INSERT INTO commits (
                     timestamp_ms, app, window_title, peer_name, session_id, origin, reason, text, superseded_by, dwell_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) RETURNING id",
                params![
                    timestamp_ms, commit.app, commit.window_title, peer, session_id,
                    commit.origin, commit.reason, commit.text, superseded_by, commit.dwell_ms.map(i64::try_from).transpose()?,
                ],
                |row| row.get(0),
            )?;
            if self.has_fts {
                index_commit(
                    &tx,
                    id,
                    &commit.text,
                    peer,
                    &commit.window_title,
                    &commit.app,
                )?;
            }
            (id, superseded_by.is_some())
        };

        let mut superseded = usize::from(draft_already_superseded);
        if let Some(previous_id) = previous_draft {
            superseded += tx.execute(
                "UPDATE commits SET superseded_by = ?1 WHERE id = ?2",
                params![id, previous_id],
            )?;
        }
        tx.commit()?;
        Ok(if repeat.is_some() {
            InsertOutcome::Duplicate { superseded }
        } else {
            InsertOutcome::Inserted { id, superseded }
        })
    }

    pub fn import_ndjson(&mut self, path: &Path) -> Result<ImportStats> {
        let commits = ingest::read_ndjson_file(path)
            .with_context(|| format!("read NDJSON from {}", path.display()))?;
        let mut stats = ImportStats {
            parsed: commits.len(),
            ..ImportStats::default()
        };
        for (index, commit) in commits.into_iter().enumerate() {
            match self
                .insert_commit(&commit.into())
                .with_context(|| format!("insert parsed commit {}", index + 1))?
            {
                InsertOutcome::Noise => {}
                InsertOutcome::Duplicate { superseded } => {
                    stats.duplicates += 1;
                    stats.superseded += superseded;
                }
                InsertOutcome::Inserted { superseded, .. } => {
                    stats.inserted += 1;
                    stats.superseded += superseded;
                }
            }
        }
        stats.active_commits = self.db.query_row(
            "SELECT COUNT(*) FROM commits WHERE superseded_by IS NULL",
            [],
            |row| unsigned_column(row, 0),
        )?;
        Ok(stats)
    }

    /// Returns the most recent `limit` active entries in chronological order.
    pub fn active_commits(&self, limit: Option<usize>) -> Result<Vec<StoredCommit>> {
        self.active_commits_in_range(None, None, limit)
    }

    pub fn active_commits_in_range(
        &self,
        since_ms: Option<u64>,
        until_ms: Option<u64>,
        limit: Option<usize>,
    ) -> Result<Vec<StoredCommit>> {
        let Some(params) = range_params(since_ms, until_ms, limit) else {
            return Ok(Vec::new());
        };
        let mut statement = self.db.prepare(&format!(
            "SELECT {COMMIT_COLUMNS} FROM commits WHERE superseded_by IS NULL AND timestamp_ms BETWEEN ?2 AND ?3
             ORDER BY timestamp_ms DESC, id DESC LIMIT ?1"
        ))?;
        let mut commits = statement
            .query_map(params, StoredCommit::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        commits.reverse();
        Ok(commits)
    }

    pub fn insert_focus_dwell(&mut self, dwell: &NewFocusDwell) -> Result<Option<i64>> {
        if dwell.duration_ms < MIN_FOCUS_DWELL_MS || dwell.app.trim().is_empty() {
            return Ok(None);
        }
        let id = self.db.query_row(
            "INSERT INTO focus_dwells (started_at_ms, ended_at_ms, duration_ms, app,
             window_title, peer_name, control_id, commit_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) RETURNING id",
            params![
                i64::try_from(dwell.started_at_ms)?,
                i64::try_from(dwell.ended_at_ms)?,
                i64::try_from(dwell.duration_ms)?,
                dwell.app,
                dwell.window_title,
                dwell.peer_name,
                dwell.control_id as i64,
                i64::try_from(dwell.commit_count)?
            ],
            |row| row.get(0),
        )?;
        Ok(Some(id))
    }

    pub fn focus_dwells_in_range(
        &self,
        since_ms: Option<u64>,
        until_ms: Option<u64>,
        limit: Option<usize>,
    ) -> Result<Vec<StoredFocusDwell>> {
        let Some(params) = range_params(since_ms, until_ms, limit) else {
            return Ok(Vec::new());
        };
        let mut stmt = self.db.prepare(
            "SELECT id, started_at_ms, ended_at_ms, duration_ms, app, window_title, peer_name, control_id, commit_count
             FROM focus_dwells WHERE ended_at_ms BETWEEN ?2 AND ?3 ORDER BY ended_at_ms DESC, id DESC LIMIT ?1"
        )?;
        let mut dwells = stmt
            .query_map(params, |row| {
                Ok(StoredFocusDwell {
                    id: row.get(0)?,
                    started_at_ms: unsigned_column(row, 1)?,
                    ended_at_ms: unsigned_column(row, 2)?,
                    duration_ms: unsigned_column(row, 3)?,
                    app: row.get(4)?,
                    window_title: row.get(5)?,
                    peer_name: row.get(6)?,
                    control_id: row.get::<_, i64>(7)? as u64,
                    commit_count: unsigned_column(row, 8)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        dwells.reverse();
        Ok(dwells)
    }

    pub fn delete_commit(&mut self, id: i64) -> Result<bool> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM commits WHERE id = ?1)",
            [id],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(false);
        }
        const TO_DELETE: &str = "WITH RECURSIVE to_delete(id) AS (
            SELECT ?1
            UNION
            SELECT c.id FROM commits c JOIN to_delete d ON c.superseded_by = d.id
        ) SELECT id FROM to_delete";
        tx.execute(
            &format!("DELETE FROM duplicate_commits WHERE commit_id IN ({TO_DELETE})"),
            [id],
        )?;
        if self.has_fts {
            tx.execute(
                &format!("DELETE FROM commits_fts WHERE rowid IN ({TO_DELETE})"),
                [id],
            )?;
        }
        let deleted = tx.execute(&format!("DELETE FROM commits WHERE id IN ({TO_DELETE})"), [id])?;
        tx.commit()?;
        Ok(deleted != 0)
    }

    pub fn purge_older_than(&mut self, cutoff_ms: u64) -> Result<usize> {
        let Some(last) = cutoff_ms.checked_sub(1) else {
            return Ok(0);
        };
        let last = i64::try_from(last).unwrap_or(i64::MAX);
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM focus_dwells WHERE ended_at_ms <= ?1", [last])?;
        tx.execute("DELETE FROM compilations WHERE created_at_ms <= ?1", [last])?;
        let deleted = Self::delete_matching(&tx, self.has_fts, "timestamp_ms <= ?1", last)?;
        if self.has_fts {
            tx.execute(
                "DELETE FROM commits_fts WHERE rowid NOT IN (SELECT id FROM commits)",
                [],
            )?;
        }
        tx.commit()?;
        let queue_path = self.data_dir.join("queue.sqlite3");
        if queue_path.exists()
            && let Ok(queue) = Queue::open(&queue_path)
        {
            let _ = queue.purge_older_than(cutoff_ms);
        }
        Ok(deleted)
    }

    pub fn purge_older_than_days(&mut self, days: u64) -> Result<usize> {
        ensure!(
            (1..=3650).contains(&days),
            "older_than_days must be between 1 and 3650"
        );
        self.purge_older_than(
            crate::unix_time_ms().saturating_sub(days.saturating_mul(crate::compile::DAY_MS)),
        )
    }

    fn delete_matching(
        tx: &rusqlite::Transaction<'_>,
        has_fts: bool,
        predicate: &'static str,
        value: i64,
    ) -> Result<usize> {
        let ids = format!("SELECT id FROM commits WHERE {predicate}");
        if !tx.query_row(&format!("SELECT EXISTS({ids})"), [value], |r| {
            r.get::<_, bool>(0)
        })? {
            return Ok(0);
        }
        tx.execute(
            &format!("UPDATE commits SET superseded_by=NULL WHERE superseded_by IN ({ids})"),
            [value],
        )?;
        tx.execute(
            &format!("DELETE FROM duplicate_commits WHERE commit_id IN ({ids})"),
            [value],
        )?;
        if has_fts {
            tx.execute(
                &format!("DELETE FROM commits_fts WHERE rowid IN ({ids})"),
                [value],
            )?;
        }
        let deleted = tx.execute(&format!("DELETE FROM commits WHERE {predicate}"), [value])?;
        Ok(deleted)
    }

    pub fn stats(&self) -> Result<StoreStats> {
        let tx = self.db.unchecked_transaction()?;
        let mut by_app = BTreeMap::new();
        {
            let mut statement = tx.prepare(
                "SELECT app, COUNT(*), SUM(superseded_by IS NULL) FROM commits GROUP BY app",
            )?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let app: String = row.get(0)?;
                by_app.insert(
                    app.clone(),
                    AppBreakdown {
                        app,
                        raw_count: unsigned_column(row, 1)?,
                        active_count: unsigned_column(row, 2)?,
                        ..Default::default()
                    },
                );
            }
        }
        {
            let mut statement = tx
                .prepare("SELECT app, COUNT(*), SUM(duration_ms) FROM focus_dwells GROUP BY app")?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let entry = by_app
                    .entry(row.get(0)?)
                    .or_insert_with_key(|app| AppBreakdown {
                        app: app.clone(),
                        ..Default::default()
                    });
                entry.dwell_sessions = unsigned_column(row, 1)?;
                entry.total_dwell_ms = unsigned_column(row, 2)?;
            }
        }
        let by_app: Vec<_> = by_app.into_values().collect();
        let peers = tx
            .prepare(
                "SELECT DISTINCT peer_name FROM commits
             WHERE superseded_by IS NULL AND peer_name IS NOT NULL ORDER BY peer_name",
            )?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        tx.commit()?;
        Ok(StoreStats {
            raw_commits: by_app.iter().map(|app| app.raw_count).sum(),
            active_commits: by_app.iter().map(|app| app.active_count).sum(),
            dwell_sessions: by_app.iter().map(|app| app.dwell_sessions).sum(),
            total_dwell_ms: by_app.iter().map(|app| app.total_dwell_ms).sum(),
            by_app,
            peers,
        })
    }

    pub fn checkpoint_passive(&self) -> Result<()> {
        self.db.execute_batch("PRAGMA wal_checkpoint(PASSIVE);")?;
        Ok(())
    }

    pub fn recall(
        &self,
        query: &str,
        peer: Option<&str>,
        app: Option<&str>,
        limit: usize,
    ) -> Result<Vec<StoredCommit>> {
        Ok(self.recall_page(query, peer, app, limit, 0)?.0)
    }

    /// Bounded recall optimized for low-latency live typing context reranking.
    /// Caps SQLite candidate inspection to the most recent matching rows so
    /// keystroke background queries remain O(1) as history grows.
    pub fn recall_for_context(&self, query: &str, limit: usize) -> Result<Vec<StoredCommit>> {
        Ok(self
            .recall_bounded(query, None, None, limit, 0, Some(limit.saturating_mul(20).max(200)))?
            .0)
    }

    pub fn recall_page(
        &self,
        query: &str,
        peer: Option<&str>,
        app: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<StoredCommit>, usize)> {
        self.recall_bounded(query, peer, app, limit, offset, None)
    }

    fn recall_bounded(
        &self,
        query: &str,
        peer: Option<&str>,
        app: Option<&str>,
        limit: usize,
        offset: usize,
        max_candidates: Option<usize>,
    ) -> Result<(Vec<StoredCommit>, usize)> {
        let terms: BTreeSet<_> = query.split_whitespace().map(str::to_lowercase).collect();
        let peer = peer.map(|value| value.trim().to_lowercase());
        let app = app.map(|value| value.trim().to_lowercase());
        ensure!(
            peer.as_deref() != Some("") && app.as_deref() != Some(""),
            "recall filters must be nonempty"
        );
        ensure!(
            !terms.is_empty() || peer.is_some() || app.is_some(),
            "recall requires a query, --peer, or --app"
        );
        let mut clauses: Vec<String> = vec!["superseded_by IS NULL".into()];
        let mut bind_values: Vec<String> = Vec::new();
        let fts_terms: Vec<&String> = if self.has_fts {
            terms.iter().filter(|t| t.chars().count() >= 3).collect()
        } else {
            Vec::new()
        };
        if !fts_terms.is_empty() {
            let phrases = fts_terms
                .iter()
                .map(|t| format!("\"{}\"", t.replace('\0', " ").replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" AND ");
            bind_values.push(phrases);
            clauses.push(format!(
                "id IN (SELECT rowid FROM commits_fts WHERE commits_fts MATCH ?{})",
                bind_values.len()
            ));
        }
        // Push SQLite-safe case-insensitive filters (ASCII + caseless CJK) to avoid loading the full table.
        let sql_case_safe = |value: &str| {
            value
                .chars()
                .all(|c| c.is_ascii() || c.to_uppercase().eq(c.to_lowercase()))
        };
        if let Some(peer_filter) = peer.as_deref().filter(|v| sql_case_safe(v)) {
            bind_values.push(peer_filter.to_owned());
            clauses.push(format!("LOWER(COALESCE(peer_name, '')) = ?{}", bind_values.len()));
        }
        if let Some(app_filter) = app.as_deref().filter(|v| sql_case_safe(v)) {
            bind_values.push(app_filter.to_owned());
            clauses.push(format!("LOWER(app) = ?{}", bind_values.len()));
        }
        for term in terms.iter().filter(|t| t.chars().count() < 3 && sql_case_safe(t)) {
            bind_values.push(term.clone());
            let idx = bind_values.len();
            clauses.push(format!(
                "(INSTR(LOWER(text), ?{idx}) > 0 OR INSTR(LOWER(COALESCE(peer_name, '')), ?{idx}) > 0 OR INSTR(LOWER(window_title), ?{idx}) > 0 OR INSTR(LOWER(app), ?{idx}) > 0)"
            ));
        }
        let mut sql = format!(
            "SELECT {COMMIT_COLUMNS} FROM commits WHERE {} ORDER BY timestamp_ms DESC, id DESC",
            clauses.join(" AND ")
        );
        if let Some(cap) = max_candidates {
            sql.push_str(&format!(" LIMIT {}", cap.max(1)));
        }
        let mut stmt = self.db.prepare(&sql)?;
        let candidates = stmt
            .query_map(params_from_iter(bind_values.iter()), StoredCommit::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut matches = Vec::new();
        for commit in candidates {
            let peer_name = commit
                .peer_name
                .as_deref()
                .unwrap_or_default()
                .to_lowercase();
            let app_name = commit.app.to_lowercase();
            if peer.as_ref().is_some_and(|peer| *peer != peer_name)
                || app.as_ref().is_some_and(|app| *app != app_name)
            {
                continue;
            }
            let fields = [
                (commit.text.to_lowercase(), 4),
                (peer_name, 3),
                (commit.window_title.to_lowercase(), 2),
                (app_name, 1),
            ];
            let score = terms
                .iter()
                .map(|term| {
                    let points: usize = fields
                        .iter()
                        .filter(|(field, _)| field.contains(term))
                        .map(|(_, weight)| weight)
                        .sum();
                    (points > 0).then_some(points)
                })
                .sum::<Option<usize>>();
            if let Some(score) = score {
                matches.push((score, commit));
            }
        }
        matches.sort_unstable_by_key(|(score, commit)| {
            std::cmp::Reverse((*score, commit.timestamp_ms, commit.id))
        });
        let total = matches.len();
        let page = matches
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|(_, commit)| commit)
            .collect();
        Ok((page, total))
    }

    pub fn active_commits_page(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<StoredCommit>, usize)> {
        let total: usize = self.db.query_row(
            "SELECT COUNT(*) FROM commits WHERE superseded_by IS NULL",
            [],
            |row| unsigned_column(row, 0),
        )?;
        let mut statement = self.db.prepare(&format!(
            "SELECT {COMMIT_COLUMNS} FROM commits WHERE superseded_by IS NULL
             ORDER BY timestamp_ms DESC, id DESC LIMIT ?1 OFFSET ?2"
        ))?;
        let commits = statement
            .query_map(
                params![
                    i64::try_from(limit).unwrap_or(i64::MAX),
                    i64::try_from(offset).unwrap_or(i64::MAX)
                ],
                StoredCommit::from_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((commits, total))
    }

    pub fn search_hud_memories(&self, query: &str, limit: usize) -> Result<Vec<Memory>> {
        let query = query.trim();
        let commits = if query.is_empty() {
            let mut recent = self.active_commits(Some(limit))?;
            recent.reverse();
            recent
        } else {
            let mut peer_filter: Option<String> = None;
            let mut app_filter: Option<String> = None;
            let mut terms = Vec::new();
            for raw in query.split_whitespace() {
                if let Some((prefix, val)) = raw.split_once(':')
                    && !val.is_empty()
                {
                    if prefix.eq_ignore_ascii_case("peer") {
                        peer_filter = Some(val.to_owned());
                        continue;
                    }
                    if prefix.eq_ignore_ascii_case("app") || prefix.eq_ignore_ascii_case("tag") {
                        app_filter = Some(val.to_owned());
                        continue;
                    }
                }
                terms.push(raw);
            }
            let joined = terms.join(" ");
            if joined.is_empty() && peer_filter.is_none() && app_filter.is_none() {
                let mut recent = self.active_commits(Some(limit))?;
                recent.reverse();
                recent
            } else {
                self.recall_bounded(
                    &joined,
                    peer_filter.as_deref(),
                    app_filter.as_deref(),
                    limit,
                    0,
                    Some(limit.saturating_mul(8).max(200)),
                )?
                .0
            }
        };
        Ok(commits.into_iter().map(commit_to_hud_memory).collect())
    }

    pub fn to_hud_recall_store(&self, limit: usize) -> Result<RecallStore> {
        let memories = self
            .active_commits(Some(limit))?
            .into_iter()
            .rev()
            .map(commit_to_hud_memory)
            .collect();
        Ok(RecallStore::from_memories(memories))
    }

    pub fn update_compilation_edited_markdown(
        &self,
        id: i64,
        edited_markdown: Option<&str>,
    ) -> Result<Option<StoredCompilation>> {
        let updated = self
            .db
            .query_row(
                &format!(
                    "UPDATE compilations SET edited_markdown = ?2 WHERE id = ?1 RETURNING {COMPILATION_COLUMNS}"
                ),
                params![id, edited_markdown],
                StoredCompilation::from_row,
            )
            .optional()?;
        Ok(updated)
    }

    pub fn save_compilation(
        &self,
        created_at_ms: u64,
        commit_count: usize,
        report: &Compilation,
    ) -> Result<StoredCompilation> {
        let created_at_ms = i64::try_from(created_at_ms)
            .context("compilation timestamp exceeds SQLite INTEGER range")?;
        let commit_count =
            i64::try_from(commit_count).context("commit count exceeds SQLite INTEGER range")?;
        let report_json = serde_json::to_string_pretty(report)?;
        let report_markdown = ingest::render_compilation_markdown(report);
        let saved = self.db.query_row(
            &format!(
                "INSERT INTO compilations (created_at_ms, perspective, date_label, commit_count, report_json, report_markdown)
                 VALUES (?1, ?2, date(?1 / 1000, 'unixepoch', 'localtime'), ?3, ?4, ?5) RETURNING {COMPILATION_COLUMNS}"
            ),
            params![created_at_ms, report.perspective().to_string(), commit_count, report_json, report_markdown],
            StoredCompilation::from_row,
        )?;
        Ok(saved)
    }

    pub fn latest_compilation(
        &self,
        perspective: Option<Perspective>,
    ) -> Result<Option<StoredCompilation>> {
        Ok(self.list_compilations(perspective, 1)?.pop())
    }

    pub fn list_compilations(
        &self,
        perspective: Option<Perspective>,
        limit: usize,
    ) -> Result<Vec<StoredCompilation>> {
        let mut stmt = self.db.prepare(&format!(
            "SELECT {COMPILATION_COLUMNS} FROM compilations WHERE (?1 IS NULL OR perspective = ?1)
                 ORDER BY created_at_ms DESC, id DESC LIMIT ?2"
        ))?;
        Ok(stmt
            .query_map(
                params![
                    perspective.map(|p| p.to_string()),
                    i64::try_from(limit).unwrap_or(i64::MAX)
                ],
                StoredCompilation::from_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

fn commit_to_hud_memory(commit: StoredCommit) -> Memory {
    let title = if commit.window_title.trim().is_empty() {
        commit.app.clone()
    } else {
        commit.window_title
    };
    Memory::new(
        commit.peer_name.unwrap_or_default(),
        title,
        commit.app,
        Status::Memory,
        commit.text,
    )
}
