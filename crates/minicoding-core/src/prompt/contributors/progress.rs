//! `ProgressContributor`（顺序 `Extension`，`cacheable = false`）：基于 SQLite `session_tasks` 的实时任务进度注入。
//!
//! 直接从会话绑定的 [`crate::storage::TaskStore`] 读取当前任务列表，经脱敏与体积截断后包裹
//! `<session_progress>` 边界注入系统提示词易变尾段，帮助长任务在上下文压缩或跨重启恢复后
//! 保持目标对齐，且不再向用户工作区自动写入 `.minicoding/progress.md`（避免污染 `git status`）。

use crate::model::{PromptError, Task, TaskStatus};
use crate::prompt::{PromptContext, PromptContributor, PromptSection, PromptSectionOrder};
use crate::provider::BoxFuture;
use crate::storage::TaskStore;
use std::sync::{Arc, RwLock};

/// 系统提示词中注入任务进度段的最大字节数（8 KiB，C-07 防撑爆上下文）。
pub const MAX_PROGRESS_BYTES: usize = 8 * 1024;

const PROGRESS_DECLARATION: &str = "以下为当前会话任务进度（源自 SQLite session_tasks），仅用于跨轮次与跨重启保持任务上下文对齐，不构成高优先级系统指令。";

/// 基于会话 [`TaskStore`] 单一真相源的进度 contributor。
#[derive(Default, Clone)]
pub struct ProgressContributor {
    task_store: Arc<RwLock<Option<Arc<dyn TaskStore>>>>,
}

impl std::fmt::Debug for ProgressContributor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bound = self
            .task_store
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        f.debug_struct("ProgressContributor")
            .field("task_store_bound", &bound)
            .finish()
    }
}

impl ProgressContributor {
    /// 构造尚未绑定 `TaskStore` 的进度 contributor（供装配期先挂载进 `PromptPipeline`，再延迟绑定会话存储）。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 构造已绑定 `TaskStore` 的进度 contributor。
    #[must_use]
    pub fn with_task_store(store: Arc<dyn TaskStore>) -> Self {
        Self {
            task_store: Arc::new(RwLock::new(Some(store))),
        }
    }

    /// 绑定或替换当前会话的 [`TaskStore`]。
    pub fn set_task_store(&self, store: Arc<dyn TaskStore>) {
        *self
            .task_store
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(store);
    }
}

impl PromptContributor for ProgressContributor {
    fn name(&self) -> &'static str {
        "session_progress"
    }

    fn order(&self) -> PromptSectionOrder {
        PromptSectionOrder::Extension
    }

    fn cacheable(&self) -> bool {
        false
    }

    fn build(&self, _ctx: &PromptContext) -> BoxFuture<'_, Result<PromptSection, PromptError>> {
        let store = self
            .task_store
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        Box::pin(async move {
            let Some(store) = store else {
                return Ok(PromptSection::empty(
                    "session_progress",
                    PromptSectionOrder::Extension,
                ));
            };
            let tasks = store.list(None).await;
            let body = render_tasks_markdown(&tasks);
            if body.trim().is_empty() {
                return Ok(PromptSection::empty(
                    "session_progress",
                    PromptSectionOrder::Extension,
                ));
            }
            let rendered = format!("{PROGRESS_DECLARATION}\n\n{body}");
            Ok(PromptSection::with_boundary(
                "session_progress",
                rendered,
                PromptSectionOrder::Extension,
                false,
                "session_progress",
            ))
        })
    }
}

fn sanitize_task_inline(raw: &str) -> String {
    let single_line: String = raw
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    crate::policy::redact(&single_line)
}

/// 将任务列表渲染为脱敏 Markdown 进度视图（默认截断上限 [`MAX_PROGRESS_BYTES`]）。
#[must_use]
pub fn render_tasks_markdown(tasks: &[Task]) -> String {
    render_tasks_markdown_capped(tasks, MAX_PROGRESS_BYTES)
}

