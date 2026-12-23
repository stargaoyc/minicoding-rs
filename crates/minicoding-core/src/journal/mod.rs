//! 工作区检查点与差异数据类型（由 `ShadowGitCheckpointStore` 单一引擎承载 `/undo`、`/rewind` 与 `/workspace/diff`）。

mod checkpoint;
mod trait_def;

pub use checkpoint::{
    CheckpointId, CheckpointRecord, CheckpointStore, NoopCheckpointStore, RewindMode, RewindReport,
};
pub use trait_def::{DiffEntry, FileChange, OpId, UndoReport};

/// 检查点/工作区撤销错误（复用 `model::JournalError`）。
pub type JournalError = crate::model::JournalError;
