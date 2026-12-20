//! SQLite WAL + FTS5 单一真相源存储后端（RFC-001 Phase 3）。
//!
//! 统一承载 `Storage`、`EventStore`、`SnapshotStore`、`AuditSink` 四大核心契约，
//! 并内置 FTS5 虚拟表用于长期/自动记忆与历史消息的原生全文检索。

mod migrate;

pub use migrate::{MigrationReport, migrate_jsonl_to_sqlite};

use camino::Utf8Path;
use minicoding_core::model::{Message, Role, SessionId};
use minicoding_core::provider::BoxFuture;
use minicoding_core::storage::{
    AuditRecord, AuditSink, EventRecord, EventStore, SessionListItem, SessionSnapshot,
    SnapshotStore, Storage, StorageError,
};
use rusqlite::{Connection, OptionalExtension, params};
use std::sync::{Arc, Mutex};
use time::OffsetDateTime;

const SCHEMA_SQL: &str = r"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;

CREATE TABLE IF NOT EXISTS sessions (
    id              TEXT PRIMARY KEY,
    created_at_ns   INTEGER NOT NULL,
    last_message_ns INTEGER NOT NULL,
    message_count   INTEGER NOT NULL DEFAULT 0,
    summary         TEXT
);
CREATE INDEX IF NOT EXISTS idx_sessions_last_message ON sessions (last_message_ns DESC);

CREATE TABLE IF NOT EXISTS messages (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id          TEXT NOT NULL,
    msg_id              TEXT NOT NULL,
    created_at_ns       INTEGER NOT NULL,
    payload_json        TEXT NOT NULL,
    parent_id           TEXT,
    checkpoint_tree_sha TEXT
);
CREATE INDEX IF NOT EXISTS idx_messages_session ON messages (session_id, id);

CREATE TABLE IF NOT EXISTS events (
    session_id      TEXT NOT NULL,
    seq             INTEGER NOT NULL,
    timestamp_ns    INTEGER NOT NULL,
    schema_version  INTEGER NOT NULL,
    payload_json    TEXT NOT NULL,
    PRIMARY KEY (session_id, seq)
);

CREATE TABLE IF NOT EXISTS snapshots (
    session_id      TEXT PRIMARY KEY,
    seq             INTEGER NOT NULL,
    taken_at_ns     INTEGER NOT NULL,
    schema_version  INTEGER NOT NULL,
    payload_json    TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS audit_log (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ns           INTEGER NOT NULL,
    session_id      TEXT NOT NULL,
    kind            TEXT NOT NULL,
    tool            TEXT,
    decision        TEXT,
    detail          TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_audit_session ON audit_log (session_id, id);

CREATE TABLE IF NOT EXISTS auto_memories (
    topic       TEXT PRIMARY KEY,
    category    TEXT NOT NULL,
    content     TEXT NOT NULL,
    confidence  REAL NOT NULL,
    updated_ns  INTEGER NOT NULL,
    source      TEXT
);

CREATE TABLE IF NOT EXISTS memory_docs (
    doc_id      TEXT PRIMARY KEY,
    category    TEXT NOT NULL,
    topic       TEXT NOT NULL,
    raw_content TEXT NOT NULL
);

CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(
    doc_id UNINDEXED,
    category,
    topic,
    content
);
";

/// FTS5 记忆全文检索命中项。
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryHit {
    pub doc_id: String,
    pub category: String,
    pub topic: String,
    pub content: String,
    /// SQLite `bm25()` 分值（越小相关性越高）。
    pub score: f64,
}

/// 基于单库 SQLite WAL 的统一存储实现。
///
/// 所有数据库访问通过 `tokio::task::spawn_blocking` 执行，避免阻塞异步 worker 线程。
#[derive(Clone)]
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
    /// 最近一次同步到 `memory_fts` 的语料 SHA-256 指纹，未变更时跳过全量写事务（O(1) 零盘写）。
    memory_corpus_hash: Arc<Mutex<Option<[u8; 32]>>>,
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteStore").finish_non_exhaustive()
    }
}

