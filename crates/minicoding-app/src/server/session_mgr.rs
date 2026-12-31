//! `SessionManager`：多会话管理。
//!
//! 每个 `ServerSession` 持有一个 `Arc<Runtime>` + `EventCursor` + `PendingPermissions`。
//! HTTP handler 通过 `SessionManager` 创建/查找/删除会话。
//!
//! **并发模型**：每个 session 同一时刻只允许一个 `run_turn` 在执行（`Runtime` 是
//! 单会话聚合根，C-31 上下文一致性）。`SendUserMessage` handler 在调用 `run_turn`
//! 前获取 session 级 `Mutex`，并发请求排队等待（第二个请求在第一个 turn 完成后才开始）。
//!
//! **事件 seq 分配**：`EventCursor` 为每个事件分配
//! 单调递增 `seq`，**只在会话级常驻 sequencer task 一处分配**（见 `insert_session`）；
//! SSE/ACP/LSP 订阅端经 `subscribe_sequenced`/`replay_after` 读取已带 seq 的事件，
//! 不再自行 `push_event`。SSE 流用 `seq` 做 cursor 恢复（见 `sse.rs`）。

use crate::server::prompter::{PendingPermissions, ServerPrompter};
use crate::server::runtime_builder::{ServerRuntimeParams, build_runtime_with_storage};
use minicoding_core::metrics;
use minicoding_core::model::{
    Message, Session, SessionId, SessionMeta, Task, TurnOutcome, UserInput,
};
use minicoding_core::policy::{Decision, PermissionMode};
use minicoding_core::runtime::{Event, Runtime, SessionHandle};
use minicoding_protocol::cursor::EventCursor;
use minicoding_protocol::event::EventKind;
use minicoding_store::{StorageBundle, replay_session_state};
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use thiserror::Error;
use time::OffsetDateTime;
use tokio::sync::Mutex as TokioMutex;
use tokio_util::sync::CancellationToken;

/// Server 端会话错误。
#[derive(Debug, Error)]
pub enum SessionManagerError {
    /// 会话不存在。
    #[error("session {0} not found")]
    NotFound(SessionId),
    /// 会话已存在（CreateSession 重复 id）。
    #[error("session {0} already exists")]
    AlreadyExists(SessionId),
    /// Runtime 构造失败。
    #[error("runtime build failed: {0}")]
    BuildFailed(String),
    /// 当前已有 turn 在执行（不阻塞模式返回此错误）。
    #[error("session {0} has a turn in progress")]
    TurnInProgress(SessionId),
    /// 权限请求不存在（已 resolved 或超时）。
    #[error("permission {0} not found (already resolved or expired)")]
    PermissionNotFound(String),
}

/// 单个 server 会话的状态。
///
/// 持有 `Arc<Runtime>`（单会话聚合根）、`EventCursor`（seq 分配）、
/// 排队 turn 上限（C-07）：超过该数量的并发 POST /messages 直接
/// 429（turn 本身可长跑，排队任务无界堆积会耗尽内存）。运行中 1 个 + 排队
/// 4 个对交互式客户端足够。
const TURN_QUEUE_LIMIT: usize = 4;

/// `PendingPermissions`（权限交互表）、`turn_lock`（turn 串行化）、
/// `task_state`（任务快照，供 `list_sessions`/`get_session` 返回）。
pub struct ServerSession {
    /// Runtime 聚合根（单会话）。
    pub runtime: Arc<Runtime>,
    /// Per-Session Actor 控制句柄（串行化控制命令与 turn，支持非阻塞取消与零锁状态读取）。
    pub actor: SessionHandle,
    /// 事件 seq 分配器（SSE cursor 恢复用）。`TokioMutex` 因 `push_event`/`replay_after`
    /// 在 async 上下文中调用，且 lock 持续时间短。
    pub cursor: TokioMutex<EventCursor>,
    /// 已分配 seq 的事件转发通道（单一写者由会话常驻 sequencer 独占分配）。
    sequenced_tx: tokio::sync::broadcast::Sender<(u64, EventKind)>,
    /// pending 权限请求表（`ServerPrompter` 共享）。`TokioMutex` 因 `prompt` 在
    /// `timeout().await` 上下文中持有锁。
    pub pending_permissions: PendingPermissions,
    /// turn 串行锁（同一 session 同一时刻只允许一个 turn）。`TokioMutex` 因锁跨
    /// `run_turn().await` 持有（不能跨 await 持有 `std::sync::Mutex`）。
    pub turn_lock: TokioMutex<()>,
    /// 排队 turn 信号量：HTTP 每次 POST /messages spawn 一个 task
    /// 阻塞在 `turn_lock`——无上限可无限堆积（C-07 资源不可耗尽）。容量
    /// `TURN_QUEUE_LIMIT`，`try_acquire_owned` 失败即 429（客户端应稍后重试）。
    /// `Arc` 因 permit 需跨 task 边界 owned 持有。
    pub turn_queue: std::sync::Arc<tokio::sync::Semaphore>,
    /// 任务列表快照（由 `Event::TaskUpdated` 订阅者维护，纯内存态）。
    /// `StdMutex` 因仅做 `Vec` 查/改（无 async 上下文）。任务权威源是
    /// `TaskStore`（tools crate），此字段只用于 HTTP 查询返回。
    pub task_state: StdMutex<Vec<Task>>,
    /// SSE 活动订阅者计数：空闲驱逐跳过有活跃订阅者的会话。
    pub sse_subscribers: std::sync::atomic::AtomicUsize,
    /// 会话已删除标志：置位后已排队的 turn 不再执行。
    closed: std::sync::atomic::AtomicBool,
    /// 首轮自动短标题是否已触发（避免每轮重复调用摘要模型）。
    title_generated: std::sync::atomic::AtomicBool,
    /// 会话关闭信号：取消后台任务（TaskUpdated 镜像与 sequencer），打破强引用环。
    shutdown: CancellationToken,
}

