//! 统一存储装配工厂（`StorageBundle`）：以 SQLite WAL + FTS5 为必选核心持久化后端（RFC-0008）。
//!
//! 历史 JSONL 目录仅通过 [`StorageBundle::open_legacy_jsonl_readonly`] 提供只读迁移导入与
//! 列表兼容合并；导出统一由 `export_session_jsonl` / `export_session_md` 负责。

use crate::{FileAuditSink, JsonlEventStore, JsonlSnapshotStore, JsonlStorage, SqliteStore};
use camino::Utf8PathBuf;
use minicoding_core::config::StorageBackend;
use minicoding_core::model::{Message, SessionId};
use minicoding_core::storage::{
    AtomicSessionOutbox, AuditSink, EventRecord, EventStore, SessionListItem, SessionSnapshot,
    SnapshotStore, Storage, StorageError,
};
use std::sync::{Arc, Once};

enum BackendKind {
    Jsonl {
        storage: Arc<JsonlStorage>,
        event_store: Arc<JsonlEventStore>,
        snapshot_store: Arc<JsonlSnapshotStore>,
        audit: Arc<FileAuditSink>,
    },
    Sqlite(Arc<SqliteStore>),
}

/// 统一存储四件套（`Storage` + `EventStore` + `SnapshotStore` + `AuditSink`）。
#[derive(Clone)]
pub struct StorageBundle {
    inner: Arc<BackendKind>,
}

