//! SQLite 持久化任务存储（`SqliteTaskStore`，落盘至 `state.db::session_tasks`）。
//!
//! 解决 `InMemoryTaskStore` 跨进程重启失忆问题：
//! - 写操作（`create` / `update`）走单写连接事务并复用 `core::storage::apply_task_patch`（C-31 状态机 + 成环检测）；
//! - 读操作（`list` / 批量恢复）走 WAL 只读连接池（`read_conn()`），绝不阻塞并发写事务；
//! - `create`/`update` 成功后自动向可选 `EventBus` 广播 `Event::TaskUpdated`，供 Web/TUI/ACP 任务面板实时渲染。

use super::{SqliteStore, join_io_err, sqlite_io_err, ts_to_ns};
use minicoding_core::model::{SessionId, Task, TaskStatus, ToolError};
use minicoding_core::provider::BoxFuture;
use minicoding_core::runtime::{Event, EventBus};
use minicoding_core::storage::{StorageError, TaskPatch, TaskStore, apply_task_patch};
use rusqlite::params;
use std::collections::HashMap;
use std::sync::Arc;

/// 绑定单会话的 SQLite 持久化 [`TaskStore`] 实现。
#[derive(Clone)]
pub struct SqliteTaskStore {
    store: Arc<SqliteStore>,
    session_id: SessionId,
    events: Option<EventBus>,
}

impl std::fmt::Debug for SqliteTaskStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteTaskStore")
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl SqliteTaskStore {
    /// 创建绑定指定会话的持久化任务存储（不广播事件）。
    #[must_use]
    pub fn new(store: Arc<SqliteStore>, session_id: SessionId) -> Self {
        Self {
            store,
            session_id,
            events: None,
        }
    }

    /// 创建绑定指定会话与事件总线的持久化任务存储（`create`/`update` 成功后广播 `Event::TaskUpdated`）。
    #[must_use]
    pub fn with_events(store: Arc<SqliteStore>, session_id: SessionId, events: EventBus) -> Self {
        Self {
            store,
            session_id,
            events: Some(events),
        }
    }
}

impl TaskStore for SqliteTaskStore {
    fn create(&self, content: String) -> BoxFuture<'_, Result<Task, ToolError>> {
        let store = Arc::clone(&self.store);
        let session_id = self.session_id.clone();
        let events = self.events.clone();
        Box::pin(async move {
            if content.trim().is_empty() {
                return Err(ToolError::InvalidInput(
                    "content must not be empty".to_string(),
                ));
            }
            let task = Task::new(content);
            let task_for_db = task.clone();
            tokio::task::spawn_blocking(move || -> Result<(), ToolError> {
                let payload = serde_json::to_string(&task_for_db)
                    .map_err(|e| ToolError::Exec(format!("serialize task failed: {e}")))?;
                let created_ns = ts_to_ns(task_for_db.created_at);
                let updated_ns = ts_to_ns(task_for_db.updated_at);
                let guard = store
                    .conn()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard
                    .execute(
                        "INSERT INTO session_tasks \
                         (session_id, task_id, status, created_ns, updated_ns, payload_json) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![
                            session_id,
                            task_for_db.id,
                            task_for_db.status.as_str(),
                            created_ns,
                            updated_ns,
                            payload
                        ],
                    )
                    .map_err(|e| ToolError::Exec(format!("sqlite insert task failed: {e}")))?;
                Ok(())
            })
            .await
            .map_err(|e| ToolError::Exec(format!("sqlite task join failed: {e}")))??;

            if let Some(bus) = &events {
                bus.emit(Event::TaskUpdated { task: task.clone() });
            }
            Ok(task)
        })
    }

    fn update(&self, task_id: String, patch: TaskPatch) -> BoxFuture<'_, Result<Task, ToolError>> {
        let store = Arc::clone(&self.store);
        let session_id = self.session_id.clone();
        let events = self.events.clone();
        Box::pin(async move {
            let updated = tokio::task::spawn_blocking(move || -> Result<Task, ToolError> {
                let mut guard = store
                    .conn()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let tx = guard
                    .transaction()
                    .map_err(|e| ToolError::Exec(format!("sqlite tx failed: {e}")))?;
                let mut tasks = load_tasks_on_conn(&tx, &session_id)
                    .map_err(|e| ToolError::Exec(format!("sqlite load tasks failed: {e}")))?;
                let updated = apply_task_patch(&mut tasks, &task_id, patch)?;
                let payload = serde_json::to_string(&updated)
                    .map_err(|e| ToolError::Exec(format!("serialize task failed: {e}")))?;
                let updated_ns = ts_to_ns(updated.updated_at);
                tx.execute(
                    "UPDATE session_tasks \
                     SET status = ?1, updated_ns = ?2, payload_json = ?3 \
                     WHERE session_id = ?4 AND task_id = ?5",
                    params![
                        updated.status.as_str(),
                        updated_ns,
                        payload,
                        session_id,
                        updated.id
                    ],
                )
                .map_err(|e| ToolError::Exec(format!("sqlite update task failed: {e}")))?;
                tx.commit()
                    .map_err(|e| ToolError::Exec(format!("sqlite commit task failed: {e}")))?;
                Ok(updated)
            })
            .await
            .map_err(|e| ToolError::Exec(format!("sqlite task join failed: {e}")))??;

            if let Some(bus) = &events {
                bus.emit(Event::TaskUpdated {
                    task: updated.clone(),
                });
            }
            Ok(updated)
        })
    }

    fn list(&self, filter: Option<TaskStatus>) -> BoxFuture<'_, Vec<Task>> {
        let store = Arc::clone(&self.store);
        let session_id = self.session_id.clone();
        Box::pin(async move {
            let tasks = tokio::task::spawn_blocking(move || {
                store
                    .load_tasks_for_session_sync(&session_id)
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default();
            match filter {
                Some(status) => tasks.into_iter().filter(|t| t.status == status).collect(),
                None => tasks,
            }
        })
    }
}

