use super::*;
use crate::test_support::ScratchDir;

fn commit(timestamp_ms: u64, text: &str, reason: &str) -> NewCommit {
    NewCommit {
        timestamp_ms,
        dwell_ms: None,
        app: "Weixin.exe".into(),
        window_title: "项目群".into(),
        peer_name: Some("张三".into()),
        session_id: 7,
        origin: "Typing".into(),
        reason: reason.into(),
        text: text.into(),
    }
}

#[test]
fn opens_wal_database_with_required_schema() -> Result<()> {
    let data = ScratchDir::new()?;
    let store = MemoryStore::open(data.path())?;
    let mode: String = store
        .db
        .pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    let synchronous: i64 = store
        .db
        .pragma_query_value(None, "synchronous", |row| row.get(0))?;
    let foreign_keys: bool = store
        .db
        .pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
    assert_eq!((mode.as_str(), synchronous, foreign_keys), ("wal", 1, true));
    assert!(
        store
            .db
            .pragma_query_value(None, "secure_delete", |r| r.get::<_, bool>(0))?
    );
    assert!(data.path().join("memory.sqlite3").is_file());
    let index_count: i64 = store.db.query_row(
        "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'index' AND name = 'idx_commits_session'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(index_count, 1);
    assert!(store.active_commits(None)?.is_empty());
    assert!(store.latest_compilation(None)?.is_none());
    Ok(())
}

#[test]
fn upgrades_pre_dwell_database_and_round_trips_optional_commit_duration() -> Result<()> {
    let data = ScratchDir::new()?;
    let db = Connection::open(data.path().join("memory.sqlite3"))?;
    db.execute_batch("CREATE TABLE commits (
        id INTEGER PRIMARY KEY, timestamp_ms INTEGER NOT NULL, app TEXT NOT NULL,
        window_title TEXT NOT NULL, peer_name TEXT, session_id INTEGER NOT NULL,
        origin TEXT NOT NULL, reason TEXT NOT NULL, text TEXT NOT NULL,
        superseded_by INTEGER REFERENCES commits(id), UNIQUE(timestamp_ms,app,session_id,text));
        INSERT INTO commits VALUES (1,10,'old','window',NULL,1,'Typing','SendClear','legacy memo',NULL);")?;
    drop(db);
    let mut store = MemoryStore::open(data.path())?;
    let legacy = &store.recall("legacy", None, None, 1)?[0];
    assert_eq!(legacy.dwell_ms, None);
    assert!(serde_json::to_value(legacy)?.get("dwell_ms").is_none());
    store.insert_commit(&NewCommit {
        dwell_ms: Some(1250),
        ..commit(20, "new memo", "SendClear")
    })?;
    store.insert_focus_dwell(&dwell("old", 2000, 1250))?;
    drop(store);
    let store = MemoryStore::open(data.path())?;
    assert_eq!(store.recall("new", None, None, 1)?[0].dwell_ms, Some(1250));
    assert_eq!(
        store.focus_dwells_in_range(None, None, None)?[0].duration_ms,
        1250
    );
    Ok(())
}

fn dwell(app: &str, end: u64, duration: u64) -> NewFocusDwell {
    NewFocusDwell {
        started_at_ms: end - duration,
        ended_at_ms: end,
        duration_ms: duration,
        app: app.into(),
        window_title: "合成窗口".into(),
        peer_name: None,
        control_id: u64::MAX,
        commit_count: 0,
    }
}

#[test]
fn dwell_range_and_stats_include_unsent_sessions_without_double_counting_commits() -> Result<()> {
    let data = ScratchDir::new()?;
    let mut store = MemoryStore::open(data.path())?;
    assert_eq!(store.insert_focus_dwell(&dwell("editor", 1500, 999))?, None);
    assert_eq!(store.insert_focus_dwell(&dwell(" ", 1500, 1000))?, None);
    store.insert_commit(&NewCommit {
        dwell_ms: Some(1200),
        ..commit(1500, "memo", "SendClear")
    })?;
    for entry in [
        dwell("Weixin.exe", 3000, 1500),
        dwell("editor", 2000, 1000),
        dwell("editor", 3000, 2000),
    ] {
        assert!(store.insert_focus_dwell(&entry)?.is_some());
    }
    let rows = store.focus_dwells_in_range(Some(2000), Some(3000), None)?;
    assert_eq!(rows.iter().map(|d| d.id).collect::<Vec<_>>(), [2, 1, 3]);
    assert_eq!(rows[0].control_id, u64::MAX);
    assert_eq!(
        store.focus_dwells_in_range(Some(3000), Some(3000), Some(1))?,
        rows[2..]
    );
    assert!(
        store
            .focus_dwells_in_range(Some(u64::MAX), None, None)?
            .is_empty()
    );
    assert!(
        store
            .focus_dwells_in_range(None, Some(u64::MAX), Some(0))?
            .is_empty()
    );
    let stats = store.stats()?;
    assert_eq!(
        (
            stats.dwell_sessions,
            stats.total_dwell_ms,
            stats.active_commits
        ),
        (3, 4500, 1)
    );
    assert_eq!(
        stats.by_app,
        [
            AppBreakdown {
                app: "Weixin.exe".into(),
                raw_count: 1,
                active_count: 1,
                dwell_sessions: 1,
                total_dwell_ms: 1500
            },
            AppBreakdown {
                app: "editor".into(),
                raw_count: 0,
                active_count: 0,
                dwell_sessions: 2,
                total_dwell_ms: 3000
            },
        ]
    );
    Ok(())
}

#[test]
fn retention_purges_dwells_even_without_commits_and_keeps_the_cutoff() -> Result<()> {
    let data = ScratchDir::new()?;
    let mut store = MemoryStore::open(data.path())?;
    for end in [1999, 2000] {
        store.insert_focus_dwell(&dwell("editor", end, 1000))?;
    }
    assert_eq!(store.purge_older_than(0)?, 0);
    assert_eq!(store.purge_older_than(2000)?, 0);
    let remaining = store.focus_dwells_in_range(None, None, None)?;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].ended_at_ms, 2000);
    store.insert_commit(&commit(2000, "memo", "SendClear"))?;
    assert_eq!(store.purge_older_than(2001)?, 1);
    assert_eq!(store.stats()?.dwell_sessions, 0);
    Ok(())
}

