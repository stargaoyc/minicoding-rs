//! 会话空闲驱逐、列表合并、磁盘懒恢复与事件重放（单一 SQLite WAL 主库，自 `session_mgr.rs` 拆分；热路径无历史 JSONL 回退）。

use super::{
    DiskSessionStore, HashMap, OffsetDateTime, RestoredSecurityContext, Session, SessionId,
    SessionManager, SessionManagerError, SessionMeta, StorageBundle, parse_permission_mode,
    replay_session_state,
};

impl SessionManager {
    /// 驱逐空闲超过 `MAX_IDLE`（6 小时）的会话：
    /// 释放常驻后台 task 与上下文内存，持久化记录保留在 SQLite 主库（下次访问由 `get_or_load` 懒恢复）。
    /// 运行中（`turn_lock` 被占用）或存在活跃 SSE 订阅者的会话跳过。
    pub(super) fn evict_idle_sessions(&self) {
        const MAX_IDLE: std::time::Duration = std::time::Duration::from_secs(21_600);
        let candidates: Vec<SessionId> = {
            let guard = self
                .last_activity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .iter()
                .filter(|(_, t)| t.elapsed() > MAX_IDLE)
                .map(|(id, _)| id.clone())
                .collect()
        };
        if candidates.is_empty() {
            return;
        }
        let mut evicted = 0usize;
        for id in &candidates {
            let (busy, has_subscriber) = {
                let sessions = self
                    .sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let s = sessions.get(id);
                (
                    s.is_some_and(|s| s.turn_lock.try_lock().is_err()),
                    s.is_some_and(|s| {
                        s.sse_subscribers.load(std::sync::atomic::Ordering::Relaxed) > 0
                    }),
                )
            };
            if busy || has_subscriber {
                continue;
            }
            if self.delete(id) {
                evicted += 1;
            }
            self.last_activity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(id);
        }
        if evicted > 0 {
            tracing::info!(
                evicted,
                max_idle_secs = MAX_IDLE.as_secs(),
                "idle sessions evicted"
            );
        }
    }

    /// 刷新会话活跃时刻。
    pub(super) fn touch_activity(&self, session_id: &str) {
        self.last_activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(session_id.to_string(), std::time::Instant::now());
    }

    /// 列出所有会话（内存活跃 + 磁盘历史合并，计数/摘要以 SQLite 主库为准）。
    ///
    /// # Panics
    /// 内部 `sessions` Mutex poisoned 时 panic。
    pub fn list_sessions(&self) -> Vec<SessionMeta> {
        self.evict_idle_sessions();
        let disk_metas = self
            .disk
            .as_ref()
            .and_then(|d| d.bundle.list_sessions_sync().ok())
            .unwrap_or_default();
        let disk_tasks = self
            .disk
            .as_ref()
            .and_then(|d| d.bundle.sqlite_store())
            .and_then(|s| s.load_all_tasks_map_sync().ok())
            .unwrap_or_default();
        self.merge_session_metas(disk_metas, disk_tasks)
    }

    /// 异步列出所有会话（HTTP handler / ACP `session/list` 专用：避免在 Tokio async worker 线程上同步阻塞 SQLite）。
    pub async fn list_sessions_async(&self) -> Vec<SessionMeta> {
        self.evict_idle_sessions();
        let disk_metas = match &self.disk {
            Some(d) => d.bundle.storage().list_sessions().await.unwrap_or_default(),
            None => Vec::new(),
        };
        let disk_tasks = match self.disk.as_ref().and_then(|d| d.bundle.sqlite_store()) {
            Some(sqlite) => sqlite.load_all_tasks_map().await.unwrap_or_default(),
            None => HashMap::new(),
        };
        self.merge_session_metas(disk_metas, disk_tasks)
    }