impl SqliteStore {
    /// 打开或创建磁盘 SQLite 数据库（启用 WAL 模式并在 Unix 下收紧为 `0600` 权限）。
    ///
    /// # Errors
    /// 目录创建失败、数据库打开失败或 schema 初始化失败时返回 `StorageError`。
    pub fn open(path: &Utf8Path) -> Result<Self, StorageError> {
        if let Some(parent) = path.parent()
            && !parent.as_str().is_empty()
        {
            std::fs::create_dir_all(parent.as_std_path())?;
        }
        let conn = Connection::open(path.as_std_path()).map_err(sqlite_io_err)?;
        conn.execute_batch(SCHEMA_SQL).map_err(sqlite_io_err)?;
        ensure_session_tree_columns(&conn)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perm = std::fs::Permissions::from_mode(0o600);
            let _ = std::fs::set_permissions(path.as_std_path(), perm.clone());
            for suffix in ["-wal", "-shm"] {
                let sidecar = format!("{path}{suffix}");
                let sidecar_path = std::path::Path::new(&sidecar);
                if sidecar_path.exists() {
                    let _ = std::fs::set_permissions(sidecar_path, perm.clone());
                }
            }
        }
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            memory_corpus_hash: Arc::new(Mutex::new(None)),
        })
    }

    /// 创建纯内存 SQLite 数据库（用于契约测试与无盘运行）。
    ///
    /// # Errors
    /// SQLite 内存库初始化失败时返回 `StorageError`。
    pub fn in_memory() -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory().map_err(sqlite_io_err)?;
        conn.execute_batch(SCHEMA_SQL).map_err(sqlite_io_err)?;
        ensure_session_tree_columns(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            memory_corpus_hash: Arc::new(Mutex::new(None)),
        })
    }

    /// 写入或更新 FTS5 记忆索引条目（按 `doc_id` 幂等替换）。
    ///
    /// # Errors
    /// 数据库事务写入失败时返回 `StorageError`。
    pub fn upsert_memory_doc(
        &self,
        doc_id: &str,
        category: &str,
        topic: &str,
        content: &str,
    ) -> Result<(), StorageError> {
        let indexed_topic = space_cjk_for_fts(topic);
        let indexed_content = space_cjk_for_fts(content);
        let mut conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = conn.transaction().map_err(sqlite_io_err)?;
        tx.execute(
            "INSERT OR REPLACE INTO memory_docs (doc_id, category, topic, raw_content) \
             VALUES (?1, ?2, ?3, ?4)",
            params![doc_id, category, topic, content],
        )
        .map_err(sqlite_io_err)?;
        tx.execute("DELETE FROM memory_fts WHERE doc_id = ?1", params![doc_id])
            .map_err(sqlite_io_err)?;
        tx.execute(
            "INSERT INTO memory_fts (doc_id, category, topic, content) VALUES (?1, ?2, ?3, ?4)",
            params![doc_id, category, indexed_topic, indexed_content],
        )
        .map_err(sqlite_io_err)?;
        tx.commit().map_err(sqlite_io_err)?;
        *self
            .memory_corpus_hash
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        Ok(())
    }

    /// 仅当语料指纹变化时单事务替换 `memory_docs` 与 `memory_fts`（未变更直接返回 `Ok(false)`，零 SQLite 写放大）。
    ///
    /// # Errors
    /// 数据库事务写入失败时返回 `StorageError`。
    pub fn replace_memory_corpus_if_changed(
        &self,
        fingerprint: [u8; 32],
        docs: &[(String, String, String, String)],
    ) -> Result<bool, StorageError> {
        if *self
            .memory_corpus_hash
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            == Some(fingerprint)
        {
            return Ok(false);
        }
        self.replace_memory_corpus(docs)?;
        *self
            .memory_corpus_hash
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(fingerprint);
        Ok(true)
    }

    /// 单事务全量替换 `memory_docs` 与 `memory_fts` 语料（供 `AutoMemory` + `long_term` 同步检索，消除陈旧条目）。
    ///
    /// # Errors
    /// 数据库事务写入失败时返回 `StorageError`。
    pub fn replace_memory_corpus(
        &self,
        docs: &[(String, String, String, String)],
    ) -> Result<(), StorageError> {
        let mut conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = conn.transaction().map_err(sqlite_io_err)?;
        tx.execute("DELETE FROM memory_docs", [])
            .map_err(sqlite_io_err)?;
        tx.execute("DELETE FROM memory_fts", [])
            .map_err(sqlite_io_err)?;
        for (doc_id, category, topic, raw_content) in docs {
            let indexed_topic = space_cjk_for_fts(topic);
            let indexed_content = space_cjk_for_fts(raw_content);
            tx.execute(
                "INSERT INTO memory_docs (doc_id, category, topic, raw_content) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![doc_id, category, topic, raw_content],
            )
            .map_err(sqlite_io_err)?;
            tx.execute(
                "INSERT INTO memory_fts (doc_id, category, topic, content) VALUES (?1, ?2, ?3, ?4)",
                params![doc_id, category, indexed_topic, indexed_content],
            )
            .map_err(sqlite_io_err)?;
        }
        tx.commit().map_err(sqlite_io_err)?;
        Ok(())
    }

    /// 使用 SQLite FTS5 `MATCH` 与 `bm25()` 检索记忆条目（返回无损原文并按分数升序 + `doc_id` 稳定排序）。
    ///
    /// # Errors
    /// 查询执行失败时返回 `StorageError`。
    pub fn search_memory(&self, query: &str, limit: usize) -> Result<Vec<MemoryHit>, StorageError> {
        let trimmed = query.trim();
        if trimmed.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let fts_query = sanitize_fts_query(trimmed);
        if fts_query.is_empty() {
            return Ok(Vec::new());
        }
        let lim = i64::try_from(limit).unwrap_or(i64::MAX);
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn
            .prepare(
                "SELECT f.doc_id, COALESCE(d.category, f.category), COALESCE(d.topic, f.topic), \
                        COALESCE(d.raw_content, f.content), bm25(memory_fts) AS score \
                 FROM memory_fts f \
                 LEFT JOIN memory_docs d ON d.doc_id = f.doc_id \
                 WHERE memory_fts MATCH ?1 \
                 ORDER BY score ASC, f.doc_id ASC LIMIT ?2",
            )
            .map_err(sqlite_io_err)?;
        let rows = stmt
            .query_map(params![fts_query, lim], |row| {
                Ok(MemoryHit {
                    doc_id: row.get(0)?,
                    category: row.get(1)?,
                    topic: row.get(2)?,
                    content: row.get(3)?,
                    score: row.get(4)?,
                })
            })
            .map_err(sqlite_io_err)?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item.map_err(sqlite_io_err)?);
        }
        Ok(out)
    }

    /// 从 `state.db::auto_memories` 加载全部自动记忆条目（按更新时间升序，单一真相源）。
    ///
    /// # Errors
    /// SQLite 查询失败时返回 `StorageError`。
    pub fn load_auto_memories(&self) -> Result<Vec<crate::memory::auto::AutoEntry>, StorageError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn
            .prepare(
                "SELECT topic, category, content, confidence, updated_ns, source \
                 FROM auto_memories ORDER BY updated_ns ASC, topic ASC",
            )
            .map_err(sqlite_io_err)?;
        let rows = stmt
            .query_map([], |row| {
                let topic: String = row.get(0)?;
                let category_raw: String = row.get(1)?;
                let content: String = row.get(2)?;
                let confidence: f64 = row.get(3)?;
                let updated_ns: i64 = row.get(4)?;
                let source: Option<String> = row.get(5)?;
                Ok(crate::memory::auto::AutoEntry {
                    topic,
                    content,
                    confidence,
                    updated: ns_to_ts(updated_ns),
                    category: crate::memory::auto::AutoCategory::from_str_lossy(&category_raw),
                    source,
                })
            })
            .map_err(sqlite_io_err)?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item.map_err(sqlite_io_err)?);
        }
        Ok(out)
    }

    /// 单事务替换 `state.db::auto_memories` 全部条目（`AutoMemory` 淘汰/更新后的原子持久化）。
    ///
    /// # Errors
    /// SQLite 事务写入失败时返回 `StorageError`。
    pub fn replace_auto_memories(
        &self,
        entries: &[crate::memory::auto::AutoEntry],
    ) -> Result<(), StorageError> {
        let mut conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = conn.transaction().map_err(sqlite_io_err)?;
        tx.execute("DELETE FROM auto_memories", [])
            .map_err(sqlite_io_err)?;
        for e in entries {
            tx.execute(
                "INSERT INTO auto_memories (topic, category, content, confidence, updated_ns, source) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    e.topic,
                    e.category.as_str(),
                    e.content,
                    e.confidence,
                    ts_to_ns(e.updated),
                    e.source,
                ],
            )
            .map_err(sqlite_io_err)?;
        }
        tx.commit().map_err(sqlite_io_err)?;
        Ok(())
    }

    /// 清空 `state.db::auto_memories` 全部条目。
    ///
    /// # Errors
    /// SQLite 写入失败时返回 `StorageError`。
    pub fn clear_auto_memories(&self) -> Result<(), StorageError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute("DELETE FROM auto_memories", [])
            .map_err(sqlite_io_err)?;
        Ok(())
    }

    pub(crate) fn conn(&self) -> &Arc<Mutex<Connection>> {
        &self.conn
    }

    /// 同步加载指定会话全部消息（供 CLI 启动期恢复与 fork 使用）。
    ///
    /// # Errors
    /// SQLite 查询或 JSON 反序列化失败时返回 `StorageError`。
    pub fn load_messages_sync(&self, session: &SessionId) -> Result<Vec<Message>, StorageError> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = guard
            .prepare("SELECT payload_json FROM messages WHERE session_id = ?1 ORDER BY id ASC")
            .map_err(sqlite_io_err)?;
        let rows = stmt
            .query_map(params![session], |r| r.get::<_, String>(0))
            .map_err(sqlite_io_err)?;
        let mut out = Vec::new();
        for row in rows {
            let raw = row.map_err(sqlite_io_err)?;
            let msg: Message =
                serde_json::from_str(&raw).map_err(|e| StorageError::Corrupted(e.to_string()))?;
            out.push(msg);
        }
        Ok(out)
    }

    /// 同步列出会话元数据（按最后消息时间倒序）。
    ///
    /// # Errors
    /// SQLite 查询失败时返回 `StorageError`。
    pub fn list_sessions_sync(&self) -> Result<Vec<SessionListItem>, StorageError> {
        let guard = self
            .conn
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
    }

    /// 同步加载指定会话全部持久化事件（按 `seq` 升序）。
    ///
    /// # Errors
    /// SQLite 查询或反序列化失败时返回 `StorageError`。
    pub fn load_events_sync(&self, session: &SessionId) -> Result<Vec<EventRecord>, StorageError> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = guard
            .prepare("SELECT payload_json FROM events WHERE session_id = ?1 ORDER BY seq ASC")
            .map_err(sqlite_io_err)?;
        let rows = stmt
            .query_map(params![session], |r| r.get::<_, String>(0))
            .map_err(sqlite_io_err)?;
        let mut out = Vec::new();
        for row in rows {
            let raw = row.map_err(sqlite_io_err)?;
            let rec: EventRecord =
                serde_json::from_str(&raw).map_err(|e| StorageError::Corrupted(e.to_string()))?;
            out.push(rec);
        }
        Ok(out)
    }

    /// 同步加载指定会话最近快照。
    ///
    /// # Errors
    /// SQLite 查询或反序列化失败时返回 `StorageError`。
    pub fn load_snapshot_sync(
        &self,
        session: &SessionId,
    ) -> Result<Option<SessionSnapshot>, StorageError> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let raw: Option<String> = guard
            .query_row(
                "SELECT payload_json FROM snapshots WHERE session_id = ?1",
                params![session],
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
    }

    /// 同步分叉会话：单事务批量复制消息至 `new_session_id`。
    ///
    /// # Errors
    /// 序列化或数据库事务失败时返回 `StorageError`。
    pub fn fork_session_sync(
        &self,
        new_session_id: &SessionId,
        messages: &[Message],
    ) -> Result<(), StorageError> {
        if messages.is_empty() {
            return Ok(());
        }
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction().map_err(sqlite_io_err)?;
        let first_ns = ts_to_ns(messages[0].created_at);
        let mut last_ns = first_ns;
        let mut summary: Option<String> = None;
        for msg in messages {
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
                params![new_session_id, msg.id, ns, payload],
            )
            .map_err(sqlite_io_err)?;
        }
        let count = i64::try_from(messages.len()).unwrap_or(i64::MAX);
        tx.execute(
            "INSERT INTO sessions (id, created_at_ns, last_message_ns, message_count, summary) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![new_session_id, first_ns, last_ns, count, summary],
        )
        .map_err(sqlite_io_err)?;
        tx.commit().map_err(sqlite_io_err)?;
        Ok(())
    }

    /// 同步删除会话及其关联的消息、事件流与快照（单事务原子清理）。
    ///
    /// # Errors
    /// 数据库事务失败时返回 `StorageError`。
    pub fn delete_session_sync(&self, session: &SessionId) -> Result<(), StorageError> {
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction().map_err(sqlite_io_err)?;
        tx.execute(
            "DELETE FROM messages WHERE session_id = ?1",
            params![session],
        )
        .map_err(sqlite_io_err)?;
        tx.execute("DELETE FROM events WHERE session_id = ?1", params![session])
            .map_err(sqlite_io_err)?;
        tx.execute(
            "DELETE FROM snapshots WHERE session_id = ?1",
            params![session],
        )
        .map_err(sqlite_io_err)?;
        tx.execute("DELETE FROM sessions WHERE id = ?1", params![session])
            .map_err(sqlite_io_err)?;
        tx.commit().map_err(sqlite_io_err)?;
        Ok(())
    }

    /// 清理早于 `days` 天无活动的过期会话（支持 `dry_run` 仅预览不删除；单事务原子清理消息/事件/快照/会话）。
    ///
    /// # Errors
    /// 数据库查询或事务提交失败时返回 `StorageError`。
    pub fn prune_sessions_older_than_sync(
        &self,
        days: u64,
        dry_run: bool,
    ) -> Result<Vec<SessionId>, StorageError> {
        let cutoff = OffsetDateTime::now_utc()
            - time::Duration::seconds(
                i64::try_from(days.saturating_mul(86_400)).unwrap_or(i64::MAX),
            );
        let cutoff_ns = ts_to_ns(cutoff);
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let expired: Vec<SessionId> = {
            let mut stmt = guard
                .prepare("SELECT id FROM sessions WHERE last_message_ns < ?1 ORDER BY last_message_ns ASC")
                .map_err(sqlite_io_err)?;
            let rows = stmt
                .query_map(params![cutoff_ns], |r| r.get::<_, String>(0))
                .map_err(sqlite_io_err)?;
            let mut ids = Vec::new();
            for row in rows {
                ids.push(row.map_err(sqlite_io_err)?);
            }
            ids
        };
        if dry_run || expired.is_empty() {
            return Ok(expired);
        }
        let tx = guard.transaction().map_err(sqlite_io_err)?;
        for sid in &expired {
            tx.execute("DELETE FROM messages WHERE session_id = ?1", params![sid])
                .map_err(sqlite_io_err)?;
            tx.execute("DELETE FROM events WHERE session_id = ?1", params![sid])
                .map_err(sqlite_io_err)?;
            tx.execute("DELETE FROM snapshots WHERE session_id = ?1", params![sid])
                .map_err(sqlite_io_err)?;
            tx.execute("DELETE FROM sessions WHERE id = ?1", params![sid])
                .map_err(sqlite_io_err)?;
        }
        tx.commit().map_err(sqlite_io_err)?;
        Ok(expired)
    }

    /// 执行 WAL checkpoint 并截断 `-wal` 文件，确保主库文件包含全部已提交事务（供备份前调用）。
    ///
    /// # Errors
    /// SQLite 执行 checkpoint 失败时返回 `StorageError`。
    pub fn checkpoint_truncate(&self) -> Result<(), StorageError> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(sqlite_io_err)?;
        Ok(())
    }

    /// 原子事务 Outbox（`Database.effect` 模式）：在单事务内同时持久化消息（含会话树 `parent_id` 与
    /// `checkpoint_tree_sha`）、更新 `sessions` 计数并追加事件流，仅在 `tx.commit()` 成功后返回，
    /// 由调用方通过 [`TransactionEffects::flush`] 统一向外发射事件，杜绝事务回滚/崩溃导致的撕裂。
    ///
    /// # Errors
    /// 序列化失败、事件序号不单调或数据库事务失败时返回 `StorageError`。
    pub fn append_message_and_event_atomic(
        &self,
        session: &SessionId,
        msg: &Message,
        parent_id: Option<&str>,
        checkpoint_tree_sha: Option<&str>,
        record: EventRecord,
    ) -> BoxFuture<'_, Result<(), StorageError>> {
        let conn = Arc::clone(&self.conn);
        let session_id = session.clone();
        let msg = msg.clone();
        let parent = parent_id.map(str::to_string);
        let tree_sha = checkpoint_tree_sha.map(str::to_string);
        Box::pin(async move {
            let msg_payload =
                serde_json::to_string(&msg).map_err(|e| StorageError::Serialize(e.to_string()))?;
            let ev_payload = serde_json::to_string(&record)
                .map_err(|e| StorageError::Serialize(e.to_string()))?;
            let created_ns = ts_to_ns(msg.created_at);
            let default_summary = if matches!(msg.role, Role::User) {
                let text = msg.text();
                (!text.is_empty()).then(|| text.chars().take(80).collect::<String>())
            } else {
                None
            };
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
                    "INSERT INTO messages (session_id, msg_id, created_at_ns, payload_json, parent_id, checkpoint_tree_sha) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![session_id, msg.id, created_ns, msg_payload, parent, tree_sha],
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
                tx.execute(
                    "INSERT INTO events (session_id, seq, timestamp_ns, schema_version, payload_json) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![session_id, seq_i64, ts_ns, schema_ver, ev_payload],
                )
                .map_err(sqlite_io_err)?;
                tx.commit().map_err(sqlite_io_err)?;
                Ok(())
            })
            .await
            .map_err(join_io_err)?
        })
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

