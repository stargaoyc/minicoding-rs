//! `SqliteStore` 异步存储 Trait 实现：`Storage`、`EventStore`、`SnapshotStore`、`AuditSink` 与 `AtomicSessionOutbox`（RFC-0010 Wave 2）。

use super::{SqliteStore, join_io_err, ns_to_ts, sqlite_io_err, ts_to_ns};
use minicoding_core::model::{Message, Role, SessionId};
use minicoding_core::provider::BoxFuture;
use minicoding_core::storage::{
    AuditRecord, AuditSink, EventRecord, EventStore, SessionListItem, SessionSnapshot,
    SnapshotStore, Storage, StorageError,
};
use rusqlite::{OptionalExtension, params};
use std::sync::Arc;
use time::OffsetDateTime;

impl SqliteStore {
    /// 同步设置会话标题（ACP `session/set_title` 与重命名统一后端，无需加载会话进入内存）。
    ///
    /// 当会话已在 `sessions`/`events` 表中存在或 `allow_create`（活跃内存新会话尚无首条消息）时写入 `sessions.summary`
    /// 并返回 `Ok(true)`；否则返回 `Ok(false)`。
    ///
    /// # Errors
    /// SQLite 查询或写入失败时返回 `StorageError`。
    pub fn set_session_title_sync(
        &self,
        session: &SessionId,
        title: &str,
        allow_create: bool,
    ) -> Result<bool, StorageError> {
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction().map_err(sqlite_io_err)?;
        let updated = tx
            .execute(
                "UPDATE sessions SET summary = ?1, title_locked = 1 WHERE id = ?2",
                params![title, session],
            )
            .map_err(sqlite_io_err)?;
        if updated > 0 {
            tx.commit().map_err(sqlite_io_err)?;
            return Ok(true);
        }
        let exists_in_events: bool = tx
            .query_row(
                "SELECT 1 FROM events WHERE session_id = ?1 LIMIT 1",
                params![session],
                |_| Ok(()),
            )
            .optional()
            .map_err(sqlite_io_err)?
            .is_some();
        if !exists_in_events && !allow_create {
            return Ok(false);
        }
        let now_ns = ts_to_ns(OffsetDateTime::now_utc());
        tx.execute(
            "INSERT INTO sessions (id, created_at_ns, last_message_ns, message_count, summary, title_locked) \
             VALUES (?1, ?2, ?2, 0, ?3, 1) \
             ON CONFLICT(id) DO UPDATE SET summary = excluded.summary, title_locked = 1",
            params![session, now_ns, title],
        )
        .map_err(sqlite_io_err)?;
        tx.commit().map_err(sqlite_io_err)?;
        Ok(true)
    }
}

impl minicoding_core::storage::AtomicSessionOutbox for SqliteStore {
    fn append_message_and_event(
        &self,
        session: &SessionId,
        msg: &Message,
        parent_id: Option<&str>,
        checkpoint_tree_sha: Option<&str>,
        record: EventRecord,
    ) -> BoxFuture<'_, Result<(), StorageError>> {
        self.append_message_and_event_atomic(session, msg, parent_id, checkpoint_tree_sha, record)
    }
}

