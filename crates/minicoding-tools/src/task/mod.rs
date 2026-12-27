//! 任务管理工具（`task.create`/`task.update`/`task.list`，见 `design.md` §18）。
//!
//! 采用 Claude Code v2.1.142+ 的增量模型：按 `task_id` 创建/更新，状态机
//! `Pending → InProgress → Completed`/`Cancelled` 单向不可跳跃（C-31）。
//! 三个工具均属 `Task` 工具组，`SideEffect::None`（仅更新内存状态）。
//!
//! ## 任务存储
//!
//! `ToolContext` 不承载会话级可变状态，故任务列表由 [`TaskStore`] 抽象管理；
//! 默认实现 [`InMemoryTaskStore`] 持有 `tokio::sync::Mutex<Vec<Task>>`。Runtime
//! 可注入 `SessionMeta` 持久化实现（任务列表跨压缩保留，见 `design.md` §18.5）。

mod create;
mod list;
mod spawn;
mod update;

pub use create::TaskCreate;
pub use list::TaskList;
pub use spawn::{TaskSpawn, register_spawn_tool};
pub use update::TaskUpdate;

use minicoding_core::model::{Task, TaskStatus, ToolError};
use minicoding_core::provider::BoxFuture;
use minicoding_core::runtime::{Event, EventBus};
pub use minicoding_core::storage::{TaskPatch, TaskStore};
use minicoding_core::tool::ToolRegistry;
use std::sync::Arc;

/// 内存任务存储（默认实现，非持久化）。
///
/// 使用 `tokio::sync::Mutex`（见 AGENTS.md §2.4）；临界区内无 `await`，仅做
/// O(n) 校验与提交（n ≤ 20 任务）。持有可选 [`EventBus`]，在 `create`/`update`
/// 成功后广播 `Event::TaskUpdated`，供 UI 渲染任务面板。
pub struct InMemoryTaskStore {
    tasks: tokio::sync::Mutex<Vec<Task>>,
    events: Option<EventBus>,
}

impl Default for InMemoryTaskStore {
    fn default() -> Self {
        Self {
            tasks: tokio::sync::Mutex::new(Vec::new()),
            events: None,
        }
    }
}

impl InMemoryTaskStore {
    /// 创建空存储（不广播事件）。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 创建带事件总线的存储（`create`/`update` 成功后广播 `TaskUpdated`）。
    #[must_use]
    pub fn with_events(events: EventBus) -> Self {
        Self {
            tasks: tokio::sync::Mutex::new(Vec::new()),
            events: Some(events),
        }
    }
}

impl TaskStore for InMemoryTaskStore {
    fn create(&self, content: String) -> BoxFuture<'_, Result<Task, ToolError>> {
        Box::pin(async move {
            if content.trim().is_empty() {
                return Err(ToolError::InvalidInput(
                    "content must not be empty".to_string(),
                ));
            }
            let task = Task::new(content);
            let mut tasks = self.tasks.lock().await;
            tasks.push(task.clone());
            // 广播任务更新（无订阅者时静默丢弃）
            if let Some(bus) = &self.events {
                bus.emit(Event::TaskUpdated { task: task.clone() });
            }
            Ok(task)
        })
    }

    fn update(&self, task_id: String, patch: TaskPatch) -> BoxFuture<'_, Result<Task, ToolError>> {
        Box::pin(async move {
            let mut tasks = self.tasks.lock().await;
            let updated = minicoding_core::storage::apply_task_patch(&mut tasks, &task_id, patch)?;
            // 广播任务更新（无订阅者时静默丢弃）
            if let Some(bus) = &self.events {
                bus.emit(Event::TaskUpdated {
                    task: updated.clone(),
                });
            }
            Ok(updated)
        })
    }

    fn list(&self, filter: Option<TaskStatus>) -> BoxFuture<'_, Vec<Task>> {
        Box::pin(async move {
            let tasks = self.tasks.lock().await;
            match filter {
                Some(status) => tasks
                    .iter()
                    .filter(|t| t.status == status)
                    .cloned()
                    .collect(),
                None => tasks.clone(),
            }
        })
    }
}

/// 将当前任务列表自动渲染并原子同步至 `<workdir>/.minicoding/progress.md`（收口原 `progress.update` 重复工具）。
///
/// 安全约束：拒绝 `.minicoding` 或 `progress.md` 为符号链接（C-03），内容经 C-04 脱敏并截断至 `MAX_PROGRESS_BYTES`（8 KiB），
/// 使用 `write_private`（0600）原子落盘；失败仅记 debug 日志不阻塞任务状态流转。
pub(crate) async fn sync_tasks_to_progress(workdir: &camino::Utf8Path, store: &Arc<dyn TaskStore>) {
    let tasks = store.list(None).await;
    if tasks.is_empty() {
        return;
    }
    let workdir_owned = workdir.to_owned();
    let _ = tokio::task::spawn_blocking(move || {
        minicoding_core::prompt::contributors::progress::sync_tasks_to_progress(
            &workdir_owned,
            &tasks,
        );
    })
    .await;
}

/// 注册全部任务工具到 `registry`（使用调用方注入的 [`TaskStore`]，如 SQLite 持久化 `SqliteTaskStore`）。
pub fn register_task_tools_with_store(registry: &mut ToolRegistry, store: Arc<dyn TaskStore>) {
    registry.register(Arc::new(TaskCreate::new(store.clone())));
    registry.register(Arc::new(TaskUpdate::new(store.clone())));
    registry.register(Arc::new(TaskList::new(store)));
}

