//! 统一存储装配工厂（`StorageBundle`）：按 [`StorageBackend`] 构造 JSONL 或 SQLite WAL 后端。
//!
//! 让 CLI、SDK 与 Server 共用同一套后端选择逻辑与启动期同步读取接口，避免调用侧分散 `cfg(feature = "sqlite")` 分支。

use crate::{FileAuditSink, JsonlEventStore, JsonlSnapshotStore, JsonlStorage};
use camino::Utf8PathBuf;
use minicoding_core::config::StorageBackend;
use minicoding_core::model::{Message, SessionId};
use minicoding_core::storage::{
    AtomicSessionOutbox, AuditSink, EventRecord, EventStore, SessionListItem, SessionSnapshot,
    SnapshotStore, Storage, StorageError,
};
use std::sync::Arc;

enum BackendKind {
    Jsonl {
        storage: Arc<JsonlStorage>,
        event_store: Arc<JsonlEventStore>,
        snapshot_store: Arc<JsonlSnapshotStore>,
        audit: Arc<FileAuditSink>,
    },
    #[cfg(feature = "sqlite")]
    Sqlite(Arc<crate::SqliteStore>),
}

/// 统一存储四件套（`Storage` + `EventStore` + `SnapshotStore` + `AuditSink`）。
#[derive(Clone)]
pub struct StorageBundle {
    inner: Arc<BackendKind>,
}

impl std::fmt::Debug for StorageBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self.inner.as_ref() {
            BackendKind::Jsonl { .. } => "jsonl",
            #[cfg(feature = "sqlite")]
            BackendKind::Sqlite(_) => "sqlite",
        };
        f.debug_struct("StorageBundle")
            .field("backend", &kind)
            .finish()
    }
}

impl StorageBundle {
    /// 返回当前编译特性下的默认存储后端（启用 `sqlite` 时默认 `Sqlite`，否则回退 `Jsonl`）。
    #[must_use]
    pub const fn default_backend() -> StorageBackend {
        #[cfg(feature = "sqlite")]
        {
            StorageBackend::Sqlite
        }
        #[cfg(not(feature = "sqlite"))]
        {
            StorageBackend::Jsonl
        }
    }

    /// 按 `backend` 构造默认路径下的存储包（读取 `minicoding_core::paths`）。
    ///
    /// 启用 `sqlite` feature 时，SQLite WAL (`state.db`) 为唯一主持久化写后端；
    /// 若旧配置显式指定 `storage.backend = "jsonl"`，记录弃用告警并收口至 SQLite WAL
    /// （历史 JSONL 会话通过 [`Self::open_legacy_jsonl_readonly`] 只读导入，导出走 `export_session_jsonl`）。
    /// 未编译 `sqlite` feature 时安全降级至 JSONL 兜底。
    ///
    /// # Errors
    /// 路径解析失败或数据库打开失败时返回 `StorageError`。
    pub fn open_default(backend: StorageBackend) -> Result<Self, StorageError> {
        match backend {
            StorageBackend::Jsonl => {
                #[cfg(feature = "sqlite")]
                {
                    tracing::warn!(
                        "storage.backend = \"jsonl\" is deprecated for primary writes (read-only migration/export only); routing to SQLite WAL state.db"
                    );
                    let db_path = minicoding_core::paths::state_db_path()?;
                    Self::open_sqlite(&db_path)
                }
                #[cfg(not(feature = "sqlite"))]
                {
                    Self::open_legacy_jsonl_readonly()
                }
            }
            StorageBackend::Sqlite => {
                #[cfg(feature = "sqlite")]
                {
                    let db_path = minicoding_core::paths::state_db_path()?;
                    Self::open_sqlite(&db_path)
                }
                #[cfg(not(feature = "sqlite"))]
                {
                    tracing::warn!(
                        "sqlite feature disabled in this build; falling back to legacy JSONL storage"
                    );
                    Self::open_legacy_jsonl_readonly()
                }
            }
        }
    }

