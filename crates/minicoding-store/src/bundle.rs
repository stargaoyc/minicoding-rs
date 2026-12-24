//! 统一存储装配工厂（`StorageBundle`）：唯一必选 SQLite WAL + FTS5 持久化后端。
//!
//! 热路径彻底移除历史 JSONL 目录回退；旧 JSONL 会话仅通过显式一次性命令
//! `minicoding session migrate` 幂等迁入 `state.db`。

use crate::SqliteStore;
use minicoding_core::config::StorageBackend;
use minicoding_core::model::{Message, SessionId};
use minicoding_core::storage::{
    AtomicSessionOutbox, AuditSink, EventRecord, EventStore, SessionListItem, SessionSnapshot,
    SnapshotStore, Storage, StorageError,
};
use std::sync::Arc;

/// 统一存储四件套（`Storage` + `EventStore` + `SnapshotStore` + `AuditSink`，单一 SQLite WAL 后端）。
#[derive(Clone)]
pub struct StorageBundle {
    inner: Arc<SqliteStore>,
}

impl std::fmt::Debug for StorageBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageBundle")
            .field("backend", &"sqlite")
            .finish()
    }
}

impl StorageBundle {
    /// 返回必选默认存储后端（恒为 [`StorageBackend::Sqlite`]）。
    #[must_use]
    pub const fn default_backend() -> StorageBackend {
        StorageBackend::Sqlite
    }

    /// 打开默认路径下的必选 SQLite WAL 存储包（`~/.minicoding/state.db`）。
    ///
    /// # Errors
    /// 路径解析失败或数据库打开失败时返回 `StorageError`。
    pub fn open_default(_backend: StorageBackend) -> Result<Self, StorageError> {
        let db_path = minicoding_core::paths::state_db_path()?;
        Self::open_sqlite(&db_path)
    }

    /// 打开纯内存 SQLite WAL + FTS5 存储包（供 `minicoding exec --ephemeral` 与只读 `review` 临时无痕执行使用，零落盘）。
    ///
    /// # Errors
    /// 内存 SQLite 初始化失败时返回 `StorageError`。
    pub fn in_memory() -> Result<Self, StorageError> {
        let store = SqliteStore::in_memory()?;
        Ok(Self {
            inner: Arc::new(store),
        })
    }

    /// 显式打开 SQLite WAL 存储包。
    ///
    /// # Errors
    /// 数据库打开失败时返回 `StorageError`。
    pub fn open_sqlite(db_path: &camino::Utf8Path) -> Result<Self, StorageError> {
        let store = SqliteStore::open(db_path)?;
        Ok(Self {
            inner: Arc::new(store),
        })
    }

    /// 恒为 SQLite WAL 存储包。
    #[must_use]
    pub const fn is_sqlite(&self) -> bool {
        true
    }

    /// 返回当前存储包的可读后端标签（用于日志与诊断）。
    #[must_use]
    pub const fn backend_label(&self) -> &'static str {
        "sqlite"
    }

    #[must_use]
    pub fn storage(&self) -> Arc<dyn Storage> {
        Arc::clone(&self.inner) as Arc<dyn Storage>
    }

    #[must_use]
    pub fn event_store(&self) -> Arc<dyn EventStore> {
        Arc::clone(&self.inner) as Arc<dyn EventStore>
    }

    #[must_use]
    pub fn snapshot_store(&self) -> Arc<dyn SnapshotStore> {
        Arc::clone(&self.inner) as Arc<dyn SnapshotStore>
    }

    #[must_use]
    pub fn audit_sink(&self) -> Arc<dyn AuditSink> {
        Arc::clone(&self.inner) as Arc<dyn AuditSink>
    }

    /// 返回底层 [`crate::SqliteStore`] 句柄（供 `memory_fts` 全文检索与 `auto_memories` 复用）。
    #[must_use]
    pub fn sqlite_store(&self) -> Option<Arc<SqliteStore>> {
        Some(Arc::clone(&self.inner))
    }

    /// 返回单事务原子 Outbox。
    #[must_use]
    pub fn atomic_outbox(&self) -> Option<Arc<dyn AtomicSessionOutbox>> {
        Some(Arc::clone(&self.inner) as Arc<dyn AtomicSessionOutbox>)
    }

    /// 同步加载指定会话消息。
    ///
    /// # Errors
    /// 存储读取或反序列化失败时返回 `StorageError`。
    pub fn load_messages_sync(&self, session: &SessionId) -> Result<Vec<Message>, StorageError> {
        self.inner.load_messages_sync(session)
    }

    /// 同步列出会话元数据。
    ///
    /// # Errors
    /// 数据库读取失败时返回 `StorageError`。
    pub fn list_sessions_sync(&self) -> Result<Vec<SessionListItem>, StorageError> {
        self.inner.list_sessions_sync()
    }

    /// 同步加载指定会话事件流。
    ///
    /// # Errors
    /// 事件流读取失败时返回 `StorageError`。
    pub fn load_events_sync(&self, session: &SessionId) -> Result<Vec<EventRecord>, StorageError> {
        self.inner.load_events_sync(session)
    }

    /// 同步加载指定会话快照。
    ///
    /// # Errors
    /// 快照读取失败时返回 `StorageError`。
    pub fn load_snapshot_sync(
        &self,
        session: &SessionId,
    ) -> Result<Option<SessionSnapshot>, StorageError> {
        self.inner.load_snapshot_sync(session)
    }

    /// 同步分叉会话消息到新会话 ID。
    ///
    /// # Errors
    /// 写入失败时返回 `StorageError`。
    pub fn fork_session_sync(
        &self,
        new_session_id: &SessionId,
        messages: &[Message],
    ) -> Result<(), StorageError> {
        self.inner.fork_session_sync(new_session_id, messages)
    }

    /// 同步删除会话。
    ///
    /// # Errors
    /// 删除失败时返回 `StorageError`。
    pub fn delete_session_sync(&self, session: &SessionId) -> Result<(), StorageError> {
        self.inner.delete_session_sync(session)
    }

    /// 同步按天数清理过期历史会话（`dry_run = true` 仅预览不删除），返回受影响的会话 ID 列表。
    ///
    /// # Errors
    /// 查询或删除失败时返回 `StorageError`。
    pub fn prune_sessions_older_than_sync(
        &self,
        days: u64,
        dry_run: bool,
    ) -> Result<Vec<SessionId>, StorageError> {
        self.inner.prune_sessions_older_than_sync(days, dry_run)
    }
}
