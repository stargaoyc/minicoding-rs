//! Storage Trait 与模型 re-export（核心仅定义抽象契约，SQLite WAL 后端与重放实现位于 `minicoding-store`）。

mod event;
mod snapshot;
mod task;
mod r#trait;

pub use event::{
    EventRecord, EventStore, NoopEventStore, PersistedEvent, SCHEMA_VERSION, try_persist,
};
pub use snapshot::{
    NoopSnapshotStore, SNAPSHOT_INTERVAL, SessionSnapshot, SessionState, SnapshotStore,
};
pub use task::{TaskPatch, TaskStore, apply_task_patch, dedup_extend, has_task_cycle};
pub use r#trait::{
    AtomicSessionOutbox, AuditKind, AuditRecord, AuditSink, NoopAudit, SessionListItem, Storage,
    StorageError,
};
