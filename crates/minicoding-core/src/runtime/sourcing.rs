//! 事件溯源：seq 分配、`EventStore` 追加、`durable_seq` 推进与周期 snapshot。
//!
//! 消息日志（`Storage`）为可读转录，事件流（`EventStore`）采用 best-effort 持久化
//! 并通过锁内单调 `seq` 避免产生缺口。

use super::Event;
use super::rt::Runtime;
use crate::model::RuntimeError;
use crate::storage::{
    EventRecord, PersistedEvent, SNAPSHOT_INTERVAL, SessionSnapshot, SessionState, try_persist,
};
use std::sync::atomic::Ordering;

impl Runtime {
    /// 初始化事件流（Event Sourcing，见 `design.md` §25.1）。
    ///
    /// **调用时机**：`RuntimeBuilder::build()` 后、首次 `run_turn` 前。CLI/server
    /// 在构造 Runtime 后调用此方法，按 `EventStore` 实际状态修正 seq 计数器。
    ///
    /// ## 行为
    ///
    /// - **新会话**（`EventStore::next_seq == 1` 且无 snapshot）：持久化
    ///   `PersistedEvent::SessionCreated`（携带 `workdir`/`config_hash`/`created_at`，
    ///   供 `replay_session_state` 重建 `Session`），设置 `event_seq = 2`、
    ///   `durable_seq = 1`；
    /// - **恢复会话**（`--resume`/`--replay`，`next_seq > 1`）：设置
    ///   `event_seq = next_seq`；若存在 snapshot，设置 `durable_seq = snapshot.seq`
    ///   并重置 `message_since_snapshot = 0`；
    /// - **`NoopEventStore`**：`next_seq` 恒返回 1，但 append 为 no-op，整个方法
    ///   实际效果为设置 `event_seq = 2`（无副作用）。
    ///
    /// ## 旧会话兼容
    ///
    /// 旧会话（仅有 `{id}.jsonl` 消息日志，无事件流）：`EventStore::next_seq` 返回 1
    /// （事件文件不存在），`SnapshotStore::load` 返回 `None`，方法走"新会话"路径，
    /// 持久化 `SessionCreated` 事件。后续 `run_turn` 的新消息会双写（消息日志 +
    /// 事件流）。`--replay` 时若需历史消息，调用方应回退到 `Storage::load` 路径。
    ///
    /// # Errors
    /// `EventStore::next_seq`/`SnapshotStore::load`/`EventStore::append` 失败时
    /// 返回 `RuntimeError::Storage`。
    pub async fn init_event_stream(&self) -> Result<(), RuntimeError> {
        if self.event_stream_initialized.load(Ordering::Acquire) {
            return Ok(());
        }
        let next_seq = self
            .event_store
            .next_seq(&self.session.id)
            .await
            .map_err(RuntimeError::Storage)?;

        // 加载最近 snapshot（设置初始 durable 基线 + 重置 message_since_snapshot）
        let snapshot = self
            .snapshot_store
            .load(&self.session.id)
            .await
            .map_err(RuntimeError::Storage)?;
        let snap_seq = snapshot.as_ref().map_or(0, |s| s.seq);

        if next_seq == 1 && snapshot.is_none() {
            // 新会话：持久化 SessionCreated 事件（携带完整字段，供 replay 重建）
            let seq = 1;
            let persisted = PersistedEvent::SessionCreated {
                id: self.session.id.clone(),
                workdir: self.session.workdir.to_string(),
                config_hash: self.session.config_hash,
                created_at: self.session.created_at,
            };
            let record = EventRecord::new(seq, self.session.id.clone(), persisted);
            self.event_store
                .append(&self.session.id, record)
                .await
                .map_err(RuntimeError::Storage)?;
            *self.event_seq.lock().await = seq + 1;
            {
                let mut guard = self.durable_seq.lock().await;
                *guard = (*guard).max(seq);
            }
            tracing::info!(
                session = %self.session.id,
                seq,
                "SessionCreated event persisted (event sourcing init)"
            );
        } else {
            let target_next = next_seq.max(snap_seq.saturating_add(1));
            *self.event_seq.lock().await = target_next;
            // 单调推进 durable_seq 至 `max(snapshot.seq, next_seq - 1)`，绝不因存在旧 snapshot
            // 而把已持久化的更新事件序号回退。
            let durable_baseline = snap_seq.max(next_seq.saturating_sub(1));
            {
                let mut guard = self.durable_seq.lock().await;
                *guard = (*guard).max(durable_baseline);
            }
            if snapshot.is_some() {
                self.message_since_snapshot.store(0, Ordering::SeqCst);
            }
            tracing::info!(
                session = %self.session.id,
                next_seq = target_next,
                snapshot_seq = snap_seq,
                durable_baseline,
                "event stream initialized (resumed session)"
            );
        }
        self.event_stream_initialized.store(true, Ordering::Release);
        Ok(())
    }

