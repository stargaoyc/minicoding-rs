//! JSONL -> SQLite 一次性幂等迁移工具（RFC-001 Phase 3）。

use super::{SqliteStore, sqlite_io_err, ts_to_ns};
use crate::{JsonlEventStore, JsonlSnapshotStore, JsonlStorage};
use camino::{Utf8Path, Utf8PathBuf};
use minicoding_core::model::{Role, SessionId};
use minicoding_core::storage::{AuditRecord, StorageError};
use rusqlite::{Transaction, params};
use std::collections::BTreeSet;

/// JSONL 向 SQLite 迁移的结果统计。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationReport {
    pub sessions_migrated: usize,
    pub messages_migrated: usize,
    pub events_migrated: usize,
    pub snapshots_migrated: usize,
    pub audit_records_migrated: usize,
    pub skipped_corrupted_lines: usize,
}

/// 将既有 JSONL 会话目录（消息、事件流、快照）与可选 `audit.log` 幂等迁移至 [`SqliteStore`]。
///
/// 重复执行不会产生重复事件或覆盖已存在会话消息（按 `session_id` / `(session_id, seq)` 去重）。
///
/// # Errors
/// 目录遍历或数据库写入失败时返回 `StorageError`。
pub fn migrate_jsonl_to_sqlite(
    sessions_dir: &Utf8Path,
    audit_path: Option<&Utf8Path>,
    store: &SqliteStore,
) -> Result<MigrationReport, StorageError> {
    let mut report = MigrationReport::default();
    let session_ids = collect_session_ids(sessions_dir)?;

    let jsonl_storage = JsonlStorage::new(sessions_dir.to_owned());
    let jsonl_events = JsonlEventStore::new(sessions_dir.to_owned());
    let jsonl_snaps = JsonlSnapshotStore::new(sessions_dir.to_owned());

    let mut guard = store
        .conn()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tx = guard.transaction().map_err(sqlite_io_err)?;

    for sid in &session_ids {
        migrate_session_messages(&tx, &jsonl_storage, sid, &mut report)?;
        migrate_session_events(&tx, &jsonl_events, sid, &mut report)?;
        migrate_session_snapshot(&tx, &jsonl_snaps, sid, &mut report)?;
    }
    if let Some(audit) = audit_path {
        migrate_audit_log(&tx, audit, &mut report)?;
    }

    tx.commit().map_err(sqlite_io_err)?;
    Ok(report)
}

fn migrate_session_messages(
    tx: &Transaction<'_>,
    jsonl_storage: &JsonlStorage,
    sid: &SessionId,
    report: &mut MigrationReport,
) -> Result<(), StorageError> {
    let existing_msgs: i64 = tx
        .query_row(
            "SELECT COUNT(1) FROM messages WHERE session_id = ?1",
            params![sid],
            |r| r.get(0),
        )
        .map_err(sqlite_io_err)?;
    if existing_msgs != 0 {
        return Ok(());
    }
    let Ok(messages) = jsonl_storage.load_messages_sync(sid) else {
        return Ok(());
    };
    if messages.is_empty() {
        return Ok(());
    }
    let first_ns = ts_to_ns(messages[0].created_at);
    let mut last_ns = first_ns;
    let mut summary: Option<String> = None;
    for msg in &messages {
        let ns = ts_to_ns(msg.created_at);
        if ns > last_ns {
            last_ns = ns;
        }
        if summary.is_none() && matches!(msg.role, Role::User) {
            let text = msg.text();
            if !text.is_empty() {
                summary = Some(text.chars().take(80).collect());
            }
        }
        let payload =
            serde_json::to_string(msg).map_err(|e| StorageError::Serialize(e.to_string()))?;
        tx.execute(
            "INSERT INTO messages (session_id, msg_id, created_at_ns, payload_json) \
             VALUES (?1, ?2, ?3, ?4)",
            params![sid, msg.id, ns, payload],
        )
        .map_err(sqlite_io_err)?;
        report.messages_migrated += 1;
    }
    let msg_count = i64::try_from(messages.len()).unwrap_or(i64::MAX);
    tx.execute(
        "INSERT INTO sessions (id, created_at_ns, last_message_ns, message_count, summary) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(id) DO UPDATE SET \
           last_message_ns = MAX(sessions.last_message_ns, excluded.last_message_ns), \
           message_count = excluded.message_count, \
           summary = COALESCE(sessions.summary, excluded.summary)",
        params![sid, first_ns, last_ns, msg_count, summary],
    )
    .map_err(sqlite_io_err)?;
    report.sessions_migrated += 1;
    Ok(())
}

fn migrate_session_events(
    tx: &Transaction<'_>,
    jsonl_events: &JsonlEventStore,
    sid: &SessionId,
    report: &mut MigrationReport,
) -> Result<(), StorageError> {
    let Ok(events) = jsonl_events.load_events_sync(sid) else {
        return Ok(());
    };
    for ev in events {
        let payload =
            serde_json::to_string(&ev).map_err(|e| StorageError::Serialize(e.to_string()))?;
        let seq_i64 = i64::try_from(ev.seq).unwrap_or(i64::MAX);
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO events \
                 (session_id, seq, timestamp_ns, schema_version, payload_json) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    sid,
                    seq_i64,
                    ts_to_ns(ev.timestamp),
                    i64::from(ev.schema_version),
                    payload
                ],
            )
            .map_err(sqlite_io_err)?;
        report.events_migrated += inserted;
    }
    Ok(())
}