#[test]
fn merges_idle_drafts_per_session_even_with_interleaved_apps() -> Result<()> {
    let data = ScratchDir::new()?;
    let mut store = MemoryStore::open(data.path())?;
    let draft = store.insert_commit(&commit(1000, "整理 Release 清单", "IdleTimeout"))?;
    let InsertOutcome::Inserted {
        id: first,
        superseded: 0,
    } = draft
    else {
        panic!("expected initial draft, got {draft:?}");
    };
    store.insert_commit(&NewCommit {
        app: "editor.exe".into(),
        ..commit(1500, "整理 Release 清单", "IdleTimeout")
    })?;
    store.insert_commit(&NewCommit {
        session_id: 8,
        ..commit(1700, "整理 Release 清单中", "IdleTimeout")
    })?;
    let final_commit =
        store.insert_commit(&commit(2000, "整理 Release 清单后发送", "SendClear"))?;
    let InsertOutcome::Inserted {
        id: final_id,
        superseded: 1,
    } = final_commit
    else {
        panic!("expected replacement, got {final_commit:?}");
    };
    let superseded_by: i64 = store.db.query_row(
        "SELECT superseded_by FROM commits WHERE id = ?1",
        [first],
        |row| row.get(0),
    )?;
    assert_eq!(superseded_by, final_id);
    let stats = store.stats()?;
    assert_eq!((stats.raw_commits, stats.active_commits), (4, 3));
    assert_eq!(stats.peers, ["张三"]);
    assert_eq!(store.active_commits(Some(1))?[0].id, final_id);
    assert_eq!(store.active_commits(None)?[0].app, "editor.exe");
    Ok(())
}

