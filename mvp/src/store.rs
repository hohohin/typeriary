use std::{collections::BTreeSet, fs, path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::Serialize;
use typeriary_poc_hud_win::recall_store::{Memory, RecallStore, Status};
use typeriary_poc_privacy_gateway::{
    compiler::{Compilation, Perspective},
    ingest::{self, CapturedCommit},
};

const COMMIT_COLUMNS: &str = "id, timestamp_ms, app, window_title, peer_name, session_id, origin, reason, text, superseded_by";
const COMPILATION_COLUMNS: &str =
    "id, created_at_ms, perspective, date_label, commit_count, report_json, report_markdown";
const REPEAT_WINDOW_MS: i64 = 10_000;

fn unsigned_column<T: TryFrom<i64>>(row: &Row<'_>, index: usize) -> rusqlite::Result<T> {
    let value = row.get::<_, i64>(index)?;
    T::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

#[derive(Debug, PartialEq, Eq)]
pub struct NewCommit {
    pub timestamp_ms: u64,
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
        })
    }
}

impl From<StoredCommit> for CapturedCommit {
    fn from(commit: StoredCommit) -> Self {
        Self {
            timestamp_ms: commit.timestamp_ms,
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

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct AppBreakdown {
    pub app: String,
    pub raw_count: usize,
    pub active_count: usize,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct StoreStats {
    pub raw_commits: usize,
    pub active_commits: usize,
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
        })
    }
}

pub struct MemoryStore {
    db: Connection,
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;

impl MemoryStore {
    pub fn open(data_dir: &Path) -> Result<Self> {
        fs::create_dir_all(data_dir)
            .with_context(|| format!("create data directory {}", data_dir.display()))?;
        let path = data_dir.join("memory.sqlite3");
        let db = Connection::open(&path)
            .with_context(|| format!("open memory database {}", path.display()))?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS commits (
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
                 UNIQUE (timestamp_ms, app, session_id, text)
             );
             CREATE INDEX IF NOT EXISTS idx_commits_session ON commits(app, session_id, timestamp_ms);
             CREATE INDEX IF NOT EXISTS idx_commits_repeat
                 ON commits(app, peer_name, text, timestamp_ms) WHERE superseded_by IS NULL;
             CREATE TABLE IF NOT EXISTS duplicate_commits (
                 timestamp_ms INTEGER NOT NULL,
                 session_id INTEGER NOT NULL,
                 commit_id INTEGER NOT NULL REFERENCES commits(id),
                 PRIMARY KEY (timestamp_ms, session_id, commit_id)
             );
             CREATE TABLE IF NOT EXISTS compilations (
                 id INTEGER PRIMARY KEY,
                 created_at_ms INTEGER NOT NULL,
                 perspective TEXT NOT NULL,
                 date_label TEXT NOT NULL,
                 commit_count INTEGER NOT NULL,
                 report_json TEXT NOT NULL,
                 report_markdown TEXT NOT NULL
             );",
        )?;
        Ok(Self { db })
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
                     timestamp_ms, app, window_title, peer_name, session_id, origin, reason, text, superseded_by
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) RETURNING id",
                params![
                    timestamp_ms, commit.app, commit.window_title, peer, session_id,
                    commit.origin, commit.reason, commit.text, superseded_by,
                ],
                |row| row.get(0),
            )?;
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
        let limit = limit.map_or(-1, |limit| i64::try_from(limit).unwrap_or(i64::MAX));
        let mut statement = self.db.prepare(&format!(
            "SELECT {COMMIT_COLUMNS} FROM commits WHERE superseded_by IS NULL
             ORDER BY timestamp_ms DESC, id DESC LIMIT ?1"
        ))?;
        let mut commits = statement
            .query_map([limit], StoredCommit::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        commits.reverse();
        Ok(commits)
    }

    pub fn stats(&self) -> Result<StoreStats> {
        let tx = self.db.unchecked_transaction()?;
        let by_app = tx.prepare(
            "SELECT app, COUNT(*), SUM(superseded_by IS NULL) FROM commits GROUP BY app ORDER BY app",
        )?.query_map([], |row| Ok(AppBreakdown {
            app: row.get(0)?,
            raw_count: unsigned_column(row, 1)?,
            active_count: unsigned_column(row, 2)?,
        }))?.collect::<rusqlite::Result<Vec<_>>>()?;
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
            by_app,
            peers,
        })
    }

    pub fn recall(
        &self,
        query: &str,
        peer: Option<&str>,
        app: Option<&str>,
        limit: usize,
    ) -> Result<Vec<StoredCommit>> {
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
        let mut matches = Vec::new();
        for commit in self.active_commits(None)? {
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
        Ok(matches
            .into_iter()
            .take(limit)
            .map(|(_, commit)| commit)
            .collect())
    }

    pub fn to_hud_recall_store(&self, limit: usize) -> Result<RecallStore> {
        let memories = self
            .active_commits(Some(limit))?
            .into_iter()
            .rev()
            .map(|commit| {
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
            })
            .collect();
        Ok(RecallStore::from_memories(memories))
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
                 VALUES (?1, ?2, date(?1 / 1000, 'unixepoch'), ?3, ?4, ?5) RETURNING {COMPILATION_COLUMNS}"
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
        let report = self.db.query_row(
            &format!(
                "SELECT {COMPILATION_COLUMNS} FROM compilations WHERE (?1 IS NULL OR perspective = ?1)
                 ORDER BY created_at_ms DESC, id DESC LIMIT 1"
            ),
            [perspective.map(|perspective| perspective.to_string())],
            StoredCompilation::from_row,
        ).optional()?;
        Ok(report)
    }
}
