use super::*;
use crate::test_support::ScratchDir;

fn commit(timestamp_ms: u64, text: &str, reason: &str) -> NewCommit {
    NewCommit {
        timestamp_ms,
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
