//! # minicoding-store
//!
//! 统一持久化与记忆存储层（合并自原 `minicoding-storage` 与 `minicoding-memory`）：
//! - 会话日志、事件流、快照与审计日志（必选 SQLite WAL+FTS5 核心 + 纯只读历史 JSONL 迁移读取器 + 导出器，`StorageBundle`）；
//! - 长期记忆、Auto Memory、会话摘要、`AGENTS.md` 分层加载与 `SKILL.md` 技能存储。

mod audit;
mod bundle;
mod checkpoint;
mod export;
mod legacy_jsonl;
mod lock;
pub mod memory;
mod replay;
pub mod sqlite;

pub use audit::FileAuditSink;
pub use bundle::StorageBundle;
pub use checkpoint::ShadowGitCheckpointStore;
pub use export::{ExportFormat, export_session_jsonl, export_session_md};
pub use legacy_jsonl::LegacyJsonlReader;
pub use lock::SessionLock;
pub use memory::{
    AutoCategory, AutoMemory, AutoMemoryContributor, DiskSkillStore, LongTermMemory,
    MemoryRetrieval, MemoryStore, ProjectDocLoader, ProjectDocLoaderImpl, SessionSummarizerImpl,
    auto, auto_contributor, find_project_doc, find_repo_root, global_agents_path, inject,
    inject_auto_memory, inject_memory, inject_project_doc, inject_project_doc_sync, long_term,
    project_doc, retrieval, session_sum, skills,
};
pub use replay::{ReplayError, ReplayedSession, replay_session_state, session_from_messages};
pub use sqlite::{
    MemoryHit, MigrationReport, SqliteStore, TransactionEffects, migrate_jsonl_to_sqlite,
};