impl ServerSession {
    /// 创建新会话状态（启动 Per-Session Actor）。
    fn new(runtime: Arc<Runtime>, pending: PendingPermissions) -> Self {
        let (sequenced_tx, _) = tokio::sync::broadcast::channel(1024);
        let actor = SessionHandle::spawn(Arc::clone(&runtime));
        Self {
            runtime,
            actor,
            cursor: TokioMutex::new(EventCursor::new(1024)),
            sequenced_tx,
            pending_permissions: pending,
            turn_lock: TokioMutex::new(()),
            turn_queue: std::sync::Arc::new(tokio::sync::Semaphore::new(TURN_QUEUE_LIMIT)),
            task_state: StdMutex::new(Vec::new()),
            sse_subscribers: std::sync::atomic::AtomicUsize::new(0),
            closed: std::sync::atomic::AtomicBool::new(false),
            title_generated: std::sync::atomic::AtomicBool::new(false),
            shutdown: CancellationToken::new(),
        }
    }

    /// 返回会话 ID。
    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        &self.runtime.session().id
    }

    /// 返回会话关闭取消令牌（供 SSE 订阅任务在会话删除或服务端停机时立即退出，释放 `Arc<ServerSession>`）。
    #[must_use]
    pub(crate) fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// 会话是否已被删除或关闭（供排队的控制操作如 `/undo` 跳过已销毁会话）。
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 分配 seq 并广播事件；仅将非瞬态状态事件写入 1024 槽 `EventCursor` 历史环。
    ///
    /// 高频瞬态事件（`Token`/`ReasoningDelta`/`LlmRetrying`）仅分配单调递增 seq 并直通
    /// `sequenced_tx` 实时广播，免去每 token 的 `serde_json::Value` 堆分配，且绝不冲刷状态重放环。
    pub async fn push_event(&self, event: &Event) -> u64 {
        let kind = EventKind::from(event);
        if event.is_ephemeral() {
            let seq = {
                let mut cursor = self.cursor.lock().await;
                cursor.allocate_ephemeral_seq()
            };
            let _ = self.sequenced_tx.send((seq, kind));
            return seq;
        }
        let json = serde_json::to_value(&kind).unwrap_or(serde_json::Value::Null);
        let is_persisted = minicoding_core::storage::try_persist(event).is_some();
        let runtime_durable = if is_persisted {
            self.runtime.durable_seq().await
        } else {
            0
        };
        let seq = {
            let mut cursor = self.cursor.lock().await;
            let durable_opt = if is_persisted && runtime_durable > cursor.durable_seq() {
                Some(cursor.durable_seq().saturating_add(1).min(runtime_durable))
            } else {
                None
            };
            cursor.push_with_durable(json, durable_opt)
        };
        let _ = self.sequenced_tx.send((seq, kind));
        seq
    }

    /// 按 Runtime 持久化进度播种 cursor。
    ///
    /// 懒恢复/首次 turn 的 `init_event_stream` 之后调用：cursor 从持久化流
    /// 最大 seq 之后连续编号（不再从 1 撞号），且 `Last-Event-ID ≤ persisted`
    /// 的重连可走 durable recovery。取 max 幂等，重复调用安全。
    pub async fn seed_cursor_from_runtime(&self) {
        let persisted = self.runtime.next_event_seq().await.saturating_sub(1);
        self.cursor.lock().await.seed(persisted);
    }

    /// 订阅已分配 seq 的事件流（实时推送用）。
    ///
    /// 返回 `(seq, EventKind)` 广播 receiver——事件已由单一写者（sequencer task）
    /// 分配 seq 并写入 ring buffer，订阅端直接转发即可，不触碰 `cursor`。
    #[must_use]
    pub fn subscribe_sequenced(&self) -> tokio::sync::broadcast::Receiver<(u64, EventKind)> {
        self.sequenced_tx.subscribe()
    }

    /// 从 `after_seq` 之后重放事件（SSE 恢复用），返回 `(cursor_seq, Value)` 列表。
    pub async fn replay_after(&self, after_seq: u64) -> Option<Vec<(u64, serde_json::Value)>> {
        let durable_after = {
            let cursor = self.cursor.lock().await;
            match cursor.classify_replay(after_seq) {
                minicoding_protocol::cursor::ReplayOutcome::Buffer(replay) => {
                    return Some(replay.into_iter().map(|(s, v)| (s, v.clone())).collect());
                }
                minicoding_protocol::cursor::ReplayOutcome::NeedsDurable => {
                    cursor.translate_cursor_to_durable(after_seq)?
                }
                minicoding_protocol::cursor::ReplayOutcome::Unrecoverable => return None,
            }
        };

        let durable_seq = self.runtime.durable_seq().await;
        if durable_after > durable_seq {
            return None;
        }

        let event_store = self.runtime.event_store();
        let records = event_store
            .load_after(&self.runtime.session().id, durable_after)
            .await
            .ok()?;
        if records.is_empty() {
            return None;
        }

        // Map persisted durable_seq back into the live cursor sequence space so SSE `id:` stays monotonic,
        // then append any newer non-persisted live ring-buffer events (`seq > max_mapped`) to avoid gaps.
        let cursor = self.cursor.lock().await;
        let mut result = Vec::with_capacity(records.len());
        for record in records {
            let mapped_seq = cursor.cursor_seq_for_durable(record.seq);
            let kind = minicoding_protocol::event::EventKind::from_persisted(&record.event);
            let json = serde_json::to_value(&kind).unwrap_or(serde_json::Value::Null);
            result.push((mapped_seq, json));
        }
        let max_mapped = result.last().map_or(after_seq, |(s, _)| *s);
        result.extend(cursor.buffered_after(max_mapped));
        Some(result)
    }
}