    /// 返回当前已持久化的最大 seq（SSE cursor 协同用，见 `protocol::cursor`）。
    ///
    /// SSE handler 在判断 `Last-Event-ID` 是否可从 `EventStore` 重放时读取此值：
    /// `last_seq <= durable_seq` 时可从 `EventStore` 重放（durable recovery）。
    #[must_use]
    pub async fn durable_seq(&self) -> u64 {
        *self.durable_seq.lock().await
    }

    /// 返回下一个待分配的事件 seq（`init_event_stream` 后 = 持久化最大 seq + 1）。
    ///
    /// server 懒恢复会话据此播种 SSE cursor，
    /// 使新事件的 seq 与重启前持久化记录连续，断线重连跨重启可恢复。
    #[must_use]
    pub async fn next_event_seq(&self) -> u64 {
        *self.event_seq.lock().await
    }

    /// 原子持久化单条消息与对应 `MessageAppended` 事件，并在提交成功后更新上下文与广播总线。
    ///
    /// - 注入 `atomic_outbox`（SQLite WAL 后端）时，在 `event_seq` 锁内以单事务原子落盘
    ///   `messages`（携带 Session Tree `parent_id`）、`sessions` 计数与 `events`，仅在
    ///   `commit()` 成功后更新内存上下文与发射 `EventBus::emit`（`OpenCode` `Database.effect` 语义）；
    /// - 未注入（JSONL 或内存测试后端）时自动回退至既有 `storage.append` + `persist_event` 路径。
    ///
    /// # Errors
    /// 消息持久化失败时返回 `RuntimeError::Storage`。
    pub(crate) async fn persist_message_and_emit(
        &self,
        msg: crate::model::Message,
    ) -> Result<(), RuntimeError> {
        let event = Event::MessageAppended(msg.clone());
        if let Some(outbox) = &self.atomic_outbox
            && let Some(persisted) = try_persist(&event)
        {
            let parent_id = self
                .last_message_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let seq = {
                let mut seq_guard = self.event_seq.lock().await;
                let seq = *seq_guard;
                let record = EventRecord::new(seq, self.session.id.clone(), persisted);
                if let Err(e) = outbox
                    .append_message_and_event(
                        &self.session.id,
                        &msg,
                        parent_id.as_deref(),
                        None,
                        record,
                    )
                    .await
                {
                    crate::metrics::record_error("storage");
                    return Err(RuntimeError::Storage(e));
                }
                *seq_guard = seq + 1;
                seq
            };
            {
                let mut guard = self.durable_seq.lock().await;
                if seq > *guard {
                    *guard = seq;
                }
            }
            {
                let mut last_id = self
                    .last_message_id
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *last_id = Some(msg.id.clone());
            }
            // 提交成功后再执行内存副作用（上下文追加 + EventBus 广播 + 周期快照）
            self.ctx.append(msg).await;
            self.events.emit(event);
            let count = self.message_since_snapshot.fetch_add(1, Ordering::SeqCst) + 1;
            if count >= SNAPSHOT_INTERVAL as u64 {
                self.create_snapshot(seq).await;
                self.message_since_snapshot.store(0, Ordering::SeqCst);
            }
            return Ok(());
        }

        if let Err(e) = self.storage.append(&self.session.id, &msg).await {
            crate::metrics::record_error("storage");
            return Err(RuntimeError::Storage(e));
        }
        {
            let mut last_id = self
                .last_message_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *last_id = Some(msg.id.clone());
        }
        self.ctx.append(msg).await;
        self.persist_event(&event).await;
        self.events.emit(event);
        Ok(())
    }