#[test]
fn keeps_final_send_when_its_text_equals_the_draft() -> Result<()> {
    let data = ScratchDir::new()?;
    let mut store = MemoryStore::open(data.path())?;
    store.insert_commit(&commit(1000, "收到事项", "IdleTimeout"))?;
    assert_eq!(
        store.insert_commit(&commit(1100, "收到事项", "IdleTimeout"))?,
        InsertOutcome::Duplicate { superseded: 0 }
    );
    let final_commit = store.insert_commit(&commit(2000, "收到事项", "SendClear"))?;
    assert!(matches!(
        final_commit,
        InsertOutcome::Inserted { superseded: 1, .. }
    ));
    let active = store.active_commits(None)?;
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].reason, "SendClear");
    Ok(())
}

#[test]
fn merges_late_drafts_and_preserves_opaque_session_ids() -> Result<()> {
    let data = ScratchDir::new()?;
    let mut store = MemoryStore::open(data.path())?;
    for entry in [
        commit(3000, "更新发布文档", "SendClear"),
        commit(2000, "更新发布", "IdleTimeout"),
    ] {
        store.insert_commit(&NewCommit {
            session_id: u64::MAX,
            ..entry
        })?;
    }
    let active = store.active_commits(None)?;
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].session_id, u64::MAX);
    assert_eq!(active[0].text, "更新发布文档");
    assert_eq!(store.stats()?.raw_commits, 2);
    Ok(())
}

#[test]
fn imports_idempotently_after_the_match_for_a_repeat_is_superseded() -> Result<()> {
    let data = ScratchDir::new()?;
    let file = data.path().join("capture.ndjson");
    fs::write(
        &file,
        concat!(
            "\u{feff}",
            r#"{"timestamp_ms":1000,"type":"commit","data":{"text":"更新结算","reason":"IdleTimeout","session_id":1,"context":{"process_name":"Weixin.exe","peer_name":"张三"}}}"#,
            "\n",
            r#"{"timestamp_ms":11000,"type":"commit","data":{"text":"更新结算","reason":"SendClear","session_id":2,"context":{"process_name":"Weixin.exe","peer_name":"张三"}}}"#,
            "\n",
            r#"{"timestamp_ms":12000,"type":"commit","data":{"text":"更新结算方案","reason":"SendClear","session_id":1,"context":{"process_name":"Weixin.exe","peer_name":"张三"}}}"#,
            "\n",
            r#"{"timestamp_ms":13000,"type":"commit","data":{"text":" …… ","reason":"SendClear"}}"#,
            "\n",
            "{partial line\n",
        ),
    )?;
    let mut store = MemoryStore::open(data.path())?;
    assert_eq!(
        store.import_ndjson(&file)?,
        ImportStats {
            parsed: 4,
            inserted: 2,
            duplicates: 1,
            superseded: 1,
            active_commits: 1,
        }
    );
    drop(store);
    let mut store = MemoryStore::open(data.path())?;
    assert_eq!(
        store.import_ndjson(&file)?,
        ImportStats {
            parsed: 4,
            inserted: 0,
            duplicates: 3,
            superseded: 0,
            active_commits: 1,
        }
    );
    assert_eq!(store.stats()?.raw_commits, 2);
    assert_eq!(
        store.insert_commit(&commit(14000, "a", "IdleTimeout"))?,
        InsertOutcome::Noise
    );
    Ok(())
}

#[test]
fn repeat_window_preserves_other_peers_and_messages_past_ten_seconds() -> Result<()> {
    let data = ScratchDir::new()?;
    let mut store = MemoryStore::open(data.path())?;
    store.insert_commit(&commit(1000, "收到", "SendClear"))?;
    assert_eq!(
        store.insert_commit(&commit(11000, "收到", "SendClear"))?,
        InsertOutcome::Duplicate { superseded: 0 }
    );
    store.insert_commit(&commit(11001, "收到", "SendClear"))?;
    store.insert_commit(&NewCommit {
        peer_name: Some("李四".into()),
        ..commit(11002, "收到", "SendClear")
    })?;
    assert_eq!(store.active_commits(None)?.len(), 3);
    assert_eq!(store.stats()?.peers, ["张三", "李四"]);
    Ok(())
}