/// 多会话管理器。
pub struct SessionManager {
    /// 活跃会话表。`std::sync::Mutex` 因仅做 `HashMap` 查/增/删（纯数据，非 IO 资源），
    /// 按 tokio 官方建议用阻塞锁——避免 `async fn(&self, &str)` 的 future 借用
    /// `&self` 与 axum Handler HRTB 冲突。
    sessions: std::sync::Mutex<HashMap<SessionId, Arc<ServerSession>>>,
    /// 每会话最近活跃时刻（空闲驱逐用）。访问/发消息时刷新。
    last_activity: std::sync::Mutex<HashMap<SessionId, std::time::Instant>>,
    /// 默认 Runtime 构造参数（从 CLI/env 读取，CreateSession 时使用）。
    default_params: ServerRuntimeParams,
    /// 权限交互超时（默认 300s）。
    permission_timeout: Duration,
    /// 磁盘会话访问（`~/.minicoding/sessions/`，与 `build_runtime` 共用目录）。
    /// `None` 表示会话目录不可用（降级为纯内存会话，不持久化不恢复）。
    disk: Option<DiskSessionStore>,
}

/// 磁盘会话存储访问（列表合并 + 懒恢复用，唯一必选 SQLite WAL 主库；热路径无历史 JSONL 回退）。
struct DiskSessionStore {
    bundle: StorageBundle,
}

/// 从快照恢复的会话安全上下文（v3 snapshot schema）。
///
/// `permission_mode` 为 `None` 表示旧快照（无字段）或值不可解析——恢复侧回落
/// server 启动默认并告警。`sandbox_preset` 仅用于对比告警（preset 变更是进程级
/// 启动决策，不热切换，C-22）。
struct RestoredSecurityContext {
    permission_mode: Option<PermissionMode>,
    sandbox_preset: Option<String>,
    compacted_through_message_id: Option<String>,
}

/// 快照中的 `permission_mode` 字符串 → `PermissionMode`。
///
/// 写入侧用 serde 规范序列化（`rename_all = "snake_case"`，如 `"plan"`），此处
/// 走同一规范反序列化，未知字符串返回 `None` 由调用方告警回落。
fn parse_permission_mode(raw: &str) -> Option<PermissionMode> {
    serde_json::from_value(serde_json::Value::String(raw.to_string())).ok()
}