/// 事务提交后副作用分发器（OpenCode `Database.effect` 模式）：
/// 收集事务期间产生的内存事件，仅在持久化提交成功后经 [`Self::flush`] 统一发射；
/// 若事务失败或提前 drop，所有待发副作用自动丢弃。
#[derive(Default)]
pub struct TransactionEffects {
    callbacks: Vec<Box<dyn FnOnce() + Send>>,
}

impl std::fmt::Debug for TransactionEffects {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransactionEffects")
            .field("pending", &self.callbacks.len())
            .finish()
    }
}

impl TransactionEffects {
    /// 创建空副作用收集器。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记一条仅在事务提交成功后执行的副作用回调。
    pub fn on_commit<F>(&mut self, f: F)
    where
        F: FnOnce() + Send + 'static,
    {
        self.callbacks.push(Box::new(f));
    }

    /// 事务提交成功后按序触发所有已登记副作用。
    pub fn flush(self) {
        for cb in self.callbacks {
            cb();
        }
    }
}

/// 幂等补齐旧 SQLite 库的 Session Tree 列（`parent_id` 与 `checkpoint_tree_sha`）。
fn ensure_session_tree_columns(conn: &Connection) -> Result<(), StorageError> {
    let mut stmt = conn
        .prepare("PRAGMA table_info(messages)")
        .map_err(sqlite_io_err)?;
    let existing: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(sqlite_io_err)?
        .filter_map(Result::ok)
        .collect();
    if !existing.iter().any(|c| c == "parent_id") {
        conn.execute("ALTER TABLE messages ADD COLUMN parent_id TEXT", [])
            .map_err(sqlite_io_err)?;
    }
    if !existing.iter().any(|c| c == "checkpoint_tree_sha") {
        conn.execute(
            "ALTER TABLE messages ADD COLUMN checkpoint_tree_sha TEXT",
            [],
        )
        .map_err(sqlite_io_err)?;
    }
    Ok(())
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
        let conn = Arc::clone(&self.conn);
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
        let conn = Arc::clone(&self.conn);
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
                        "UPDATE sessions SET summary = ?1 WHERE id = ?2",
                        params![summary, session_id],
                    )
                    .map_err(sqlite_io_err)?;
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
        let conn = Arc::clone(&self.conn);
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
        let conn = Arc::clone(&self.conn);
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
        let conn = Arc::clone(&self.conn);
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