fn load_tasks_on_conn(
    conn: &rusqlite::Connection,
    session_id: &str,
) -> Result<Vec<Task>, StorageError> {
    let mut stmt = conn
        .prepare(
            "SELECT payload_json FROM session_tasks \
             WHERE session_id = ?1 ORDER BY created_ns ASC, task_id ASC",
        )
        .map_err(sqlite_io_err)?;
    let rows = stmt
        .query_map(params![session_id], |r| r.get::<_, String>(0))
        .map_err(sqlite_io_err)?;
    let mut out = Vec::new();
    for row in rows {
        let raw = row.map_err(sqlite_io_err)?;
        let task: Task =
            serde_json::from_str(&raw).map_err(|e| StorageError::Corrupted(e.to_string()))?;
        out.push(task);
    }
    Ok(out)
}

impl SqliteStore {
    /// 同步加载指定会话的持久化任务列表（走 WAL 只读池，供会话懒恢复与侧栏展示）。
    ///
    /// # Errors
    /// SQLite 查询或反序列化失败时返回 `StorageError`。
    pub fn load_tasks_for_session_sync(
        &self,
        session: &SessionId,
    ) -> Result<Vec<Task>, StorageError> {
        let rconn = self.read_conn();
        let guard = rconn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        load_tasks_on_conn(&guard, session)
    }

    /// 异步加载指定会话的持久化任务列表（`spawn_blocking` + WAL 只读池）。
    ///
    /// # Errors
    /// SQLite 查询失败或阻塞任务 join 失败时返回 `StorageError`。
    pub async fn load_tasks_for_session(
        &self,
        session: &SessionId,
    ) -> Result<Vec<Task>, StorageError> {
        let store = self.clone();
        let sid = session.clone();
        tokio::task::spawn_blocking(move || store.load_tasks_for_session_sync(&sid))
            .await
            .map_err(join_io_err)?
    }

    /// 同步批量加载所有会话的持久化任务映射（走 WAL 只读池，消除 `list_sessions` N+1 查询）。
    ///
    /// # Errors
    /// SQLite 查询或反序列化失败时返回 `StorageError`。
    pub fn load_all_tasks_map_sync(&self) -> Result<HashMap<SessionId, Vec<Task>>, StorageError> {
        let rconn = self.read_conn();
        let guard = rconn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = guard
            .prepare(
                "SELECT session_id, payload_json FROM session_tasks \
                 ORDER BY session_id ASC, created_ns ASC, task_id ASC",
            )
            .map_err(sqlite_io_err)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(sqlite_io_err)?;
        let mut map: HashMap<SessionId, Vec<Task>> = HashMap::new();
        for row in rows {
            let (sid, raw) = row.map_err(sqlite_io_err)?;
            let task: Task =
                serde_json::from_str(&raw).map_err(|e| StorageError::Corrupted(e.to_string()))?;
            map.entry(sid).or_default().push(task);
        }
        Ok(map)
    }

    /// 异步批量加载所有会话的持久化任务映射（`spawn_blocking` + WAL 只读池）。
    ///
    /// # Errors
    /// SQLite 查询失败或阻塞任务 join 失败时返回 `StorageError`。
    pub async fn load_all_tasks_map(&self) -> Result<HashMap<SessionId, Vec<Task>>, StorageError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.load_all_tasks_map_sync())
            .await
            .map_err(join_io_err)?
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use camino::Utf8PathBuf;

    #[tokio::test]
    async fn sqlite_task_store_persists_across_reopen_and_cascades_on_session_delete() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = Utf8PathBuf::from_path_buf(tmp.path().join("state.db")).expect("utf8");
        let sid = "sess-tasks-1".to_string();

        // 1. Create & update tasks in first SqliteStore instance
        let task_id = {
            let db = Arc::new(SqliteStore::open(&db_path).expect("open db"));
            let store = SqliteTaskStore::new(Arc::clone(&db), sid.clone());
            let t = store
                .create("实现 SQLite 任务持久化".into())
                .await
                .expect("create");
            let updated = store
                .update(
                    t.id.clone(),
                    TaskPatch {
                        status: Some(TaskStatus::InProgress),
                        ..Default::default()
                    },
                )
                .await
                .expect("to in_progress");
            assert_eq!(updated.status, TaskStatus::InProgress);
            t.id
        };

        // 2. Reopen database and verify task survived restart
        let db2 = Arc::new(SqliteStore::open(&db_path).expect("reopen db"));
        let store2 = SqliteTaskStore::new(Arc::clone(&db2), sid.clone());
        let listed = store2.list(None).await;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, task_id);
        assert_eq!(listed[0].status, TaskStatus::InProgress);

        // 3. Invalid transition (InProgress -> Pending) still rejected by C-31
        let err = store2
            .update(
                task_id.clone(),
                TaskPatch {
                    status: Some(TaskStatus::Pending),
                    ..Default::default()
                },
            )
            .await
            .expect_err("backward transition must fail");
        assert!(matches!(err, ToolError::InvalidStateTransition(_)));

        // 4. Deleting session cascades to session_tasks
        let deleted = db2
            .delete_session_returning_deleted_sync(&sid)
            .expect("delete session");
        assert!(deleted);
        assert!(store2.list(None).await.is_empty());
    }
}
