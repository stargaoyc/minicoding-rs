//! 工作区文件差异与撤销报告数据结构（供 `ShadowGitCheckpointStore` 与前端 Diff DTO 共享）。

use camino::Utf8PathBuf;
use serde::{Deserialize, Serialize};

/// 操作 id（关联触发该批改动的检查点 / turn）。
pub type OpId = String;

/// 单个文件的改动记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FileChange {
    /// 整文件写入。`before` 为 `None` 表示新建。
    Written {
        path: Utf8PathBuf,
        before: Option<Vec<u8>>,
        after: Vec<u8>,
    },
    /// 局部编辑（保留 before/after 全文供差异展示）。
    Edited {
        path: Utf8PathBuf,
        before: Vec<u8>,
        after: Vec<u8>,
    },
    /// 文件删除。
    Deleted { path: Utf8PathBuf, content: Vec<u8> },
    /// 新建文件。
    Created { path: Utf8PathBuf, content: Vec<u8> },
}

impl FileChange {
    /// 文件路径。
    #[must_use]
    pub fn path(&self) -> &Utf8PathBuf {
        match self {
            Self::Written { path, .. }
            | Self::Edited { path, .. }
            | Self::Deleted { path, .. }
            | Self::Created { path, .. } => path,
        }
    }

    /// 改动后的内容。
    #[must_use]
    pub fn after_content(&self) -> &[u8] {
        match self {
            Self::Written { after, .. } | Self::Edited { after, .. } => after,
            Self::Created { content, .. } => content,
            Self::Deleted { .. } => &[],
        }
    }
}

/// `/undo` 结果报告。
#[derive(Debug, Clone, Default)]
pub struct UndoReport {
    /// 实际撤销的步数。
    pub undone_entries: usize,
    /// 成功恢复的文件路径。
    pub restored_files: Vec<Utf8PathBuf>,
    /// 未恢复的文件路径与错误原因描述。
    pub failed_files: Vec<(Utf8PathBuf, String)>,
}

/// `/diff` 单条记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffEntry {
    pub op_id: OpId,
    pub prompt_snippet: String,
    pub files: Vec<FileChange>,
}