impl std::fmt::Debug for SessionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionManager")
            .field("permission_timeout", &self.permission_timeout)
            .finish_non_exhaustive()
    }
}

impl SessionManager {
    /// 创建 `SessionManager`。
    ///
    /// `default_params` 是 `CreateSession` 未指定 provider/model 时的默认参数。
    /// 磁盘会话目录不可用时降级为纯内存会话（不持久化、不恢复），
    /// 避免 `sessions_dir` 失败（如 HOME 未设置）导致 server 无法启动。
    #[must_use]
    pub fn new(default_params: ServerRuntimeParams, permission_timeout: Duration) -> Self {
        let backend = minicoding_core::config::load_config()
            .map_or(StorageBundle::default_backend(), |c| c.storage.backend);
        let disk = StorageBundle::open_default(backend)
            .ok()
            .map(|bundle| DiskSessionStore { bundle });
        Self {
            sessions: std::sync::Mutex::new(HashMap::new()),
            last_activity: std::sync::Mutex::new(HashMap::new()),
            default_params,
            permission_timeout,
            disk,
        }
    }

    /// 返回默认 Runtime 构造参数的引用（HTTP `CreateSession` handler 用）。
    #[must_use]
    pub fn default_params(&self) -> &ServerRuntimeParams {
        &self.default_params
    }

    /// 创建新会话。
    ///
    /// `params_override` 为 `Some` 时覆盖默认参数（如客户端指定 provider/model）。
    /// 构造 `ServerPrompter` + `Runtime`，注册到 sessions map。
    ///
    /// `build_runtime` 是同步函数（构造 Runtime 不涉及 await），同步返回。
    ///
    /// # Errors
    /// Runtime 构造失败时返回 `SessionManagerError::BuildFailed`。
    pub fn create_session(
        &self,
        params_override: Option<ServerRuntimeParams>,
    ) -> Result<Arc<ServerSession>, SessionManagerError> {
        // 入口机会式清扫空闲会话
        self.evict_idle_sessions();
        let params = params_override.unwrap_or_else(|| self.default_params.clone());
        let pending: PendingPermissions = Arc::new(TokioMutex::new(HashMap::new()));
        let prompter: Arc<dyn minicoding_core::policy::PermissionPrompter> = Arc::new(
            ServerPrompter::new(pending.clone(), self.permission_timeout),
        );
        self.build_and_insert(&params, prompter, pending, None)
    }

    /// 构造 Runtime 并注册到会话表（`create_session`/`restore_session` 共用）。
    ///
    /// `preloaded` 为 `Some` 时构造的 Runtime 使用该会话（恢复历史会话用，
    /// 见 `restore_session`）。调用方需在恢复路径另行调用 `restore_history`/
    /// `init_event_stream`。
    ///
    /// # Errors
    /// Runtime 构造失败时返回 `SessionManagerError::BuildFailed`。
    fn build_and_insert(
        &self,
        params: &ServerRuntimeParams,
        prompter: Arc<dyn minicoding_core::policy::PermissionPrompter>,
        pending: PendingPermissions,
        preloaded: Option<Session>,
    ) -> Result<Arc<ServerSession>, SessionManagerError> {
        let shared = self.disk.as_ref().map(|d| d.bundle.clone());
        let runtime = build_runtime_with_storage(params, prompter, preloaded, shared)
            .map_err(|e| SessionManagerError::BuildFailed(e.to_string()))?;
        Ok(self.insert_session(Arc::new(runtime), pending))
    }

    /// 内部：把构造好的 Runtime 注册到会话表（含 `TaskUpdated` 订阅镜像）。
    ///
    /// 先查重（并发恢复竞争时复用已注册会话，避免重复 spawn 订阅循环），
    /// 再 spawn 常驻 `Event::TaskUpdated` 订阅，把任务快照写入 `task_state`
    /// （供 HTTP 查询）。
    fn insert_session(
        &self,
        runtime: Arc<Runtime>,
        pending: PendingPermissions,
    ) -> Arc<ServerSession> {
        self.insert_session_checked(runtime, pending).0
    }