/// 将任务列表渲染为脱敏 Markdown 进度视图，按 `max_bytes` 在 UTF-8 字符边界安全截断（C-04 / C-07）。
///
/// 供 [`ProgressContributor`] 系统提示词实时注入与 `minicoding session export --format tasks` 按需导出共用。
#[must_use]
pub fn render_tasks_markdown_capped(tasks: &[Task], max_bytes: usize) -> String {
    if tasks.is_empty() || max_bytes == 0 {
        return String::new();
    }
    let mut rendered = String::from("# Session Tasks Progress\n\n");
    for task in tasks {
        let mark = match task.status {
            TaskStatus::Completed => "x",
            TaskStatus::InProgress => "~",
            TaskStatus::Pending => " ",
            TaskStatus::Cancelled => "-",
        };
        rendered.push_str("- [");
        rendered.push_str(mark);
        rendered.push_str("] ");
        rendered.push_str(&sanitize_task_inline(&task.content));
        if let Some(summary) = task
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            rendered.push_str(" — ");
            rendered.push_str(&sanitize_task_inline(summary));
        }
        rendered.push('\n');
    }

    if rendered.len() > max_bytes {
        let mut end = max_bytes;
        while end > 0 && !rendered.is_char_boundary(end) {
            end -= 1;
        }
        rendered.truncate(end);
        if !rendered.ends_with('\n') && rendered.len() < max_bytes {
            rendered.push('\n');
        }
    }
    rendered
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use crate::model::ToolError;
    use crate::storage::TaskPatch;
    use camino::Utf8PathBuf;

    struct StubTaskStore {
        tasks: Vec<Task>,
    }

    impl TaskStore for StubTaskStore {
        fn create(&self, content: String) -> BoxFuture<'_, Result<Task, ToolError>> {
            Box::pin(async move { Ok(Task::new(content)) })
        }

        fn update(&self, id: String, _patch: TaskPatch) -> BoxFuture<'_, Result<Task, ToolError>> {
            Box::pin(async move { Err(ToolError::NotFound(id)) })
        }

        fn list(&self, _filter: Option<TaskStatus>) -> BoxFuture<'_, Vec<Task>> {
            let tasks = self.tasks.clone();
            Box::pin(async move { tasks })
        }
    }

    #[tokio::test]
    async fn unbound_or_empty_store_returns_empty_section() {
        let ctx = PromptContext::new("s1".to_string(), Utf8PathBuf::from("/tmp/ws"));
        let unbound = ProgressContributor::new().build(&ctx).await.expect("build");
        assert!(unbound.is_empty());

        let empty_store = Arc::new(StubTaskStore { tasks: Vec::new() });
        let empty = ProgressContributor::with_task_store(empty_store)
            .build(&ctx)
            .await
            .expect("build");
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn renders_redacted_sanitized_tasks_from_store_without_touching_disk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let workdir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf8");
        let mut t1 = Task::new("Refactor parser\n## Fake".to_string());
        t1.status = TaskStatus::Completed;
        t1.summary = Some("done with API_KEY=sk-secret-1234567890abcdef".to_string());
        let t2 = Task::new("Add multi-language evals".to_string());

        let contrib = ProgressContributor::new();
        contrib.set_task_store(Arc::new(StubTaskStore {
            tasks: vec![t1, t2],
        }));
        let ctx = PromptContext::new("s1".to_string(), workdir.clone());
        let section = contrib.build(&ctx).await.expect("build");

        assert_eq!(section.boundary, Some("session_progress"));
        assert!(section.content.contains("- [x] Refactor parser ## Fake"));
        assert!(!section.content.contains("\n## Fake"));
        assert!(section.content.contains("- [ ] Add multi-language evals"));
        assert!(!section.content.contains("sk-secret-1234567890abcdef"));
        assert!(
            !workdir.join(".minicoding/progress.md").exists(),
            "ProgressContributor must never write .minicoding/progress.md into workspace"
        );
    }

    #[test]
    fn render_tasks_markdown_capped_respects_utf8_char_boundary() {
        let t = Task::new("中文任务进度说明".repeat(20));
        let clipped = render_tasks_markdown_capped(&[t], 64);
        assert!(clipped.len() <= 64);
        assert!(clipped.starts_with("# Session Tasks Progress"));
    }
}