    /// 显式打开默认路径下的历史 JSONL 存储包（仅用于只读列表合并、按需迁移导入与导出）。
    ///
    /// # Errors
    /// 默认路径解析失败时返回 `StorageError`。
    pub fn open_legacy_jsonl_readonly() -> Result<Self, StorageError> {
        let sessions_dir = minicoding_core::paths::sessions_dir()?;
        let audit_path = minicoding_core::paths::audit_log_path()?;
        Ok(Self::jsonl(sessions_dir, audit_path))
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

    /// 显式打开 SQLite WAL 存储包（未启用 `sqlite` feature 时 fail-closed 报错）。
    ///
    /// # Errors
    /// 未编译 `sqlite` feature 或数据库打开失败时返回 `StorageError`。
    pub fn open_sqlite(db_path: &camino::Utf8Path) -> Result<Self, StorageError> {
        #[cfg(feature = "sqlite")]
        {
            let store = crate::SqliteStore::open(db_path)?;
            Ok(Self {
                inner: Arc::new(BackendKind::Sqlite(Arc::new(store))),
            })
        }
        #[cfg(not(feature = "sqlite"))]
        {
            let _ = db_path;
            Err(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "storage.backend = \"sqlite\" requires building with `--features sqlite`",
            )))
        }
    }

    /// 返回当前存储包的实际后端类型（`Sqlite` 或 `Jsonl`）。
    #[must_use]
    pub fn backend(&self) -> StorageBackend {
        match self.inner.as_ref() {
            BackendKind::Jsonl { .. } => StorageBackend::Jsonl,
            #[cfg(feature = "sqlite")]
            BackendKind::Sqlite(_) => StorageBackend::Sqlite,
        }
    }

    #[must_use]
    pub fn storage(&self) -> Arc<dyn Storage> {
        match self.inner.as_ref() {
            BackendKind::Jsonl { storage, .. } => Arc::clone(storage) as Arc<dyn Storage>,
            #[cfg(feature = "sqlite")]
            BackendKind::Sqlite(s) => Arc::clone(s) as Arc<dyn Storage>,
        }
    }

    #[must_use]
    pub fn event_store(&self) -> Arc<dyn EventStore> {
        match self.inner.as_ref() {
            BackendKind::Jsonl { event_store, .. } => {
                Arc::clone(event_store) as Arc<dyn EventStore>
            }
            #[cfg(feature = "sqlite")]
            BackendKind::Sqlite(s) => Arc::clone(s) as Arc<dyn EventStore>,
        }
    }

    #[must_use]
    pub fn snapshot_store(&self) -> Arc<dyn SnapshotStore> {
        match self.inner.as_ref() {
            BackendKind::Jsonl { snapshot_store, .. } => {
                Arc::clone(snapshot_store) as Arc<dyn SnapshotStore>
            }
            #[cfg(feature = "sqlite")]
            BackendKind::Sqlite(s) => Arc::clone(s) as Arc<dyn SnapshotStore>,
        }
    }

    #[must_use]
    pub fn audit_sink(&self) -> Arc<dyn AuditSink> {
        match self.inner.as_ref() {
            BackendKind::Jsonl { audit, .. } => Arc::clone(audit) as Arc<dyn AuditSink>,
            #[cfg(feature = "sqlite")]
            BackendKind::Sqlite(s) => Arc::clone(s) as Arc<dyn AuditSink>,
        }
    }

    /// 返回底层 [`crate::SqliteStore`] 句柄（仅 SQLite 后端可用，供 `memory_fts` 全文检索复用）。
    #[cfg(feature = "sqlite")]
    #[must_use]
    pub fn sqlite_store(&self) -> Option<Arc<crate::SqliteStore>> {
        match self.inner.as_ref() {
            BackendKind::Jsonl { .. } => None,
            BackendKind::Sqlite(s) => Some(Arc::clone(s)),
        }
    }

    /// 返回单事务原子 Outbox（仅 SQLite 后端支持；JSONL 后端返回 `None`）。
    #[must_use]
    pub fn atomic_outbox(&self) -> Option<Arc<dyn AtomicSessionOutbox>> {
        match self.inner.as_ref() {
            BackendKind::Jsonl { .. } => None,
            #[cfg(feature = "sqlite")]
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
            #[cfg(feature = "sqlite")]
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
            #[cfg(feature = "sqlite")]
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
            #[cfg(feature = "sqlite")]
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
            #[cfg(feature = "sqlite")]
            BackendKind::Sqlite(s) => s.load_snapshot_sync(session),
        }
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
        match self.inner.as_ref() {
            BackendKind::Jsonl { storage, .. } => {
                storage.fork_session_sync(new_session_id, messages)
            }
            #[cfg(feature = "sqlite")]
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
            #[cfg(feature = "sqlite")]
            BackendKind::Sqlite(s) => s.delete_session_sync(session),
        }
    }
}