#[test]
fn recall_matches_every_term_across_fields_and_ranks_relevance_then_recency() -> Result<()> {
    let data = ScratchDir::new()?;
    let mut store = MemoryStore::open(data.path())?;
    store.insert_commit(&commit(1000, "Release 清单准备好了", "SendClear"))?;
    store.insert_commit(&NewCommit {
        window_title: "Release notes".into(),
        ..commit(12000, "交付清单", "SendClear")
    })?;
    store.insert_commit(&commit(13000, "release 清单收尾", "SendClear"))?;
    store.insert_commit(&NewCommit {
        app: "editor.exe".into(),
        peer_name: Some("Élodie".into()),
        ..commit(14000, "Other notes", "SendClear")
    })?;
    let matches = store.recall("  REleAse\u{3000}清单  ", None, None, 10)?;
    assert_eq!(
        matches
            .iter()
            .map(|entry| entry.timestamp_ms)
            .collect::<Vec<_>>(),
        [13000, 1000, 12000]
    );
    assert_eq!(
        store.recall("release 张三 项目群 weixin", None, None, 1)?[0].timestamp_ms,
        13000
    );
    assert_eq!(store.recall("", Some("ÉLODIE"), None, 5)?.len(), 1);
    assert_eq!(store.recall("", None, Some("WEIXIN.EXE"), 5)?.len(), 3);
    assert!(
        store
            .recall("notes", Some("张三"), Some("editor.exe"), 10)?
            .is_empty()
    );
    assert!(store.recall("清单 missing", None, None, 10)?.is_empty());
    assert!(store.recall(" ", None, None, 10).is_err());
    Ok(())
}

#[test]
fn hud_uses_the_most_recent_active_memories() -> Result<()> {
    let data = ScratchDir::new()?;
    let mut store = MemoryStore::open(data.path())?;
    assert!(store.to_hud_recall_store(200)?.is_empty());
    store.insert_commit(&commit(1000, "更早的记录", "SendClear"))?;
    store.insert_commit(&commit(2000, "整理结算", "IdleTimeout"))?;
    store.insert_commit(&commit(3000, "整理结算方案", "SendClear"))?;
    let hud = store.to_hud_recall_store(1)?;
    let entries = hud.search("结算");
    assert_eq!(hud.len(), 1);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].peer, "张三");
    assert_eq!(entries[0].title, "项目群");
    assert_eq!(entries[0].tags, "Weixin.exe");
    assert_eq!(entries[0].text, "整理结算方案");
    assert_eq!(entries[0].status, Status::Memory);
    Ok(())
}

#[test]
fn upgrades_legacy_and_partially_indexed_databases_idempotently() -> Result<()> {
    let dir = ScratchDir::new()?;
    let mut store = MemoryStore::open(dir.path())?;
    for (ts, text) in [(1, "İstanbul archive"), (2, "Second archive")] {
        store.insert_commit(&commit(ts, text, "SendClear"))?;
    }
    store.db.execute_batch("DROP TABLE commits_fts")?;
    drop(store);
    let mut store = MemoryStore::open(dir.path())?;
    assert_eq!(
        store.recall("i\u{307}sta", None, None, 1)?[0].timestamp_ms,
        1
    );
    assert_eq!(store.recall("ARCHIVE", None, None, 9)?.len(), 2);
    store
        .db
        .execute("DELETE FROM commits_fts WHERE rowid=2", [])?;
    assert!(matches!(
        store.insert_commit(&commit(3, "Second archive", "SendClear"))?,
        InsertOutcome::Duplicate { .. }
    ));
    drop(store);
    for _ in 0..2 {
        let store = MemoryStore::open(dir.path())?;
        assert_eq!(
            store
                .db
                .query_row("SELECT count(*) FROM commits_fts", [], |r| r
                    .get::<_, i64>(0))?,
            2
        );
        assert_eq!(store.recall("ond", None, None, 1)?[0].timestamp_ms, 2);
    }
    Ok(())
}