impl std::fmt::Debug for StorageBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self.inner.as_ref() {
            BackendKind::Jsonl { .. } => "jsonl-legacy",
            BackendKind::Sqlite(_) => "sqlite",
        };
        f.debug_struct("StorageBundle")
            .field("backend", &kind)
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
    /// 若旧配置显式指定 `storage.backend = "jsonl"`，进程内单次提示弃用并收口至 SQLite WAL
    /// （历史 JSONL 会话通过 [`Self::open_legacy_jsonl_readonly`] 只读导入，导出走 `export_session_jsonl`）。
    ///
    /// # Errors
    /// 路径解析失败或数据库打开失败时返回 `StorageError`。
    pub fn open_default(backend: StorageBackend) -> Result<Self, StorageError> {
        if matches!(backend, StorageBackend::Jsonl) {
            static WARNED_JSONL_DEPRECATED: Once = Once::new();
            WARNED_JSONL_DEPRECATED.call_once(|| {
                tracing::warn!(
                    "storage.backend = \"jsonl\" is deprecated for primary writes (read-only migration/export only); routing to SQLite WAL state.db"
                );
            });
        }
        let db_path = minicoding_core::paths::state_db_path()?;
        Self::open_sqlite(&db_path)
    }

    /// 打开纯内存 SQLite WAL + FTS5 存储包（供 `minicoding exec --ephemeral` 临时无痕执行使用，零落盘）。
    ///
    /// # Errors
    /// 内存 SQLite 初始化失败时返回 `StorageError`。
    pub fn in_memory() -> Result<Self, StorageError> {
        let store = SqliteStore::in_memory()?;
        Ok(Self {
            inner: Arc::new(BackendKind::Sqlite(Arc::new(store))),
        })
    }

    /// 显式打开默认路径下的历史 JSONL 存储包（仅用于只读列表合并、按需迁移导入与导出）。
    ///
    /// 若历史 `sessions/` 目录不存在，直接返回 `NotFound` 而绝不创建空目录（零磁盘副作用）。
    ///
    /// # Errors
    /// 默认路径解析失败或历史 JSONL 目录不存在时返回 `StorageError`。
    pub fn open_legacy_jsonl_readonly() -> Result<Self, StorageError> {
        let sessions_dir = minicoding_core::paths::sessions_dir()?;
        if !sessions_dir.as_std_path().is_dir() {
            return Err(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "legacy sessions directory does not exist",
            )));
        }
        let audit_path = minicoding_core::paths::audit_log_path()?;
        Ok(Self {
            inner: Arc::new(BackendKind::Jsonl {
                storage: Arc::new(JsonlStorage::open_readonly(sessions_dir.clone())),
                event_store: Arc::new(JsonlEventStore::open_readonly(sessions_dir.clone())),
                snapshot_store: Arc::new(JsonlSnapshotStore::open_readonly(sessions_dir)),
                audit: Arc::new(FileAuditSink::new(audit_path)),
            }),
        })
    }

    /// 显式构造 JSONL 存储包。
    #[must_use]
    pub fn jsonl(sessions_dir: Utf8PathBuf, audit_path: Utf8PathBuf) -> Self {
        Self {
            inner: Arc::new(BackendKind::Jsonl {
                storage: Arc::new(JsonlStorage::new(sessions_dir.clone())),
                event_store: Arc::new(JsonlEventStore::new(sessions_dir.clone())),
                snapshot_store: Arc::new(JsonlSnapshotStore::new(sessions_dir)),
                audit: Arc::new(FileAuditSink::new(audit_path)),
            }),
        }
    }

    /// 显式打开 SQLite WAL 存储包。
    ///
    /// # Errors
    /// 数据库打开失败时返回 `StorageError`。
    pub fn open_sqlite(db_path: &camino::Utf8Path) -> Result<Self, StorageError> {
        let store = SqliteStore::open(db_path)?;
        Ok(Self {
            inner: Arc::new(BackendKind::Sqlite(Arc::new(store))),
        })
    }

    /// 返回当前存储包的实际后端类型（`Sqlite` 或历史只读 `Jsonl`）。
    #[must_use]
    pub fn backend(&self) -> StorageBackend {
        match self.inner.as_ref() {
            BackendKind::Jsonl { .. } => StorageBackend::Jsonl,
            BackendKind::Sqlite(_) => StorageBackend::Sqlite,
        }
    }

    #[must_use]
    pub fn storage(&self) -> Arc<dyn Storage> {
        match self.inner.as_ref() {
            BackendKind::Jsonl { storage, .. } => Arc::clone(storage) as Arc<dyn Storage>,
            BackendKind::Sqlite(s) => Arc::clone(s) as Arc<dyn Storage>,
        }
    }

    #[must_use]
    pub fn event_store(&self) -> Arc<dyn EventStore> {
        match self.inner.as_ref() {
            BackendKind::Jsonl { event_store, .. } => {
                Arc::clone(event_store) as Arc<dyn EventStore>
            }
            BackendKind::Sqlite(s) => Arc::clone(s) as Arc<dyn EventStore>,
        }
    }

    #[must_use]
    pub fn snapshot_store(&self) -> Arc<dyn SnapshotStore> {
        match self.inner.as_ref() {
            BackendKind::Jsonl { snapshot_store, .. } => {
                Arc::clone(snapshot_store) as Arc<dyn SnapshotStore>
            }
            BackendKind::Sqlite(s) => Arc::clone(s) as Arc<dyn SnapshotStore>,
        }
    }

    #[must_use]
    pub fn audit_sink(&self) -> Arc<dyn AuditSink> {
        match self.inner.as_ref() {
            BackendKind::Jsonl { audit, .. } => Arc::clone(audit) as Arc<dyn AuditSink>,
            BackendKind::Sqlite(s) => Arc::clone(s) as Arc<dyn AuditSink>,
        }
    }

    /// 返回底层 [`crate::SqliteStore`] 句柄（供 `memory_fts` 全文检索与 `auto_memories` 复用）。
    #[must_use]
    pub fn sqlite_store(&self) -> Option<Arc<SqliteStore>> {
        match self.inner.as_ref() {
            BackendKind::Jsonl { .. } => None,
            BackendKind::Sqlite(s) => Some(Arc::clone(s)),
        }
    }

    /// 返回单事务原子 Outbox（仅 SQLite 后端支持；历史只读 JSONL 句柄返回 `None`）。
    #[must_use]
    pub fn atomic_outbox(&self) -> Option<Arc<dyn AtomicSessionOutbox>> {
        match self.inner.as_ref() {
            BackendKind::Jsonl { .. } => None,
            BackendKind::Sqlite(s) => Some(Arc::clone(s) as Arc<dyn AtomicSessionOutbox>),
        }
    }

    /// 同步加载指定会话消息。
    ///
    /// # Errors
    /// 存储读取或反序列化失败时返回 `StorageError`。
    pub fn load_messages_sync(&self, session: &SessionId) -> Result<Vec<Message>, StorageError> {
        match self.inner.as_ref() {
            BackendKind::Jsonl { storage, .. } => storage.load_messages_sync(session),
            BackendKind::Sqlite(s) => s.load_messages_sync(session),
        }
    }

    /// 同步列出会话元数据。
    ///
    /// # Errors
    /// 索引/数据库读取失败时返回 `StorageError`。
    pub fn list_sessions_sync(&self) -> Result<Vec<SessionListItem>, StorageError> {
        match self.inner.as_ref() {
            BackendKind::Jsonl { storage, .. } => storage.list_sessions_sync(),
            BackendKind::Sqlite(s) => s.list_sessions_sync(),
        }
    }

    /// 同步加载指定会话事件流。
    ///
    /// # Errors
    /// 事件流读取失败时返回 `StorageError`。
    pub fn load_events_sync(&self, session: &SessionId) -> Result<Vec<EventRecord>, StorageError> {
        match self.inner.as_ref() {
            BackendKind::Jsonl { event_store, .. } => event_store.load_events_sync(session),
            BackendKind::Sqlite(s) => s.load_events_sync(session),
        }
    }

    /// 同步加载指定会话快照。
    ///
    /// # Errors
    /// 快照读取失败时返回 `StorageError`。
    pub fn load_snapshot_sync(
        &self,
        session: &SessionId,
    ) -> Result<Option<SessionSnapshot>, StorageError> {
        match self.inner.as_ref() {
            BackendKind::Jsonl { snapshot_store, .. } => snapshot_store.load_sync(session),
            BackendKind::Sqlite(s) => s.load_snapshot_sync(session),
        }
    }

    /// 同步分叉会话消息到新会话 ID（仅 SQLite 主库支持写入；历史 JSONL 只读句柄拒绝写入）。
    ///
    /// # Errors
    /// 写入失败或对只读 JSONL 句柄写入时返回 `StorageError`。
    pub fn fork_session_sync(
        &self,
        new_session_id: &SessionId,
        messages: &[Message],
    ) -> Result<(), StorageError> {
        match self.inner.as_ref() {
            BackendKind::Jsonl { .. } => Err(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::ReadOnlyFilesystem,
                "legacy JSONL storage is read-only; fork sessions into SQLite state.db instead",
            ))),
            BackendKind::Sqlite(s) => s.fork_session_sync(new_session_id, messages),
        }
    }

    /// 同步删除会话（同时清理消息、事件流与快照）。
    ///
    /// # Errors
    /// 删除失败时返回 `StorageError`。
    pub fn delete_session_sync(&self, session: &SessionId) -> Result<(), StorageError> {
        match self.inner.as_ref() {
            BackendKind::Jsonl {
                storage,
                event_store,
                snapshot_store,
                ..
            } => {
                storage.delete_session_sync(session)?;
                let _ = event_store.delete_events_sync(session);
                let _ = snapshot_store.delete_sync(session);
                Ok(())
            }
            BackendKind::Sqlite(s) => s.delete_session_sync(session),
        }
    }

    /// 同步清理早于指定天数的历史会话（仅 SQLite 主库支持，`dry_run` 可先预览待清理清单）。
    ///
    /// # Errors
    /// 查询或事务失败时返回 `StorageError`。
    pub fn prune_sessions_older_than_sync(
        &self,
        days: u64,
        dry_run: bool,
    ) -> Result<Vec<SessionId>, StorageError> {
        match self.inner.as_ref() {
            BackendKind::Jsonl { .. } => Ok(Vec::new()),
            BackendKind::Sqlite(s) => s.prune_sessions_older_than_sync(days, dry_run),
        }
    }
}
