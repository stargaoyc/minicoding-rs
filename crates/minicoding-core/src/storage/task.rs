//! 会话任务存储契约（`TaskStore` / `TaskPatch`）与 C-31 状态机/成环校验单一事实来源。
//!
//! 下沉至 `minicoding-core::storage` 以支持依赖倒置：`minicoding-tools`（`task.*` 工具与
//! `InMemoryTaskStore`）与 `minicoding-store`（`SqliteTaskStore` 持久化实现）双向共享契约，
//! 零 L2 横向耦合。

use crate::model::{Task, TaskStatus, ToolError};
use crate::provider::BoxFuture;
use std::collections::HashMap;

/// 增量更新补丁（只更新非 `None` 字段，见 C-31）。
#[derive(Debug, Clone, Default)]
pub struct TaskPatch {
    pub status: Option<TaskStatus>,
    pub summary: Option<String>,
    /// 增量添加依赖边（本任务阻塞哪些 `task_id`），幂等。
    pub add_blocks: Option<Vec<String>>,
    /// 增量添加依赖边（本任务被哪些 `task_id` 阻塞），幂等。
    pub add_blocked_by: Option<Vec<String>>,
}

/// 任务存储抽象（`dyn` 兼容，方法返回 `BoxFuture`）。
///
/// 生产环境由 `minicoding-store::SqliteTaskStore` 持久化到 `state.db::session_tasks`，
/// 测试与 `--ephemeral` 无痕模式可使用 `minicoding-tools::InMemoryTaskStore`。
pub trait TaskStore: Send + Sync {
    /// 创建任务，返回新 `Task`（ULID 由 Runtime 生成，C-31）。
    fn create(&self, content: String) -> BoxFuture<'_, Result<Task, ToolError>>;
    /// 按 `task_id` 增量更新；伪造 id 返回 `NotFound`（C-31）。
    fn update(&self, task_id: String, patch: TaskPatch) -> BoxFuture<'_, Result<Task, ToolError>>;
    /// 列出任务（`filter` 为 `None` 返回全部）。
    fn list(&self, filter: Option<TaskStatus>) -> BoxFuture<'_, Vec<Task>>;
}

/// 在任务集合上校验并应用增量更新（C-31 状态迁移 + 终态摘要必填 + 依赖图成环检测）。
///
/// 供 `InMemoryTaskStore` 与 `SqliteTaskStore` 共同复用，保证两套实现行为 100% 一致。
///
/// # Errors
/// - 任务不存在返回 `ToolError::NotFound`；
/// - 状态非法跳跃/回退返回 `ToolError::InvalidStateTransition`；
/// - 终态缺少 `summary` 或引入依赖环返回 `ToolError::InvalidInput`。
pub fn apply_task_patch(
    tasks: &mut [Task],
    task_id: &str,
    patch: TaskPatch,
) -> Result<Task, ToolError> {
    let idx = tasks
        .iter()
        .position(|t| t.id == task_id)
        .ok_or_else(|| ToolError::NotFound(task_id.to_string()))?;

    // 1. 校验状态迁移（C-31：不可跳跃、不可回退）
    if let Some(target) = patch.status {
        if !tasks[idx].status.can_transition_to(target) {
            return Err(ToolError::InvalidStateTransition(format!(
                "cannot transition from {} to {}",
                tasks[idx].status.as_str(),
                target.as_str()
            )));
        }
        // Completed/Cancelled 必填 summary（本次提供或已有均可）
        if matches!(target, TaskStatus::Completed | TaskStatus::Cancelled)
            && patch.summary.is_none()
            && tasks[idx].summary.is_none()
        {
            return Err(ToolError::InvalidInput(format!(
                "summary required to transition to {}",
                target.as_str()
            )));
        }
    }

    // 2. 计算增量后的依赖边（幂等去重）
    let new_blocks = dedup_extend(&tasks[idx].blocks, patch.add_blocks.as_deref());
    let new_blocked_by = dedup_extend(&tasks[idx].blocked_by, patch.add_blocked_by.as_deref());

    // 3. 成环检测：以克隆图代入新边后 DFS（C-31）
    let mut prospective = tasks.to_vec();
    prospective[idx].blocks.clone_from(&new_blocks);
    prospective[idx].blocked_by.clone_from(&new_blocked_by);
    if has_task_cycle(&prospective) {
        return Err(ToolError::InvalidInput(
            "dependency cycle detected".to_string(),
        ));
    }

    // 4. 全部校验通过后提交（避免部分更新）
    let task = &mut tasks[idx];
    if let Some(summary) = patch.summary {
        task.summary = Some(summary);
    }
    if let Some(target) = patch.status {
        task.status = target;
    }
    task.blocks = new_blocks;
    task.blocked_by = new_blocked_by;
    task.touch();
    Ok(task.clone())
}

/// 将 `extra` 增量并入 `base`，幂等去重（重复添加不报错、不重复入图）。
#[must_use]
pub fn dedup_extend(base: &[String], extra: Option<&[String]>) -> Vec<String> {
    let mut out = base.to_vec();
    if let Some(ids) = extra {
        for id in ids {
            if !out.contains(id) {
                out.push(id.clone());
            }
        }
    }
    out
}

/// 检测任务依赖图是否有环（C-31）。
///
/// 图的边表示"必须先于"：`T.blocks` 含 `B` → `T` 先于 `B`（`T` 阻塞 `B`）；
/// `T.blocked_by` 含 `A` → `A` 先于 `T`。环即循环依赖（死锁），拒绝。
#[must_use]
pub fn has_task_cycle(tasks: &[Task]) -> bool {
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    for t in tasks {
        for b in &t.blocks {
            adj.entry(t.id.as_str()).or_default().push(b.as_str());
        }
        for a in &t.blocked_by {
            adj.entry(a.as_str()).or_default().push(t.id.as_str());
        }
    }
    // 三色 DFS：0=未访问，1=在路径上（灰），2=完成（黑）
    let mut color: HashMap<&str, u8> = tasks.iter().map(|t| (t.id.as_str(), 0)).collect();
    let starts: Vec<&str> = tasks.iter().map(|t| t.id.as_str()).collect();
    for &start in &starts {
        if color[start] != 0 {
            continue;
        }
        let mut stack: Vec<&str> = vec![start];
        while let Some(&node) = stack.last() {
            if color[node] == 0 {
                color.insert(node, 1);
            }
            let mut descend: Option<&str> = None;
            if let Some(neighbors) = adj.get(node) {
                for &n in neighbors {
                    match color.get(n).copied() {
                        Some(0) => {
                            descend = Some(n);
                            break;
                        }
                        Some(1) => return true,
                        _ => {}
                    }
                }
            }
            if let Some(n) = descend {
                stack.push(n);
            } else {
                color.insert(node, 2);
                stack.pop();
            }
        }
    }
    false
}