impl Storage for SqliteStore {
    fn append(
        &self,
        session: &SessionId,
        msg: &Message,
    ) -> BoxFuture<'_, Result<(), StorageError>> {
        let conn = Arc::clone(&self.conn);
        let session_id = session.clone();
        let msg = msg.clone();
        Box::pin(async move {
            let payload =
                serde_json::to_string(&msg).map_err(|e| StorageError::Serialize(e.to_string()))?;
            let created_ns = ts_to_ns(msg.created_at);
            let default_summary = if matches!(msg.role, Role::User) {
                let text = msg.text();
                (!text.is_empty()).then(|| text.chars().take(80).collect::<String>())
            } else {
                None
            };
            tokio::task::spawn_blocking(move || -> Result<(), StorageError> {
                let mut guard = conn
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let tx = guard.transaction().map_err(sqlite_io_err)?;
                tx.execute(
                    "INSERT INTO messages (session_id, msg_id, created_at_ns, payload_json) \
                     VALUES (?1, ?2, ?3, ?4)",
                    params![session_id, msg.id, created_ns, payload],
                )
                .map_err(sqlite_io_err)?;
                tx.execute(
                    "INSERT INTO sessions (id, created_at_ns, last_message_ns, message_count, summary) \
                     VALUES (?1, ?2, ?2, 1, ?3) \
                     ON CONFLICT(id) DO UPDATE SET \
                       last_message_ns = MAX(sessions.last_message_ns, excluded.last_message_ns), \
                       message_count = sessions.message_count + 1, \
                       summary = COALESCE(sessions.summary, excluded.summary)",
                    params![session_id, created_ns, default_summary],
                )
                .map_err(sqlite_io_err)?;
                tx.commit().map_err(sqlite_io_err)?;
                Ok(())
            })
            .await
            .map_err(join_io_err)?
        })
    }

    fn load(&self, session: &SessionId) -> BoxFuture<'_, Result<Vec<Message>, StorageError>> {
        let conn = self.read_conn();
        let session_id = session.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || -> Result<Vec<Message>, StorageError> {
                let guard = conn
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut stmt = guard
                    .prepare(
                        "SELECT payload_json FROM messages WHERE session_id = ?1 ORDER BY id ASC",
                    )
                    .map_err(sqlite_io_err)?;
                let rows = stmt
                    .query_map(params![session_id], |r| r.get::<_, String>(0))
                    .map_err(sqlite_io_err)?;
                let mut out = Vec::new();
                for row in rows {
                    let raw = row.map_err(sqlite_io_err)?;
                    let msg: Message = serde_json::from_str(&raw)
                        .map_err(|e| StorageError::Corrupted(e.to_string()))?;
                    out.push(msg);
                }
                Ok(out)
            })
            .await
            .map_err(join_io_err)?
        })
    }

    fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionListItem>, StorageError>> {
        let conn = self.read_conn();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || -> Result<Vec<SessionListItem>, StorageError> {
                let guard = conn
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut stmt = guard
                    .prepare(
                        "SELECT id, created_at_ns, last_message_ns, message_count, summary \
                         FROM sessions WHERE message_count > 0 ORDER BY last_message_ns DESC",
                    )
                    .map_err(sqlite_io_err)?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, Option<String>>(4)?,
                        ))
                    })
                    .map_err(sqlite_io_err)?;
                let mut out = Vec::new();
                for row in rows {
                    let (id, created_ns, last_ns, count, summary) = row.map_err(sqlite_io_err)?;
                    out.push(SessionListItem {
                        id,
                        created_at: ns_to_ts(created_ns),
                        last_message_at: ns_to_ts(last_ns),
                        message_count: usize::try_from(count.max(0)).unwrap_or(0),
                        summary,
                    });
                }
                Ok(out)
            })
            .await
            .map_err(join_io_err)?
        })
    }

    fn delete(&self, session: &SessionId) -> BoxFuture<'_, Result<(), StorageError>> {
        let conn = Arc::clone(&self.conn);
        let session_id = session.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || -> Result<(), StorageError> {
                let mut guard = conn
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let tx = guard.transaction().map_err(sqlite_io_err)?;
                tx.execute(
                    "DELETE FROM messages WHERE session_id = ?1",
                    params![session_id],
                )
                .map_err(sqlite_io_err)?;
                tx.execute(
                    "DELETE FROM events WHERE session_id = ?1",
                    params![session_id],
                )
                .map_err(sqlite_io_err)?;
                tx.execute(
                    "DELETE FROM snapshots WHERE session_id = ?1",
                    params![session_id],
                )
                .map_err(sqlite_io_err)?;
                tx.execute(
                    "DELETE FROM session_tasks WHERE session_id = ?1",
                    params![session_id],
                )
                .map_err(sqlite_io_err)?;
                tx.execute("DELETE FROM sessions WHERE id = ?1", params![session_id])
                    .map_err(sqlite_io_err)?;
                tx.commit().map_err(sqlite_io_err)?;
                Ok(())
            })
            .await
            .map_err(join_io_err)?
        })
    }

    fn update_summary(
        &self,
        session: &SessionId,
        summary: &str,
    ) -> BoxFuture<'_, Result<(), StorageError>> {
        let conn = Arc::clone(&self.conn);
        let session_id = session.clone();
        let summary = summary.to_string();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || -> Result<(), StorageError> {
                let guard = conn
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard
                    .execute(
                        "UPDATE sessions SET summary = ?1 WHERE id = ?2 AND title_locked = 0",
                        params![summary, session_id],
                    )
                    .map_err(sqlite_io_err)?;
                Ok(())
            })
            .await
            .map_err(join_io_err)?
        })
    }

    fn set_title(
        &self,
        session: &SessionId,
        title: &str,
    ) -> BoxFuture<'_, Result<(), StorageError>> {
        let store = self.clone();
        let session_id = session.clone();
        let title = title.to_string();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let _ = store.set_session_title_sync(&session_id, &title, true)?;
                Ok(())
            })
            .await
            .map_err(join_io_err)?
        })
    }
}