#[allow(clippy::needless_pass_by_value)]
pub(crate) fn sqlite_io_err(e: rusqlite::Error) -> StorageError {
    StorageError::Io(std::io::Error::other(e.to_string()))
}

#[allow(clippy::needless_pass_by_value)]
fn join_io_err(e: tokio::task::JoinError) -> StorageError {
    StorageError::Io(std::io::Error::other(e.to_string()))
}

pub(crate) fn ts_to_ns(ts: OffsetDateTime) -> i64 {
    i64::try_from(ts.unix_timestamp_nanos()).unwrap_or(0)
}

fn ns_to_ts(ns: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ns)).unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

/// 将任意用户输入安全转为 FTS5 词项查询（防特殊符号语法错误，并对 CJK 逐字拆分避免整句漏检）。
fn sanitize_fts_query(raw: &str) -> String {
    let mut terms: Vec<String> = Vec::new();
    let mut ascii_word = String::new();
    for ch in raw.chars() {
        if is_cjk_char(ch) {
            if !ascii_word.is_empty() {
                terms.push(format!("\"{ascii_word}\""));
                ascii_word.clear();
            }
            terms.push(format!("\"{ch}\""));
        } else if ch.is_alphanumeric() || ch == '_' {
            ascii_word.push(ch);
        } else if !ascii_word.is_empty() {
            terms.push(format!("\"{ascii_word}\""));
            ascii_word.clear();
        }
    }
    if !ascii_word.is_empty() {
        terms.push(format!("\"{ascii_word}\""));
    }
    terms.join(" OR ")
}

/// 在 CJK 字符两侧补空格以便 FTS5 `unicode61` 逐字建索引，同时保留英文/数字词完整。
fn space_cjk_for_fts(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 2);
    for ch in text.chars() {
        if is_cjk_char(ch) {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
            out.push(ch);
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{4E00}'..='\u{9FFF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{AC00}'..='\u{D7AF}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use minicoding_core::storage::{AuditKind, PersistedEvent, SessionState};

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
}