/// 注册全部任务工具到 `registry`（共享一个 `InMemoryTaskStore`）。
///
/// `events` 为 `Some` 时，存储在 `create`/`update` 成功后广播 `Event::TaskUpdated`，
/// 供 UI 渲染任务面板；为 `None` 时退化为无广播（单元测试场景）。
pub fn register_task_tools(registry: &mut ToolRegistry, events: Option<EventBus>) {
    let store: Arc<dyn TaskStore> = match events {
        Some(bus) => Arc::new(InMemoryTaskStore::with_events(bus)),
        None => Arc::new(InMemoryTaskStore::new()),
    };
    register_task_tools_with_store(registry, store);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_store() -> Arc<dyn TaskStore> {
        Arc::new(InMemoryTaskStore::new())
    }

    #[tokio::test]
    async fn create_returns_pending_task_with_id() {
        let store = make_store();
        let task = store.create("demo task".to_string()).await.unwrap();
        assert_eq!(task.status, TaskStatus::Pending);
        assert_eq!(task.id.len(), 26);
        assert!(task.blocks.is_empty(), "expected empty: task.blocks");
    }

    #[tokio::test]
    async fn create_rejects_empty_content() {
        let store = make_store();
        let err = store.create("   ".to_string()).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn update_forged_id_returns_not_found() {
        let store = make_store();
        let err = store
            .update("nonexistent".to_string(), TaskPatch::default())
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::NotFound(_)));
    }

    #[tokio::test]
    async fn state_machine_rejects_skip_and_backtrack() {
        let store = make_store();
        let task = store.create("t".to_string()).await.unwrap();
        // 跳跃 Pending -> Completed 失败
        let err = store
            .update(
                task.id.clone(),
                TaskPatch {
                    status: Some(TaskStatus::Completed),
                    summary: Some("done".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidStateTransition(_)));

        // Pending -> InProgress 成功
        store
            .update(
                task.id.clone(),
                TaskPatch {
                    status: Some(TaskStatus::InProgress),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // 回退 InProgress -> Pending 失败
        let err = store
            .update(
                task.id.clone(),
                TaskPatch {
                    status: Some(TaskStatus::Pending),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidStateTransition(_)));
    }

    #[tokio::test]
    async fn terminal_status_requires_summary() {
        let store = make_store();
        let task = store.create("t".to_string()).await.unwrap();
        store
            .update(
                task.id.clone(),
                TaskPatch {
                    status: Some(TaskStatus::InProgress),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        // Completed 缺 summary 失败
        let err = store
            .update(
                task.id.clone(),
                TaskPatch {
                    status: Some(TaskStatus::Completed),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)));
        // 带 summary 成功
        let updated = store
            .update(
                task.id.clone(),
                TaskPatch {
                    status: Some(TaskStatus::Completed),
                    summary: Some("finished".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(updated.status, TaskStatus::Completed);
        assert_eq!(updated.summary.as_deref(), Some("finished"));
    }

    #[tokio::test]
    async fn add_blocks_is_idempotent() {
        let store = make_store();
        let a = store.create("a".to_string()).await.unwrap();
        let b = store.create("b".to_string()).await.unwrap();
        // 声明 a 阻塞 b
        store
            .update(
                b.id.clone(),
                TaskPatch {
                    add_blocked_by: Some(vec![a.id.clone()]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        // 重复声明（幂等，不报错不重复入图）
        let updated = store
            .update(
                b.id.clone(),
                TaskPatch {
                    add_blocked_by: Some(vec![a.id.clone()]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(updated.blocked_by, vec![a.id.clone()]);
        assert_eq!(updated.blocked_by.len(), 1);
    }

    #[tokio::test]
    async fn cycle_detected_on_circular_dependency() {
        let store = make_store();
        let a = store.create("a".to_string()).await.unwrap();
        let b = store.create("b".to_string()).await.unwrap();
        // a 阻塞 b
        store
            .update(
                b.id.clone(),
                TaskPatch {
                    add_blocked_by: Some(vec![a.id.clone()]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        // b 阻塞 a → 成环，拒绝
        let err = store
            .update(
                a.id.clone(),
                TaskPatch {
                    add_blocked_by: Some(vec![b.id.clone()]),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)));
        // 失败不应提交，a 仍无 blocked_by
        let a_now = store
            .list(None)
            .await
            .into_iter()
            .find(|t| t.id == a.id)
            .unwrap();
        assert!(
            a_now.blocked_by.is_empty(),
            "expected empty: a_now.blocked_by"
        );
    }

    #[tokio::test]
    async fn self_reference_is_cycle() {
        let store = make_store();
        let a = store.create("a".to_string()).await.unwrap();
        let err = store
            .update(
                a.id.clone(),
                TaskPatch {
                    add_blocked_by: Some(vec![a.id.clone()]),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn list_filters_by_status() {
        let store = make_store();
        let a = store.create("a".to_string()).await.unwrap();
        let b = store.create("b".to_string()).await.unwrap();
        store
            .update(
                b.id.clone(),
                TaskPatch {
                    status: Some(TaskStatus::InProgress),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let pending = store.list(Some(TaskStatus::Pending)).await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, a.id);
        let in_progress = store.list(Some(TaskStatus::InProgress)).await;
        assert_eq!(in_progress.len(), 1);
        assert_eq!(in_progress[0].id, b.id);
        let all = store.list(None).await;
        assert_eq!(all.len(), 2);
    }
}