impl EventStore for SqliteStore {
    fn append(
        &self,
        session: &SessionId,
        record: EventRecord,
    ) -> BoxFuture<'_, Result<(), StorageError>> {
        let conn = Arc::clone(&self.conn);
        let session_id = session.clone();
        Box::pin(async move {
            let payload = serde_json::to_string(&record)
                .map_err(|e| StorageError::Serialize(e.to_string()))?;
            let seq_i64 = i64::try_from(record.seq)
                .map_err(|_| StorageError::Corrupted("event seq overflow".into()))?;
            let ts_ns = ts_to_ns(record.timestamp);
            let schema_ver = i64::from(record.schema_version);
            tokio::task::spawn_blocking(move || -> Result<(), StorageError> {
                let mut guard = conn
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let tx = guard.transaction().map_err(sqlite_io_err)?;
                let max_seq: Option<i64> = tx
                    .query_row(
                        "SELECT MAX(seq) FROM events WHERE session_id = ?1",
                        params![session_id],
                        |r| r.get(0),
                    )
                    .map_err(sqlite_io_err)?;
                if let Some(last) = max_seq
                    && seq_i64 <= last
                {
                    return Err(StorageError::Corrupted(format!(
                        "event seq {seq_i64} is not greater than persisted tail seq {last}"
                    )));
                }
                tx.execute(
                    "INSERT INTO events (session_id, seq, timestamp_ns, schema_version, payload_json) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![session_id, seq_i64, ts_ns, schema_ver, payload],
                )
                .map_err(sqlite_io_err)?;
                tx.commit().map_err(sqlite_io_err)?;
                Ok(())
            })
            .await
            .map_err(join_io_err)?
        })
    }

    fn load(&self, session: &SessionId) -> BoxFuture<'_, Result<Vec<EventRecord>, StorageError>> {
        self.load_after(session, 0)
    }

    fn load_after(
        &self,
        session: &SessionId,
        after_seq: u64,
    ) -> BoxFuture<'_, Result<Vec<EventRecord>, StorageError>> {
        let conn = self.read_conn();
        let session_id = session.clone();
        let after_i64 = i64::try_from(after_seq).unwrap_or(i64::MAX);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || -> Result<Vec<EventRecord>, StorageError> {
                let guard = conn
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut stmt = guard
                    .prepare(
                        "SELECT payload_json FROM events \
                         WHERE session_id = ?1 AND seq > ?2 ORDER BY seq ASC",
                    )
                    .map_err(sqlite_io_err)?;
                let rows = stmt
                    .query_map(params![session_id, after_i64], |r| r.get::<_, String>(0))
                    .map_err(sqlite_io_err)?;
                let mut out = Vec::new();
                for row in rows {
                    let raw = row.map_err(sqlite_io_err)?;
                    let rec: EventRecord = serde_json::from_str(&raw)
                        .map_err(|e| StorageError::Corrupted(e.to_string()))?;
                    out.push(rec);
                }
                Ok(out)
            })
            .await
            .map_err(join_io_err)?
        })
    }

    fn next_seq(&self, session: &SessionId) -> BoxFuture<'_, Result<u64, StorageError>> {
        let conn = self.read_conn();
        let session_id = session.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || -> Result<u64, StorageError> {
                let guard = conn
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let max_seq: Option<i64> = guard
                    .query_row(
                        "SELECT MAX(seq) FROM events WHERE session_id = ?1",
                        params![session_id],
                        |r| r.get(0),
                    )
                    .map_err(sqlite_io_err)?;
                let next = max_seq.map_or(1, |m| u64::try_from(m.max(0)).unwrap_or(0) + 1);
                Ok(next)
            })
            .await
            .map_err(join_io_err)?
        })
    }

    fn delete(&self, session: &SessionId) -> BoxFuture<'_, Result<(), StorageError>> {
        let conn = Arc::clone(&self.conn);
        let session_id = session.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || -> Result<(), StorageError> {
                let guard = conn
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard
                    .execute(
                        "DELETE FROM events WHERE session_id = ?1",
                        params![session_id],
                    )
                    .map_err(sqlite_io_err)?;
                Ok(())
            })
            .await
            .map_err(join_io_err)?
        })
    }
}

