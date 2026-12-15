//! # minicoding-store
//!
//! 统一持久化与记忆存储层（合并自原 `minicoding-storage` 与 `minicoding-memory`）：
//! - 会话日志、事件流、快照与 0600 审计日志（JSONL 与可选 SQLite WAL+FTS5 双后端，`StorageBundle`）；
//! - 长期记忆、Auto Memory、会话摘要、`AGENTS.md` 分层加载与 `SKILL.md` 技能存储。

mod audit;
mod bundle;
mod checkpoint;
mod event_store;
mod export;
mod index;
mod jsonl;
mod lock;
pub mod memory;
mod replay;
mod snapshot_store;
#[cfg(feature = "sqlite")]
pub mod sqlite;

pub use audit::FileAuditSink;
pub use bundle::StorageBundle;
pub use checkpoint::ShadowGitCheckpointStore;
pub use event_store::JsonlEventStore;
pub use export::{ExportFormat, export_session_jsonl, export_session_md};
pub use index::{SessionIndex, SessionIndexEntry};
pub use jsonl::JsonlStorage;
pub use lock::SessionLock;
pub use memory::{
    AutoCategory, AutoMemory, AutoMemoryContributor, DiskSkillStore, LongTermMemory, MemoryIndex,
    MemoryRetrieval, MemoryStore, ProjectDocLoader, ProjectDocLoaderImpl, SearchResult,
    SessionSummarizerImpl, auto, auto_contributor, find_project_doc, find_repo_root,
    global_agents_path, inject, inject_auto_memory, inject_memory, inject_project_doc,
    inject_project_doc_sync, long_term, project_doc, retrieval, session_sum, skills, vector,
};
pub use replay::{ReplayError, ReplayedSession, replay_session_state, session_from_messages};
pub use snapshot_store::JsonlSnapshotStore;
#[cfg(feature = "sqlite")]
pub use sqlite::{
    MemoryHit, MigrationReport, SqliteStore, TransactionEffects, migrate_jsonl_to_sqlite,
};