    /// 持久化事件到 `EventStore` + 触发周期 snapshot（Event Sourcing 核心）。
    ///
    /// 在 `event_seq` 互斥锁内完成 seq 分配与 `event_store.append`，保证与
    /// `PlanControllerHandle::persist_mode_changed` 严格串行有序；append 失败时
    /// 不递增 seq，避免持久化流产生缺口。
    pub(crate) async fn persist_event(&self, event: &Event) {
        let Some(persisted) = try_persist(event) else {
            return;
        };

        let seq = {
            let mut seq_guard = self.event_seq.lock().await;
            let seq = *seq_guard;
            let record = EventRecord::new(seq, self.session.id.clone(), persisted);
            if let Err(e) = self.event_store.append(&self.session.id, record).await {
                tracing::warn!(
                    error = %e,
                    session = %self.session.id,
                    seq,
                    "event persist failed (best-effort, seq unchanged)"
                );
                return;
            }
            *seq_guard = seq + 1;
            seq
        };

        // 更新 durable_seq（供 SSE cursor 协同）
        {
            let mut guard = self.durable_seq.lock().await;
            if seq > *guard {
                *guard = seq;
            }
        }

        // MessageAppended 时触发周期 snapshot
        if matches!(event, Event::MessageAppended(_)) {
            let count = self.message_since_snapshot.fetch_add(1, Ordering::SeqCst) + 1;
            if count >= SNAPSHOT_INTERVAL as u64 {
                self.create_snapshot(seq).await;
                self.message_since_snapshot.store(0, Ordering::SeqCst);
            }
        }
    }

    /// 立即落盘一次会话快照（供 L2/L3 压缩后即时持久化 `compacted_through_message_id` 与压缩上下文）。
    pub(crate) async fn persist_snapshot_now(&self) {
        let seq = *self.durable_seq.lock().await;
        if seq > 0 {
            self.create_snapshot(seq).await;
            self.message_since_snapshot.store(0, Ordering::SeqCst);
        }
    }

    /// 创建并落盘当前会话状态的 snapshot（见 `design.md` §25.3）。
    ///
    /// 从 `ContextManager::snapshot` 获取当前消息列表，构造 `SessionState` +
    /// `SessionSnapshot`，调 `SnapshotStore::save` 原子落盘（先 `.tmp` 再 `rename`）。
    /// snapshot 失败仅记 `warn` 日志，不中断主流程（best-effort）。
    ///
    /// 同时持久化会话安全上下文——
    /// `plan_state.mode`（serde `snake_case` 字符串）与 `sandbox_policy.preset_tag()`，
    /// 供重启恢复时还原权限语义（见 server `restore_session`/CLI `--resume`）。
    async fn create_snapshot(&self, seq: u64) {
        let ctx_snap = self.ctx.snapshot().await;
        // 安全上下文：mode 用 serde 规范序列化（rename_all = "snake_case"），
        // 与恢复侧 `from_value` 互逆；preset 只存类别标识不含路径参数
        let mode = self.plan_state.read().await.mode;
        let permission_mode = serde_json::to_value(mode)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string));
        let ws = self.workspace_snapshot();
        let workdir_now = ws.workdir.to_string();
        let sandbox_preset = ws.sandbox_policy.preset_tag().to_string();
        let state = SessionState {
            id: self.session.id.clone(),
            created_at: self.session.created_at,
            workdir: workdir_now,
            config_hash: self.session.config_hash,
            messages: ctx_snap.messages,
            permission_mode,
            sandbox_preset: Some(sandbox_preset),
            compacted_through_message_id: self.ctx.compacted_through_message_id(),
        };
        let snapshot = SessionSnapshot::new(seq, state);
        if let Err(e) = self.snapshot_store.save(snapshot).await {
            tracing::warn!(
                error = %e,
                session = %self.session.id,
                seq,
                "snapshot save failed (best-effort, continue)"
            );
            return;
        }
        tracing::info!(
            session = %self.session.id,
            seq,
            "snapshot persisted (event sourcing checkpoint)"
        );
    }
}