#[test]
fn trigram_queries_and_short_or_filter_only_fallback_match_scan() -> Result<()> {
    let dir = ScratchDir::new()?;
    let mut store = MemoryStore::open(dir.path())?;
    for entry in [
        commit(1, "会讨论 Project \"abc\" archive", "IdleTimeout"),
        commit(2, "会讨论 Project \"abc\" archive notes", "SendClear"),
        NewCommit {
            peer_name: Some("ARCHIVE".into()),
            ..commit(3, "Project priority", "SendClear")
        },
        NewCommit {
            window_title: "archive".into(),
            ..commit(4, "Project meeting", "SendClear")
        },
    ] {
        store.insert_commit(&entry)?;
    }
    assert!(store.has_fts);
    for (query, peer, app, times) in [
        ("roje ARCHive", None, None, vec![2, 3, 4]),
        ("\"abc\"", None, None, vec![2]),
        ("roje ARCHive", Some("张三"), Some("weixin.exe"), vec![2, 4]),
        ("会", None, None, vec![2]),
        ("张三", None, None, vec![4, 2]),
        ("", Some("张三"), None, vec![4, 2]),
        ("", None, Some("weixin.exe"), vec![4, 3, 2]),
    ] {
        let results = store.recall(query, peer, app, 10)?;
        store.has_fts = false;
        assert_eq!(results, store.recall(query, peer, app, 10)?);
        store.has_fts = true;
        assert_eq!(
            results.iter().map(|r| r.timestamp_ms).collect::<Vec<_>>(),
            times
        );
    }
    Ok(())
}

#[test]
fn range_is_inclusive_and_limits_latest_active_rows_before_sorting() -> Result<()> {
    let dir = ScratchDir::new()?;
    let mut store = MemoryStore::open(dir.path())?;
    for (ts, text, reason) in [
        (10, "draft memo", "IdleTimeout"),
        (20, "draft memo final", "SendClear"),
        (20, "second memo", "SendClear"),
        (30, "latest memo", "SendClear"),
    ] {
        store.insert_commit(&commit(ts, text, reason))?;
    }
    let ids = |lo, hi, limit| -> Result<Vec<_>> {
        Ok(store
            .active_commits_in_range(lo, hi, limit)?
            .into_iter()
            .map(|c| c.id)
            .collect())
    };
    assert_eq!(ids(None, Some(20), None)?, [2, 3]);
    assert_eq!(ids(Some(20), Some(20), Some(1))?, [3]);
    assert_eq!(ids(Some(20), None, Some(2))?, [3, 4]);
    assert!(ids(Some(30), Some(20), None)?.is_empty());
    assert!(ids(Some(u64::MAX), None, None)?.is_empty());
    assert!(ids(None, None, Some(0))?.is_empty());
    Ok(())
}

#[test]
fn delete_releases_reverse_references_and_removes_duplicates_and_index_row() -> Result<()> {
    let dir = ScratchDir::new()?;
    let mut store = MemoryStore::open(dir.path())?;
    store.insert_commit(&commit(1, "draft memo", "IdleTimeout"))?;
    store.insert_commit(&commit(2, "draft memo final", "SendClear"))?;
    store.insert_commit(&commit(3, "draft memo final", "SendClear"))?;
    assert_eq!(store.stats()?.active_commits, 1);
    assert!(store.delete_commit(2)?);
    assert!(!store.delete_commit(2)?);
    assert!(store.recall("memo", None, None, 4)?.is_empty());
    assert_eq!(store.stats()?.raw_commits, 0);
    assert_eq!(
        store
            .db
            .query_row("SELECT count(*) FROM duplicate_commits", [], |r| r
                .get::<_, i64>(0))?,
        0
    );
    assert_eq!(
        store
            .db
            .query_row("SELECT count(*) FROM commits_fts", [], |r| {
                r.get::<_, i64>(0)
            })?,
        0
    );
    Ok(())
}