    /// 原子查重注册会话，返回 `(会话引用, 是否由本次调用首次插入)`，供 `restore_session` 避免并发败者重复改写胜者状态。
    fn insert_session_checked(
        &self,
        runtime: Arc<Runtime>,
        pending: PendingPermissions,
    ) -> (Arc<ServerSession>, bool) {
        let session_id = runtime.session().id.clone();
        {
            let guard = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = guard.get(&session_id) {
                return (existing.clone(), false);
            }
        }
        let session = Arc::new(ServerSession::new(runtime, pending));

        // Double-check under mutex to keep concurrent get_or_load races atomic without spawning duplicate tasks.
        {
            let mut guard = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = guard.get(&session_id) {
                let existing = existing.clone();
                drop(guard);
                session.actor.shutdown();
                return (existing, false);
            }
            guard.insert(session_id, session.clone());
            // Metrics：活跃会话数 gauge
            metrics::set_active_sessions(guard.len() as u64);
        }

        Self::spawn_session_tasks(&session);
        (session, true)
    }

    /// 为已确认注册的会话启动单一后台 sequencer 任务（同时镜像 `TaskUpdated` 并推送 cursor/SSE）。
    ///
    /// 合并原双订阅循环为单一任务：流式 `Token` 高频到达时减少 50% 的事件克隆与 Tokio 唤醒开销；
    /// 仅持有 `Weak<ServerSession>` 并监听 `shutdown` 令牌，避免强引用循环。
    fn spawn_session_tasks(session: &Arc<ServerSession>) {
        let weak_seq = Arc::downgrade(session);
        let shutdown_seq = session.shutdown.clone();
        let mut rx_seq = session.runtime.events().subscribe();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = shutdown_seq.cancelled() => break,
                    recv = rx_seq.recv() => {
                        match recv {
                            Ok(event) => {
                                let Some(sequencer) = weak_seq.upgrade() else {
                                    break;
                                };
                                if let Event::TaskUpdated { ref task } = event {
                                    let mut state = sequencer
                                        .task_state
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    if let Some(existing) = state.iter_mut().find(|t| t.id == task.id) {
                                        *existing = task.clone();
                                    } else {
                                        state.push(task.clone());
                                    }
                                }
                                sequencer.push_event(&event).await;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                tracing::warn!(skipped = n, "SessionManager sequencer lagged");
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        });
    }

    /// 查找会话（同步——`std::sync::Mutex` 的 `HashMap` 查找不需 await）。
    ///
    /// 同步函数消除 `async fn(&self, &str)` 的 future 生命周期参数，
    /// 避免 axum Handler HRTB 冲突。
    #[must_use]
    pub fn get(&self, session_id: &str) -> Option<Arc<ServerSession>> {
        let guard = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(session_id).cloned()
    }

    /// 获取会话；内存未加载时从磁盘懒恢复（重启后历史会话可）。
    ///
    /// 所有会话访问入口（HTTP/NDJSON/ACP/workspace）应走此方法而非 `get`，
    /// 否则重启前的会话将 404。
    ///
    /// # Errors
    /// 会话不存在（内存 + 磁盘均无）时返回 `NotFound`；恢复失败时返回
    /// `BuildFailed`（磁盘数据损坏、Runtime 构造失败等）。
    pub async fn get_or_load(
        &self,
        session_id: &str,
    ) -> Result<Arc<ServerSession>, SessionManagerError> {
        if let Some(session) = self.get(session_id) {
            self.touch_activity(session_id);
            return Ok(session);
        }
        self.restore_session(session_id).await.inspect(|_| {
            self.touch_activity(session_id);
        })
    }

    /// 从磁盘恢复历史会话（懒加载，基于快照与事件流重放）。
    ///
    /// 流程：磁盘加载 `Session`（snapshot + 事件流重放优先，消息日志回退）→
    /// `build_runtime` 预加载该会话 → `restore_history` 回填上下文 →
    /// `init_event_stream`（幂等，新/旧会话均安全）→ 注册到会话表。
    /// 恢复后 `Runtime` 的 `workdir` 为会话原工作目录（事件流/Snapshot 中的值），
    /// 使文件工具/sandbox/journal 与创建时一致。
    ///
    /// 快照带 `permission_mode`
    /// 时经 `plan_controller().set_mode` 还原原权限模式（plan/full-access 等语义
    /// 跨重启保持）；旧快照（v3 前）无该字段则回落 server 启动默认并显式 warn。
    /// `sandbox_preset` 仅对比告警——preset 变更是进程级启动决策（C-22 需显式
    /// 选定 + 二次确认），不做热切换。
    ///
    /// # Errors
    /// 会话不存在时返回 `NotFound`；磁盘加载或 Runtime 构造失败时返回
    /// `BuildFailed`。
    async fn restore_session(
        &self,
        session_id: &str,
    ) -> Result<Arc<ServerSession>, SessionManagerError> {
        let Some(disk) = &self.disk else {
            return Err(SessionManagerError::NotFound(session_id.to_string()));
        };
        // 1. 从磁盘加载会话（事件流重放优先，消息日志回退）
        let (session, security) = self.load_session_from_disk(disk, session_id).await?;
        // 2. 构造 Runtime（预加载会话；workdir 与快照恢复的 permission_mode 在构造期直接注入，
        //    避免每次冷会话恢复都向 SQLite 追加冗余 `PermissionModeChanged` 事件）。
        let mut params = self.default_params.clone();
        params.workdir = session.workdir.clone();
        params.sandbox_policy = params.sandbox_policy.with_workdir(&params.workdir);
        if let Some(sec) = &security {
            if let Some(mode) = sec.permission_mode {
                params.permission_mode = mode;
                tracing::info!(
                    session = %session_id,
                    mode = ?mode,
                    "permission_mode restored from snapshot"
                );
            } else {
                tracing::warn!(
                    session = %session_id,
                    "snapshot has no persisted permission_mode (pre-v3 snapshot); \
                     falling back to server default"
                );
            }
            if let Some(preset) = &sec.sandbox_preset {
                let current = params.sandbox_policy.preset_tag();
                if preset != current {
                    tracing::warn!(
                        session = %session_id,
                        snapshot_preset = %preset,
                        current_preset = current,
                        "sandbox preset differs from snapshot; keeping process-level preset \
                         (preset changes require process restart, no hot switch)"
                    );
                }
            }
        }
        let pending: PendingPermissions = Arc::new(TokioMutex::new(HashMap::new()));
        let prompter: Arc<dyn minicoding_core::policy::PermissionPrompter> = Arc::new(
            ServerPrompter::new(pending.clone(), self.permission_timeout),
        );
        let shared = self.disk.as_ref().map(|d| d.bundle.clone());
        let runtime = build_runtime_with_storage(&params, prompter, Some(session), shared)
            .map_err(|e| SessionManagerError::BuildFailed(e.to_string()))?;
        if let Some(compacted_id) = security
            .as_ref()
            .and_then(|sec| sec.compacted_through_message_id.as_ref())
        {
            runtime.set_compacted_through_message_id(Some(compacted_id.clone()));
        }
        let runtime = Arc::new(runtime);
        // 3. 回填历史上下文到 ContextManager + 初始化事件流（幂等：确保重启/驱逐重载后 LLM 与 ACP `session/load` 完整保留上下文）
        runtime
            .restore_history()
            .await
            .map_err(|e| SessionManagerError::BuildFailed(e.to_string()))?;
        runtime
            .init_event_stream()
            .await
            .map_err(|e| SessionManagerError::BuildFailed(e.to_string()))?;
        // 4. 原子查重注册：并发恢复败者直接返回胜者，避免重复改写胜者任务快照与 cursor。
        let (session, inserted) = self.insert_session_checked(runtime, pending);
        if !inserted {
            return Ok(session);
        }
        if let Some(sqlite) = disk.bundle.sqlite_store()
            && let Ok(persisted_tasks) =
                sqlite.load_tasks_for_session(&session_id.to_string()).await
            && !persisted_tasks.is_empty()
        {
            let mut state = session
                .task_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.is_empty() {
                *state = persisted_tasks;
            }
        }
        // 5. 按持久化进度播种 SSE cursor——此后新事件 seq 与重启前连续，Last-Event-ID 重连可走 durable recovery。
        session.seed_cursor_from_runtime().await;
        Ok(session)
    }

    /// 删除会话：置位 `closed`、触发取消信号（回收后台任务），并从活跃表移除。
    pub fn delete(&self, session_id: &str) -> bool {
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(session) = guard.get(session_id) {
            session
                .closed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            session.actor.shutdown();
            session.runtime.root_cancel_token().cancel();
            session.shutdown.cancel();
        }
        let removed = guard.remove(session_id).is_some();
        if removed {
            // Metrics：活跃会话数 gauge
            metrics::set_active_sessions(guard.len() as u64);
        }
        drop(guard);
        self.last_activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session_id);
        removed
    }