    /// 以 O(N + M) `HashMap` 合并内存活跃会话与磁盘历史会话元数据（含 SQLite 持久化任务列表）。
    fn merge_session_metas(
        &self,
        disk_metas: Vec<minicoding_core::storage::SessionListItem>,
        mut disk_tasks: HashMap<SessionId, Vec<minicoding_core::model::Task>>,
    ) -> Vec<SessionMeta> {
        let mut disk_map: HashMap<SessionId, minicoding_core::storage::SessionListItem> =
            disk_metas.into_iter().map(|m| (m.id.clone(), m)).collect();

        let mut metas = Vec::new();
        let guard = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for session in guard.values() {
            let runtime = &session.runtime;
            let session_model = runtime.session();
            let disk = disk_map.remove(&session_model.id);
            let persisted = disk_tasks.remove(&session_model.id);
            let live_tasks = session
                .task_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let tasks = if live_tasks.is_empty() {
                persisted.unwrap_or_default()
            } else {
                live_tasks
            };
            let turn_running =
                session.actor.status().phase != minicoding_core::runtime::TurnPhase::Idle;
            let pending_permissions_count = session
                .pending_permissions
                .try_lock()
                .map_or(0, |g| g.values().filter(|e| !e.tx.is_closed()).count());
            metas.push(SessionMeta {
                id: session_model.id.clone(),
                created_at: session_model.created_at,
                message_count: disk.as_ref().map_or(0, |m| m.message_count),
                last_message_at: disk
                    .as_ref()
                    .map_or(session_model.created_at, |m| m.last_message_at),
                summary: disk.and_then(|m| m.summary),
                tasks,
                turn_running,
                pending_permissions_count,
            });
        }
        drop(guard);

        for (_, m) in disk_map {
            let tasks = disk_tasks.remove(&m.id).unwrap_or_default();
            metas.push(SessionMeta {
                id: m.id,
                created_at: m.created_at,
                message_count: m.message_count,
                last_message_at: m.last_message_at,
                summary: m.summary,
                tasks,
                turn_running: false,
                pending_permissions_count: 0,
            });
        }

        metas.sort_by_key(|m| std::cmp::Reverse(m.last_message_at));
        metas
    }

    /// 从磁盘加载 `Session`（snapshot + 事件流重放优先，消息表回退；仅读 SQLite 主库）。
    pub(super) async fn load_session_from_disk(
        &self,
        disk: &DiskSessionStore,
        session_id: &str,
    ) -> Result<(Session, Option<RestoredSecurityContext>), SessionManagerError> {
        self.load_session_from_bundle(&disk.bundle, session_id)
            .await
    }

    pub(super) async fn load_session_from_bundle(
        &self,
        bundle: &StorageBundle,
        session_id: &str,
    ) -> Result<(Session, Option<RestoredSecurityContext>), SessionManagerError> {
        let sid = session_id.to_string();
        let snapshot = bundle
            .snapshot_store()
            .load(&sid)
            .await
            .map_err(|e| SessionManagerError::BuildFailed(format!("snapshot 加载失败: {e}")))?;
        let security = snapshot.as_ref().map(|s| RestoredSecurityContext {
            permission_mode: s.state.permission_mode.as_deref().and_then(|raw| {
                let parsed = parse_permission_mode(raw);
                if parsed.is_none() {
                    tracing::warn!(
                        session = %session_id,
                        raw,
                        "unknown permission_mode in snapshot; ignoring"
                    );
                }
                parsed
            }),
            sandbox_preset: s.state.sandbox_preset.clone(),
            compacted_through_message_id: s.state.compacted_through_message_id.clone(),
        });
        let events = if let Some(snap) = snapshot.as_ref() {
            bundle
                .event_store()
                .load_after(&sid, snap.seq)
                .await
                .map_err(|e| SessionManagerError::BuildFailed(format!("事件流加载失败: {e}")))?
        } else {
            bundle
                .event_store()
                .load(&sid)
                .await
                .map_err(|e| SessionManagerError::BuildFailed(format!("事件流加载失败: {e}")))?
        };
        if !events.is_empty() || snapshot.is_some() {
            match replay_session_state(snapshot.as_ref(), events) {
                Ok(replayed) => {
                    let has_mode_event = replayed.audit_trail.iter().any(|ev| {
                        matches!(
                            ev,
                            minicoding_core::storage::PersistedEvent::PermissionModeChanged { .. }
                        )
                    });
                    let merged_security = match (security, has_mode_event) {
                        (Some(mut sec), true) => {
                            sec.permission_mode = Some(replayed.final_permission_mode);
                            Some(sec)
                        }
                        (Some(sec), false) => Some(sec),
                        (None, true) => Some(RestoredSecurityContext {
                            permission_mode: Some(replayed.final_permission_mode),
                            sandbox_preset: None,
                            compacted_through_message_id: None,
                        }),
                        (None, false) => None,
                    };
                    return Ok((replayed.session, merged_security));
                }
                Err(e) => {
                    tracing::warn!(
                        session = %session_id,
                        error = %e,
                        "事件重放失败，回退消息日志路径"
                    );
                }
            }
        }
        let messages = match bundle.storage().load(&session_id.to_string()).await {
            Ok(msgs) => msgs,
            Err(minicoding_core::storage::StorageError::NotFound(_)) => {
                return Err(SessionManagerError::NotFound(session_id.to_string()));
            }
            Err(e) => return Err(SessionManagerError::BuildFailed(e.to_string())),
        };
        if messages.is_empty() {
            return Err(SessionManagerError::NotFound(session_id.to_string()));
        }
        let created_at = messages
            .first()
            .map_or_else(OffsetDateTime::now_utc, |m| m.created_at);
        Ok((
            Session {
                id: session_id.to_string(),
                created_at,
                workdir: self.default_params.workdir.clone(),
                config_hash: 0,
                messages,
            },
            None,
        ))
    }
}
