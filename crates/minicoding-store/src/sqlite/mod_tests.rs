//! `SqliteStore` 单元测试（自 `sqlite/mod.rs` 拆分）。

use super::*;
use minicoding_core::storage::{
    AuditKind, AuditRecord, AuditSink, EventStore, PersistedEvent, SessionState, SnapshotStore,
};

#[tokio::test]
async fn sqlite_events_snapshots_audit_and_fts5_roundtrip() {
    let store = SqliteStore::in_memory().expect("open in-memory sqlite");
    let sid = "01SQLITE".to_string();

    // EventStore monotonic seq enforcement
    assert_eq!(EventStore::next_seq(&store, &sid).await.unwrap(), 1);
    let ev1 = EventRecord::new(
        1,
        sid.clone(),
        PersistedEvent::SessionCreated {
            id: sid.clone(),
            workdir: "/tmp/ws".into(),
            config_hash: 7,
            created_at: OffsetDateTime::UNIX_EPOCH,
        },
    );
    EventStore::append(&store, &sid, ev1).await.unwrap();
    assert_eq!(EventStore::next_seq(&store, &sid).await.unwrap(), 2);

    // Duplicate seq must fail closed
    let dup = EventRecord::new(1, sid.clone(), PersistedEvent::StepEnded { iter: 0 });
    assert!(matches!(
        EventStore::append(&store, &sid, dup).await,
        Err(StorageError::Corrupted(_))
    ));

    // Snapshot roundtrip
    let snap = SessionSnapshot::new(
        1,
        SessionState {
            id: sid.clone(),
            created_at: OffsetDateTime::UNIX_EPOCH,
            workdir: "/tmp/ws".into(),
            config_hash: 7,
            messages: vec![Message::user_text("hi")],
            permission_mode: Some("plan".into()),
            sandbox_preset: Some("workspace-write".into()),
            compacted_through_message_id: None,
        },
    );
    SnapshotStore::save(&store, snap).await.unwrap();
    let loaded_snap = SnapshotStore::load(&store, &sid).await.unwrap().unwrap();
    assert_eq!(loaded_snap.seq, 1);

    // AuditSink
    AuditSink::record(
        &store,
        AuditRecord {
            ts: OffsetDateTime::now_utc(),
            session: sid.clone(),
            kind: AuditKind::ToolCall,
            tool: Some("fs.read".into()),
            decision: Some("allow".into()),
            detail: "ok".into(),
        },
    )
    .await
    .unwrap();

    // FTS5 search
    store
        .upsert_memory_doc(
            "m1",
            "preference",
            "rust",
            "Always run cargo clippy with pedantic",
        )
        .unwrap();
    store
        .upsert_memory_doc(
            "m2",
            "architecture",
            "storage",
            "SQLite WAL replaces JSONL locks",
        )
        .unwrap();
    let hits = store.search_memory("SQLite WAL", 5).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].doc_id, "m2");

    // CJK 查询与入库均自动按字切分并安全转义特殊符号，返回无损原文
    store
        .upsert_memory_doc("m3", "pref", "并发锁", "异步编程优先使用锁隔离")
        .unwrap();
    let cjk_hits = store.search_memory("并发锁:写法*", 5).unwrap();
    assert!(
        cjk_hits
            .iter()
            .any(|h| h.doc_id == "m3" && h.content == "异步编程优先使用锁隔离")
    );
}

#[cfg(unix)]
#[test]
fn open_rejects_preexisting_wal_symlink_sidecar() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let outside = tmp.path().join("outside.txt");
    std::fs::write(&outside, "secret").expect("write outside");
    let db_path = tmp.path().join("state.db");
    let wal_link = tmp.path().join("state.db-wal");
    std::os::unix::fs::symlink(&outside, &wal_link).expect("symlink wal");
    let utf8_db = camino::Utf8PathBuf::from_path_buf(db_path).expect("utf8");
    let err = SqliteStore::open(&utf8_db).expect_err("wal symlink must be rejected");
    assert!(err.to_string().contains("symlink sqlite sidecar"), "{err}");
}