    /// 仅当会话既无在跑 turn（`turn_lock` 未被占用）又无活跃 SSE 订阅者时原子摘除并关闭，
    /// 消除空闲驱逐检查与删除之间的 TOCTOU 竞态。
    pub(super) fn delete_if_idle(&self, session_id: &str) -> bool {
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(session) = guard.get(session_id) else {
            drop(guard);
            self.last_activity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(session_id);
            return false;
        };
        let busy = session.turn_lock.try_lock().is_err();
        let has_subscriber = session
            .sse_subscribers
            .load(std::sync::atomic::Ordering::Acquire)
            > 0;
        if busy || has_subscriber {
            return false;
        }
        session
            .closed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        session.actor.shutdown();
        session.runtime.root_cancel_token().cancel();
        session.shutdown.cancel();
        guard.remove(session_id);
        metrics::set_active_sessions(guard.len() as u64);
        drop(guard);
        self.last_activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session_id);
        true
    }

    /// 优雅关闭全部活跃内存会话（HTTP Server 收到 Ctrl-C / SIGTERM 停机时调用，回收所有 Actor 与 MCP/SSE 任务）。
    pub fn shutdown_all(&self) {
        let drained: Vec<Arc<ServerSession>> = {
            let mut guard = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let list = guard.drain().map(|(_, s)| s).collect();
            metrics::set_active_sessions(0);
            list
        };
        for session in drained {
            session
                .closed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            session.actor.shutdown();
            session.runtime.root_cancel_token().cancel();
            session.shutdown.cancel();
        }
        self.last_activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// 彻底删除会话（内存活跃句柄 + SQLite 主库 O(1) 主键删除），防止 Web 侧栏删除后轮询“复活”。
    ///
    /// 历史只读 JSONL 文件不作破坏性删除；若会话存在于内存或 SQLite 中，均确保删除后 `GET /sessions` 不再返回。
    pub async fn delete_persistent(&self, session_id: &str) -> bool {
        let removed_mem = self.delete(session_id);
        let sid = session_id.to_string();
        let removed_disk = if let Some(sqlite) =
            self.disk.as_ref().and_then(|d| d.bundle.sqlite_store())
        {
            match tokio::task::spawn_blocking(move || {
                sqlite.delete_session_returning_deleted_sync(&sid)
            })
            .await
            {
                Ok(Ok(existed)) => existed,
                Ok(Err(e)) => {
                    tracing::warn!(session = %session_id, error = %e, "delete session from sqlite failed");
                    false
                }
                Err(e) => {
                    tracing::warn!(session = %session_id, error = %e, "delete session task join failed");
                    false
                }
            }
        } else {
            false
        };
        let sid_cp = session_id.to_string();
        let _ = tokio::task::spawn_blocking(move || {
            minicoding_store::ShadowGitCheckpointStore::remove_session_index_default(&sid_cp);
        })
        .await;
        removed_mem || removed_disk
    }

    /// 持久化设置会话标题（支持冷会话免懒加载直接改名，对齐 ACP `session/set_title`）。
    ///
    /// 返回 `Ok(true)` 表示已持久化；`Ok(false)` 表示会话不存在。
    ///
    /// # Errors
    /// 持久化写入失败时返回 `SessionManagerError::BuildFailed`。
    pub async fn set_session_title(
        &self,
        session_id: &str,
        title: &str,
    ) -> Result<bool, SessionManagerError> {
        let loaded = self.get(session_id);
        let is_loaded = loaded.is_some();
        if let Some(s) = &loaded {
            // 手动重命名已锁定标题，置位 `title_generated` 避免首轮结束后浪费后台自动标题 LLM 调用。
            s.title_generated
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let Some(sqlite) = self.disk.as_ref().and_then(|d| d.bundle.sqlite_store()) else {
            return Ok(is_loaded);
        };
        let sid = session_id.to_string();
        let title_owned = title.to_string();
        tokio::task::spawn_blocking(move || {
            sqlite.set_session_title_sync(&sid, &title_owned, is_loaded)
        })
        .await
        .map_err(|e| SessionManagerError::BuildFailed(format!("set_session_title join: {e}")))?
        .map_err(|e| SessionManagerError::BuildFailed(format!("set_session_title sqlite: {e}")))
    }

    /// 解析权限请求（HTTP `POST /permissions/{pid}` 调用）。
    ///
    /// 查找 pending map，发送决策到 `ServerPrompter` 的 oneshot channel。
    ///
    /// # Errors
    /// 权限请求不存在（已 resolved 或超时）时返回 `PermissionNotFound`。
    pub async fn resolve_permission(
        &self,
        session_id: &str,
        permission_id: &str,
        decision: Decision,
    ) -> Result<(), SessionManagerError> {
        let session = self.get_or_load(session_id).await?;
        self.resolve_in_loaded(&session, permission_id, decision)
            .await
    }

    /// 在指定（已加载）会话中解析 pending permission。
    async fn resolve_in_loaded(
        &self,
        session: &Arc<ServerSession>,
        permission_id: &str,
        decision: Decision,
    ) -> Result<(), SessionManagerError> {
        let mut guard = session.pending_permissions.lock().await;
        match guard.remove(permission_id) {
            Some(entry) => {
                let _ = entry.tx.send(decision);
                Ok(())
            }
            None => Err(SessionManagerError::PermissionNotFound(
                permission_id.to_string(),
            )),
        }
    }

    /// 发送用户消息并驱动 turn（阻塞至 turn 完成）。
    ///
    /// **设计原因**：关联函数（非 `&self` 方法）+ owned `Arc<SessionManager>` 参数，
    /// 返回的 future 无外部借用（`'static`），避免 `async fn(&self, ..)` 与 axum
    /// `Handler` trait HRTB 的冲突。
    ///
    /// 内部获取 `turn_lock`（串行化），调用 `Runtime::run_turn`。
    /// 事件 seq 分配由会话级常驻 sequencer task 统一负责（见 `insert_session`）。
    ///
    /// # Errors
    /// - 会话不存在：`NotFound`；
    /// - `run_turn` 失败：透传 `RuntimeError`。
    pub async fn send_message_boxed(
        mgr: Arc<SessionManager>,
        session_id: String,
        text: String,
    ) -> Result<TurnOutcome, SessionManagerError> {
        Self::send_user_input_boxed(mgr, session_id, UserInput::from_text(text)).await
    }

    /// 发送完整多模态 [`UserInput`]（含图片/文件附件与 `context_hint`）并串行执行 turn。
    ///
    /// # Errors
    /// - 会话不存在：`NotFound`；
    /// - `run_turn` 失败：透传 `RuntimeError`。
    pub async fn send_user_input_boxed(
        mgr: Arc<SessionManager>,
        session_id: String,
        user_input: UserInput,
    ) -> Result<TurnOutcome, SessionManagerError> {
        let session = mgr.get_or_load(&session_id).await?;

        // 获取 turn 锁（串行化：同一 session 同时只有一个 turn）
        let _turn_guard = session.turn_lock.lock().await;

        //  已删除会话不再执行 turn（DELETE 后置位 closed；此前排队的
        // task 拿到锁后仍会跑完整 turn 并写存储——"已删除"后消息仍在产生）。
        if session.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(SessionManagerError::NotFound(session_id));
        }

        // Event Sourcing：通过 Per-Session Actor 串行初始化事件流并驱动 turn
        let actor = session.actor.clone();
        actor
            .init_event_stream()
            .await
            .map_err(|e| SessionManagerError::BuildFailed(e.to_string()))?;
        session.seed_cursor_from_runtime().await;

        let result = actor.submit_turn(user_input).await;

        match result {
            Ok(outcome) => {
                // 首轮正常结束后后台异步生成简洁语义标题（best-effort，不阻塞响应，每个会话至多触发一次）。
                if matches!(outcome, TurnOutcome::Finished(_))
                    && !session
                        .title_generated
                        .swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    let actor_bg = actor.clone();
                    let sid_bg = session_id.clone();
                    tokio::spawn(async move {
                        if let Err(e) = actor_bg.summarize().await {
                            tracing::debug!(
                                session = %sid_bg,
                                error = %e,
                                "auto session title skipped (best-effort)"
                            );
                        }
                    });
                }
                Ok(outcome)
            }
            Err(e) => Err(SessionManagerError::BuildFailed(e.to_string())),
        }
    }

    /// 仅在会话已加载到内存时触发取消（供 `DELETE /sessions/{id}` 专用，避免为删除冷会话而懒加载整套 Runtime）。
    #[must_use]
    pub fn cancel_if_loaded(&self, session_id: &str) -> bool {
        let session = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .cloned();
        if let Some(s) = session {
            s.actor.cancel();
            true
        } else {
            false
        }
    }

    /// 取消当前 turn（经 Per-Session Actor 即时触发，永不阻塞于运行中 turn）。
    ///
    /// # Errors
    /// 会话不存在时返回 `NotFound`。
    pub async fn cancel(&self, session_id: &str) -> Result<(), SessionManagerError> {
        let session = self.get_or_load(session_id).await?;
        session.actor.cancel();
        Ok(())
    }

    /// 获取会话消息快照（`GET /sessions/{id}` 用）。
    ///
    /// # Errors
    /// - 会话不存在：`NotFound`；
    /// - `Storage::load` 失败：`BuildFailed`。
    pub async fn get_messages(
        &self,
        session_id: &str,
    ) -> Result<Vec<Message>, SessionManagerError> {
        let session = self.get_or_load(session_id).await?;
        // 从 storage 加载完整消息历史
        let storage = session.runtime.storage();
        let messages = storage
            .load(&session.runtime.session().id)
            .await
            .map_err(|e| SessionManagerError::BuildFailed(e.to_string()))?;
        Ok(messages)
    }
}

#[path = "session_restore.rs"]
mod session_restore;

#[cfg(test)]
#[path = "session_mgr_tests.rs"]
mod tests;