fn migrate_session_snapshot(
    tx: &Transaction<'_>,
    jsonl_snaps: &JsonlSnapshotStore,
    sid: &SessionId,
    report: &mut MigrationReport,
) -> Result<(), StorageError> {
    let Ok(Some(snap)) = jsonl_snaps.load_sync(sid) else {
        return Ok(());
    };
    let payload =
        serde_json::to_string(&snap).map_err(|e| StorageError::Serialize(e.to_string()))?;
    let inserted = tx
        .execute(
            "INSERT OR IGNORE INTO snapshots \
             (session_id, seq, taken_at_ns, schema_version, payload_json) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                snap.session_id,
                i64::try_from(snap.seq).unwrap_or(i64::MAX),
                ts_to_ns(snap.taken_at),
                i64::from(snap.schema_version),
                payload
            ],
        )
        .map_err(sqlite_io_err)?;
    report.snapshots_migrated += inserted;
    Ok(())
}

fn migrate_audit_log(
    tx: &Transaction<'_>,
    audit: &Utf8Path,
    report: &mut MigrationReport,
) -> Result<(), StorageError> {
    if !audit.exists() {
        return Ok(());
    }
    let existing_audit: i64 = tx
        .query_row("SELECT COUNT(1) FROM audit_log", [], |r| r.get(0))
        .map_err(sqlite_io_err)?;
    if existing_audit != 0 {
        return Ok(());
    }
    use std::io::BufRead as _;
    let file = std::fs::File::open(audit.as_std_path())?;
    let reader = std::io::BufReader::new(file);
    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<AuditRecord>(trimmed) {
            Ok(rec) => {
                let kind = serde_json::to_string(&rec.kind)
                    .map_err(|e| StorageError::Serialize(e.to_string()))?;
                tx.execute(
                    "INSERT INTO audit_log \
                     (ts_ns, session_id, kind, tool, decision, detail) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        ts_to_ns(rec.ts),
                        rec.session,
                        kind,
                        rec.tool,
                        rec.decision,
                        rec.detail
                    ],
                )
                .map_err(sqlite_io_err)?;
                report.audit_records_migrated += 1;
            }
            Err(_) => {
                report.skipped_corrupted_lines += 1;
            }
        }
    }
    Ok(())
}

fn collect_session_ids(sessions_dir: &Utf8Path) -> Result<BTreeSet<String>, StorageError> {
    let mut ids = BTreeSet::new();
    let entries = match std::fs::read_dir(sessions_dir.as_std_path()) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ids),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let entry = entry?;
        let Ok(path) = Utf8PathBuf::from_path_buf(entry.path()) else {
            continue;
        };
        let Some(name) = path.file_name() else {
            continue;
        };
        if let Some(id) = name.strip_suffix(".events.jsonl") {
            ids.insert(id.to_string());
        } else if let Some(id) = name.strip_suffix(".snapshot.json") {
            ids.insert(id.to_string());
        } else if let Some(id) = name.strip_suffix(".jsonl") {
            ids.insert(id.to_string());
        }
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use minicoding_core::model::Message;
    use minicoding_core::storage::{EventRecord, EventStore, PersistedEvent, Storage};

    #[tokio::test]
    async fn migrate_jsonl_dir_is_idempotent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sessions_dir = Utf8PathBuf::from_path_buf(tmp.path().join("sessions")).expect("utf8");
        let jsonl = JsonlStorage::new(sessions_dir.clone());
        let events = JsonlEventStore::new(sessions_dir.clone());
        let sid = "01MIGRATE".to_string();

        jsonl
            .append(&sid, &Message::user_text("hello"))
            .await
            .unwrap();
        jsonl
            .append(&sid, &Message::assistant_text("world"))
            .await
            .unwrap();
        events
            .append(
                &sid,
                EventRecord::new(1, sid.clone(), PersistedEvent::StepEnded { iter: 0 }),
            )
            .await
            .unwrap();

        let db = SqliteStore::in_memory().expect("sqlite");
        let first = migrate_jsonl_to_sqlite(&sessions_dir, None, &db).expect("first migrate");
        assert_eq!(first.sessions_migrated, 1);
        assert_eq!(first.messages_migrated, 2);
        assert_eq!(first.events_migrated, 1);

        let second = migrate_jsonl_to_sqlite(&sessions_dir, None, &db).expect("second migrate");
        assert_eq!(second.sessions_migrated, 0);
        assert_eq!(second.messages_migrated, 0);
        assert_eq!(second.events_migrated, 0);

        let msgs = Storage::load(&db, &sid).await.unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(EventStore::load(&db, &sid).await.unwrap().len(), 1);
    }
}