#[test]
fn delete_commit_cascades_transitively_superseded_drafts() -> Result<()> {
    let data = ScratchDir::new()?;
    let mut store = MemoryStore::open(data.path())?;
    store.insert_commit(&commit(100, "draft one", "IdleTimeout"))?;
    store.insert_commit(&commit(200, "draft one two", "IdleTimeout"))?;
    store.insert_commit(&commit(300, "draft one two three", "SendClear"))?;
    assert_eq!(store.stats()?.raw_commits, 3);
    assert!(store.delete_commit(3)?);
    assert_eq!(store.stats()?.raw_commits, 0);
    assert!(store.recall("draft", None, None, 10)?.is_empty());
    assert_eq!(
        store
            .db
            .query_row("SELECT count(*) FROM commits_fts", [], |r| {
                r.get::<_, i64>(0)
            })?,
        0
    );
    Ok(())
}

#[test]
fn purge_preserves_boundary_and_reactivates_newer_referencing_rows() -> Result<()> {
    let dir = ScratchDir::new()?;
    let mut store = MemoryStore::open(dir.path())?;
    for (ts, text) in [
        (1, "old first"),
        (2, "old second"),
        (3, "old second"),
        (10, "retain this"),
    ] {
        store.insert_commit(&commit(ts, text, "SendClear"))?;
    }
    store.db.execute(
        "UPDATE commits SET superseded_by=2 WHERE timestamp_ms=10",
        [],
    )?;
    for ts in [5i64, 10i64] {
        store.db.execute(
            "INSERT INTO compilations(created_at_ms,perspective,date_label,commit_count,report_json,report_markdown) VALUES(?1,'daily','date',1,'{}','report')",
            [ts],
        )?;
    }
    store.db.execute(
        "INSERT INTO commits_fts(rowid,text,peer_name,window_title,app) VALUES (9999,'orphan','','','')",
        [],
    )?;
    assert_eq!(store.purge_older_than(0)?, 0);
    assert_eq!(store.purge_older_than(10)?, 2);
    assert_eq!(store.purge_older_than(10)?, 0);
    assert_eq!(store.recall("retain", None, None, 10)?[0].timestamp_ms, 10);
    assert_eq!(
        store
            .list_compilations(None, 10)?
            .into_iter()
            .map(|c| c.created_at_ms)
            .collect::<Vec<_>>(),
        [10]
    );
    assert_eq!(
        store
            .db
            .query_row("SELECT count(*) FROM commits_fts", [], |r| r
                .get::<_, i64>(0))?,
        1
    );
    assert_eq!(
        store
            .db
            .query_row("SELECT count(*) FROM duplicate_commits", [], |r| r
                .get::<_, i64>(0))?,
        0
    );
    assert_eq!(store.purge_older_than(u64::MAX)?, 1);
    assert!(store.list_compilations(None, 10)?.is_empty());
    Ok(())
}

#[test]
fn open_on_initialized_store_does_not_take_write_lock() -> Result<()> {
    let data = ScratchDir::new()?;
    let mut writer = MemoryStore::open(data.path())?;
    writer.insert_commit(&commit(1000, "concurrent check", "SendClear"))?;
    let mut locker = Connection::open(data.path().join("memory.sqlite3"))?;
    let tx = locker.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let reader = MemoryStore::open(data.path())?;
    assert_eq!(reader.recall("concurrent", None, None, 5)?.len(), 1);
    drop(reader);
    tx.rollback()?;
    Ok(())
}