impl SnapshotStore for SqliteStore {
    fn load(
        &self,
        session: &SessionId,
    ) -> BoxFuture<'_, Result<Option<SessionSnapshot>, StorageError>> {
        let conn = self.read_conn();
        let session_id = session.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || -> Result<Option<SessionSnapshot>, StorageError> {
                let guard = conn
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let raw: Option<String> = guard
                    .query_row(
                        "SELECT payload_json FROM snapshots WHERE session_id = ?1",
                        params![session_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(sqlite_io_err)?;
                match raw {
                    Some(json) => serde_json::from_str(&json)
                        .map(Some)
                        .map_err(|e| StorageError::Corrupted(e.to_string())),
                    None => Ok(None),
                }
            })
            .await
            .map_err(join_io_err)?
        })
    }

    fn save(&self, snapshot: SessionSnapshot) -> BoxFuture<'_, Result<(), StorageError>> {
        let conn = Arc::clone(&self.conn);
        Box::pin(async move {
            let payload = serde_json::to_string(&snapshot)
                .map_err(|e| StorageError::Serialize(e.to_string()))?;
            let seq_i64 = i64::try_from(snapshot.seq).unwrap_or(i64::MAX);
            let taken_ns = ts_to_ns(snapshot.taken_at);
            let schema_ver = i64::from(snapshot.schema_version);
            tokio::task::spawn_blocking(move || -> Result<(), StorageError> {
                let guard = conn
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard
                    .execute(
                        "INSERT INTO snapshots (session_id, seq, taken_at_ns, schema_version, payload_json) \
                         VALUES (?1, ?2, ?3, ?4, ?5) \
                         ON CONFLICT(session_id) DO UPDATE SET \
                           seq = excluded.seq, \
                           taken_at_ns = excluded.taken_at_ns, \
                           schema_version = excluded.schema_version, \
                           payload_json = excluded.payload_json",
                        params![snapshot.session_id, seq_i64, taken_ns, schema_ver, payload],
                    )
                    .map_err(sqlite_io_err)?;
                Ok(())
            })
            .await
            .map_err(join_io_err)?
        })
    }

    fn delete(&self, session: &SessionId) -> BoxFuture<'_, Result<(), StorageError>> {
        let conn = Arc::clone(&self.conn);
        let session_id = session.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || -> Result<(), StorageError> {
                let guard = conn
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard
                    .execute(
                        "DELETE FROM snapshots WHERE session_id = ?1",
                        params![session_id],
                    )
                    .map_err(sqlite_io_err)?;
                Ok(())
            })
            .await
            .map_err(join_io_err)?
        })
    }
}

impl AuditSink for SqliteStore {
    fn record(&self, rec: AuditRecord) -> BoxFuture<'_, Result<(), StorageError>> {
        let conn = Arc::clone(&self.conn);
        Box::pin(async move {
            let kind = serde_json::to_string(&rec.kind)
                .map_err(|e| StorageError::Serialize(e.to_string()))?;
            let ts_ns = ts_to_ns(rec.ts);
            tokio::task::spawn_blocking(move || -> Result<(), StorageError> {
                let guard = conn
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard
                    .execute(
                        "INSERT INTO audit_log (ts_ns, session_id, kind, tool, decision, detail) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![ts_ns, rec.session, kind, rec.tool, rec.decision, rec.detail],
                    )
                    .map_err(sqlite_io_err)?;
                Ok(())
            })
            .await
            .map_err(join_io_err)?
        })
    }
}