#[test]
fn save_compilation_uses_local_date_label() -> Result<()> {
    let data = ScratchDir::new()?;
    let store = MemoryStore::open(data.path())?;
    let ts_ms = 1_700_000_000_000u64;
    let expected: String = store.db.query_row(
        "SELECT date(?1 / 1000, 'unixepoch', 'localtime')",
        [ts_ms as i64],
        |row| row.get(0),
    )?;
    let saved = store.save_compilation(ts_ms, 1, &Compilation::Daily {
        main_work: vec![],
        problems: vec![],
        side_tracks: vec![],
    })?;
    assert_eq!(saved.date_label, expected);
    Ok(())
}

#[test]
fn lists_compilations_by_time_then_id_with_perspective_filter() -> Result<()> {
    let dir = ScratchDir::new()?;
    let store = MemoryStore::open(dir.path())?;
    for (ts, p) in [(2, "daily"), (3, "weekly"), (2, "daily"), (1, "handoff")] {
        store.db.execute(
            "INSERT INTO compilations(created_at_ms,perspective,date_label,commit_count,report_json,report_markdown) VALUES(?1,?2,'date',1,'{}','report')",
            params![ts, p],
        )?;
    }
    let ids = |p, n| -> Result<Vec<_>> {
        Ok(store
            .list_compilations(p, n)?
            .into_iter()
            .map(|r| r.id)
            .collect())
    };
    assert_eq!(ids(None, 3)?, [2, 3, 1]);
    assert_eq!(ids(Some(Perspective::Daily), 2)?, [3, 1]);
    assert!(ids(None, 0)?.is_empty());
    Ok(())
}

#[test]
fn compilation_edited_markdown_persists_and_can_reset_to_original() -> Result<()> {
    let dir = ScratchDir::new()?;
    let mut store = MemoryStore::open(dir.path())?;
    let saved = store.save_compilation(
        1_700_000_000_000,
        2,
        &Compilation::Daily {
            main_work: vec!["完成接口联调".into()],
            problems: vec![],
            side_tracks: vec![],
        },
    )?;
    assert_eq!(saved.edited_markdown, None);
    let updated = store
        .update_compilation_edited_markdown(saved.id, Some("# 定制版日报"))?
        .expect("saved compilation exists");
    assert_eq!(updated.edited_markdown.as_deref(), Some("# 定制版日报"));
    assert!(updated.report_markdown.contains("完成接口联调"));
    let reset = store
        .update_compilation_edited_markdown(saved.id, None)?
        .expect("saved compilation exists");
    assert_eq!(reset.edited_markdown, None);
    assert!(store.purge_older_than_days(0).is_err());
    assert!(store.purge_older_than_days(3651).is_err());
    Ok(())
}

#[test]
fn performance_indexes_wal_limit_checkpoint_and_bounded_recall() -> Result<()> {
    let data = ScratchDir::new()?;
    let mut store = MemoryStore::open(data.path())?;
    let expected_indexes = [
        "idx_commits_active_time",
        "idx_commits_superseded_by",
        "idx_commits_app_active",
        "idx_commits_active_peer",
        "idx_focus_dwells_app_dur",
        "idx_compilations_created",
        "idx_duplicate_commits_commit_id",
    ];
    for name in expected_indexes {
        let count: i64 = store.db.query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'index' AND name = ?1",
            [name],
            |row| row.get(0),
        )?;
        assert_eq!(count, 1, "missing index {name}");
    }
    let journal_limit: i64 = store
        .db
        .pragma_query_value(None, "journal_size_limit", |row| row.get(0))?;
    assert_eq!(journal_limit, 16_777_216);
    store.insert_commit(&commit(1_000, "量子计算架构讨论", "SendClear"))?;
    store.insert_commit(&commit(2_000, "量子计算性能压测", "SendClear"))?;
    store.checkpoint_passive()?;
    let ctx_hits = store.recall_for_context("量子", 1)?;
    assert_eq!(ctx_hits.len(), 1);
    assert_eq!(ctx_hits[0].timestamp_ms, 2_000);
    let hud_hits = store.search_hud_memories("量子", 1)?;
    assert_eq!(hud_hits.len(), 1);
    Ok(())
}
