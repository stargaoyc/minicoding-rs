//! Per-Session Actor 模型与不可变工作区快照（RFC-0002 Track B）。
//!
//! 职责：
//! - [`WorkspaceSnapshot`]：将 `workdir` 与 `sandbox_policy` 封装为原子整体替换的不可变快照；
//! - [`SessionActor`]：每个活跃会话独占一个异步 Actor 任务，经 `tokio::select!` 并行响应
//!   控制命令（`CancelTurn` / `SwitchWorkspace` / `SetModel` / `Undo` / `Shutdown`）与正在运行的 turn；
//! - [`SessionHandle`]：轻量、`Clone + Send + Sync` 的控制句柄，经 `watch::Receiver<SessionStatus>`
//!   提供零锁实时状态读取，统一服务 Server、TUI 与 SDK。

use super::event::EventBus;
use super::rt::{Runtime, TurnPhase};
use crate::context::{CompactionSummary, ContextBreakdown};
use crate::journal::{RewindMode, RewindReport, UndoReport};
use crate::model::{RuntimeError, SessionId, TurnOutcome, UserInput};
use crate::policy::PermissionMode;
use crate::sandbox::SandboxPolicy;
use camino::Utf8PathBuf;
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// 控制通道默认容量（足以承载并发状态查询、取消与管理命令，防止无界堆积）。
const ACTOR_CHANNEL_CAPACITY: usize = 64;

/// 排队等待执行的 `FollowUp` 轮次上限（C-07 防无界内存堆积）。
pub const MAX_FOLLOW_UP_QUEUE: usize = 8;

/// 不可变工作区快照：确保 `workdir` 与 `sandbox_policy` 永远保持原子一致。
#[derive(Debug, Clone)]
pub struct WorkspaceSnapshot {
    pub workdir: Utf8PathBuf,
    pub sandbox_policy: SandboxPolicy,
}

impl WorkspaceSnapshot {
    /// 构造工作区快照。
    #[must_use]
    pub fn new(workdir: Utf8PathBuf, sandbox_policy: SandboxPolicy) -> Self {
        Self {
            workdir,
            sandbox_policy,
        }
    }

    /// 以新工作目录生成重锚定后的新快照。
    #[must_use]
    pub fn with_workdir(&self, workdir: Utf8PathBuf) -> Self {
        let sandbox_policy = self.sandbox_policy.with_workdir(&workdir);
        Self {
            workdir,
            sandbox_policy,
        }
    }
}

/// 面向前端、Server 与 TUI 的零锁只读会话状态快照（经 `tokio::sync::watch` 实时广播）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStatus {
    pub session_id: SessionId,
    pub phase: TurnPhase,
    pub model: String,
    pub workdir: Utf8PathBuf,
    pub permission_mode: PermissionMode,
    pub durable_seq: u64,
    pub next_event_seq: u64,
    pub queued_follow_ups: usize,
    /// 本会话累计估算美元花费（微美元：`$1.00 = 1_000_000`）。
    pub cost_usd_micros: u64,
    /// 本会话 Prompt Cache 累计命中率十分位（`0..=1000` 表示 `0.0%..=100.0%`）。
    pub cache_hit_pct_x10: u16,
}

/// 投递给 [`SessionActor`] 的强类型控制命令。
pub enum SessionCommand {
    InitEventStream {
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    RestoreHistory {
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    SubmitTurn {
        input: UserInput,
        reply: oneshot::Sender<Result<TurnOutcome, RuntimeError>>,
    },
    /// 轮中实时纠偏：若存在运行中 turn 则压入 steering 队列，否则立即启动新 turn。
    Steer {
        input: UserInput,
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    /// 队列续接：空闲时立即执行，忙时排入有界 `follow_up_queue` 顺序执行。
    QueueFollowUp {
        input: UserInput,
        reply: oneshot::Sender<Result<TurnOutcome, RuntimeError>>,
    },
    /// 即时取消当前运行中的 turn（永不阻塞于 turn 执行）。
    CancelTurn,
    SwitchWorkspace {
        target: Utf8PathBuf,
        reply: oneshot::Sender<Result<bool, RuntimeError>>,
    },
    SetModel {
        model: String,
        reply: oneshot::Sender<()>,
    },
    SetPermissionMode {
        mode: PermissionMode,
        reply: oneshot::Sender<()>,
    },
    Undo {
        steps: usize,
        reply: oneshot::Sender<Result<UndoReport, RuntimeError>>,
    },
    Summarize {
        reply: oneshot::Sender<Result<Option<String>, RuntimeError>>,
    },
    /// 主动触发结构化上下文压缩（`/compact [focus]`）。
    Compact {
        focus: Option<String>,
        reply: oneshot::Sender<Result<CompactionSummary, RuntimeError>>,
    },
    /// 查询上下文各部分 token 占比（`/context`）。
    ContextBreakdown {
        reply: oneshot::Sender<ContextBreakdown>,
    },
    /// 独立 Shadow Git 工作区与对话回溯（`/rewind [steps]`）。
    Rewind {
        steps: usize,
        mode: RewindMode,
        reply: oneshot::Sender<Result<RewindReport, RuntimeError>>,
    },
    /// 撤销最近一次 `/rewind`（`/redo-rewind`）。
    RedoRewind {
        reply: oneshot::Sender<Result<RewindReport, RuntimeError>>,
    },
    /// 查询本会话累计 token、Prompt Cache 命中率与美元成本（`/cost`）。
    CostStats {
        reply: oneshot::Sender<crate::provider::SessionCostStats>,
    },
    /// 优雅关闭 Actor：取消运行中 turn、等待收尾并退出循环。
    Shutdown,
}

struct ActiveTurn {
    handle: JoinHandle<Result<TurnOutcome, RuntimeError>>,
    reply: oneshot::Sender<Result<TurnOutcome, RuntimeError>>,
}

/// 单会话独占 Actor，串行化所有状态变更并在 turn 执行期间即时响应 `CancelTurn` / `Steer` / `Shutdown`。
pub struct SessionActor {
    runtime: Arc<Runtime>,
    cmd_rx: mpsc::Receiver<SessionCommand>,
    status_tx: watch::Sender<SessionStatus>,
    active_turn: Option<ActiveTurn>,
    follow_up_queue: VecDeque<(
        UserInput,
        oneshot::Sender<Result<TurnOutcome, RuntimeError>>,
    )>,
}

impl SessionActor {
    /// 启动 Per-Session Actor 任务并返回可克隆的 [`SessionHandle`]。
    ///
    /// # Panics
    /// 必须在活跃的 Tokio 运行时上下文中调用。
    #[must_use]
    pub fn spawn(runtime: Arc<Runtime>) -> SessionHandle {
        let (cmd_tx, cmd_rx) = mpsc::channel(ACTOR_CHANNEL_CAPACITY);
        let initial = build_status_sync(&runtime);
        let (status_tx, status_rx) = watch::channel(initial);
        let events = runtime.events().clone();
        let session_id = runtime.session().id.clone();
        let cancel_root = runtime.root_cancel_token.clone();
        let runtime_ref = Arc::clone(&runtime);

        let actor = Self {
            runtime,
            cmd_rx,
            status_tx,
            active_turn: None,
            follow_up_queue: VecDeque::new(),
        };
        tokio::spawn(actor.run());

        SessionHandle {
            session_id,
            cmd_tx,
            status_rx,
            events,
            cancel_root,
            runtime: runtime_ref,
        }
    }

    async fn run(mut self) {
        loop {
            tokio::select! {
                biased;
                maybe_cmd = self.cmd_rx.recv() => {
                    let Some(cmd) = maybe_cmd else {
                        self.drain_on_shutdown().await;
                        break;
                    };
                    if !self.handle_command(cmd).await {
                        break;
                    }
                }
                join_res = poll_active(&mut self.active_turn), if self.active_turn.is_some() => {
                    if let Some(active) = self.active_turn.take() {
                        let outcome = match join_res {
                            Ok(res) => res,
                            Err(e) => Err(RuntimeError::Config(format!("turn task aborted: {e}"))),
                        };
                        let _ = active.reply.send(outcome);
                    }
                    if let Some((next_input, next_reply)) = self.follow_up_queue.pop_front() {
                        self.start_turn(next_input, next_reply);
                    }
                    self.publish_status().await;
                }
            }
        }
    }

    fn start_turn(
        &mut self,
        input: UserInput,
        reply: oneshot::Sender<Result<TurnOutcome, RuntimeError>>,
    ) {
        let rt = Arc::clone(&self.runtime);
        let handle = tokio::spawn(async move { rt.run_turn_owned(input).await });
        self.active_turn = Some(ActiveTurn { handle, reply });
        self.publish_phase(TurnPhase::Preparing);
    }

    #[allow(clippy::too_many_lines)]
    async fn handle_command(&mut self, cmd: SessionCommand) -> bool {
        match cmd {
            SessionCommand::InitEventStream { reply } => {
                let res = self.runtime.init_event_stream().await;
                self.publish_status().await;
                let _ = reply.send(res);
            }
            SessionCommand::RestoreHistory { reply } => {
                let res = self.runtime.restore_history().await;
                self.publish_status().await;
                let _ = reply.send(res);
            }
            SessionCommand::SubmitTurn { input, reply } => {
                if self.active_turn.is_some() {
                    let _ = reply.send(Err(RuntimeError::TurnInProgress));
                } else {
                    self.start_turn(input, reply);
                }
            }
            SessionCommand::Steer { input, reply } => {
                if self.active_turn.is_some() {
                    self.runtime.push_steering(input);
                } else {
                    if let Err(e) = self.runtime.init_event_stream().await {
                        let _ = reply.send(Err(e));
                        return true;
                    }
                    let (detached_tx, detached_rx) = oneshot::channel();
                    let sid = self.runtime.session().id.clone();
                    tokio::spawn(async move {
                        if let Ok(Err(e)) = detached_rx.await {
                            tracing::warn!(session = %sid, error = %e, "detached idle steer turn failed");
                        }
                    });
                    self.start_turn(input, detached_tx);
                }
                let _ = reply.send(Ok(()));
            }
            SessionCommand::QueueFollowUp { input, reply } => {
                if self.active_turn.is_none() {
                    self.start_turn(input, reply);
                } else if self.follow_up_queue.len() >= MAX_FOLLOW_UP_QUEUE {
                    let _ = reply.send(Err(RuntimeError::Config(format!(
                        "follow-up queue full (max {MAX_FOLLOW_UP_QUEUE})"
                    ))));
                } else {
                    self.follow_up_queue.push_back((input, reply));
                    self.publish_status().await;
                }
            }
            SessionCommand::CancelTurn => {
                if self.active_turn.is_some() {
                    self.runtime.cancel();
                    self.publish_phase(TurnPhase::Cancelling);
                }
            }
            SessionCommand::SwitchWorkspace { target, reply } => {
                if self.active_turn.is_some() {
                    let _ = reply.send(Err(RuntimeError::TurnInProgress));
                } else {
                    let res = self.runtime.switch_workdir(&target).await;
                    self.publish_status().await;
                    let _ = reply.send(res);
                }
            }
            SessionCommand::SetModel { model, reply } => {
                if self.active_turn.is_some() {
                    // 运行中仅更新模型配置，避免并发触发长耗时 ModelSwitch 压缩阻塞 Actor 响应 CancelTurn。
                    self.runtime.set_model(&model);
                } else {
                    self.runtime.set_model_and_compact(&model).await;
                }
                self.publish_status().await;
                let _ = reply.send(());
            }
            SessionCommand::SetPermissionMode { mode, reply } => {
                self.runtime.plan_controller().set_mode(mode).await;
                self.publish_status().await;
                let _ = reply.send(());
            }
            SessionCommand::Undo { steps, reply } => {
                if self.active_turn.is_some() {
                    let _ = reply.send(Err(RuntimeError::TurnInProgress));
                } else {
                    let res = self
                        .runtime
                        .undo_workspace(steps.max(1))
                        .await
                        .map_err(|e| RuntimeError::Config(format!("undo failed: {e}")));
                    let _ = reply.send(res);
                }
            }
            SessionCommand::Summarize { reply } => {
                // 移入后台 task 执行（最长 30s LLM 摘要），避免阻塞 Actor 主循环响应 CancelTurn / Steer / Shutdown。
                let rt = Arc::clone(&self.runtime);
                tokio::spawn(async move {
                    let res = rt.summarize_session().await;
                    let _ = reply.send(res);
                });
            }
            SessionCommand::Compact { focus, reply } => {
                if self.active_turn.is_some() {
                    let _ = reply.send(Err(RuntimeError::TurnInProgress));
                } else {
                    let res = self.runtime.compact_context(focus).await;
                    self.publish_status().await;
                    let _ = reply.send(res);
                }
            }
            SessionCommand::ContextBreakdown { reply } => {
                let breakdown = self.runtime.context_breakdown().await;
                let _ = reply.send(breakdown);
            }
            SessionCommand::Rewind { steps, mode, reply } => {
                if self.active_turn.is_some() {
                    let _ = reply.send(Err(RuntimeError::TurnInProgress));
                } else {
                    let res = self.runtime.rewind_checkpoint(steps, mode).await;
                    self.publish_status().await;
                    let _ = reply.send(res);
                }
            }
            SessionCommand::RedoRewind { reply } => {
                if self.active_turn.is_some() {
                    let _ = reply.send(Err(RuntimeError::TurnInProgress));
                } else {
                    let res = self.runtime.redo_rewind_checkpoint().await;
                    self.publish_status().await;
                    let _ = reply.send(res);
                }
            }
            SessionCommand::CostStats { reply } => {
                let stats = self.runtime.cost_stats();
                let _ = reply.send(stats);
            }
            SessionCommand::Shutdown => {
                self.drain_on_shutdown().await;
                return false;
            }
        }
        true
    }

    async fn drain_on_shutdown(&mut self) {
        self.runtime.cancel();
        self.runtime.root_cancel_token.cancel();
        for (_, queued_reply) in self.follow_up_queue.drain(..) {
            let _ = queued_reply.send(Err(RuntimeError::Interrupted));
        }
        if let Some(mut active) = self.active_turn.take() {
            // 有界等待活跃 turn 优雅收尾（5s），超时强杀兜底防优雅停机/删会话无限挂起。
            let outcome =
                match tokio::time::timeout(std::time::Duration::from_secs(5), &mut active.handle)
                    .await
                {
                    Ok(Ok(res)) => res,
                    Ok(Err(e)) => Err(RuntimeError::Config(format!("turn task aborted: {e}"))),
                    Err(_) => {
                        active.handle.abort();
                        tracing::warn!(
                            session = %self.runtime.session().id,
                            "actor shutdown timed out waiting for active turn; aborted"
                        );
                        Err(RuntimeError::Interrupted)
                    }
                };
            let _ = active.reply.send(outcome);
        }
        self.publish_status().await;
    }

    fn publish_phase(&self, phase: TurnPhase) {
        let mut snap = self.status_tx.borrow().clone();
        snap.phase = phase;
        let _ = self.status_tx.send(snap);
    }

    async fn publish_status(&self) {
        let ws = self.runtime.workspace_snapshot();
        let mode = self.runtime.plan_state.read().await.mode;
        let durable_seq = self.runtime.durable_seq().await;
        let next_event_seq = self.runtime.next_event_seq().await;
        let phase = if self.active_turn.is_some() {
            let rt_phase = self.runtime.turn_phase();
            if rt_phase == TurnPhase::Idle {
                TurnPhase::Preparing
            } else {
                rt_phase
            }
        } else {
            TurnPhase::Idle
        };
        let cost = self.runtime.cost_stats();
        let _ = self.status_tx.send(SessionStatus {
            session_id: self.runtime.session().id.clone(),
            phase,
            model: self.runtime.model(),
            workdir: ws.workdir,
            permission_mode: mode,
            durable_seq,
            next_event_seq,
            queued_follow_ups: self.follow_up_queue.len(),
            cost_usd_micros: cost.cost_usd_micros(),
            cache_hit_pct_x10: cost.cache_hit_pct_x10(),
        });
    }
}

async fn poll_active(
    active: &mut Option<ActiveTurn>,
) -> Result<Result<TurnOutcome, RuntimeError>, tokio::task::JoinError> {
    match active {
        Some(turn) => (&mut turn.handle).await,
        None => std::future::pending().await,
    }
}

fn build_status_sync(runtime: &Runtime) -> SessionStatus {
    let ws = runtime.workspace_snapshot();
    let mode = runtime
        .plan_state
        .try_read()
        .map_or(PermissionMode::Default, |g| g.mode);
    let durable_seq = runtime.durable_seq.try_lock().map_or(0, |g| *g);
    let next_event_seq = runtime.event_seq.try_lock().map_or(1, |g| *g);
    let cost = runtime.cost_stats();
    SessionStatus {
        session_id: runtime.session().id.clone(),
        phase: runtime.turn_phase(),
        model: runtime.model(),
        workdir: ws.workdir,
        permission_mode: mode,
        durable_seq,
        next_event_seq,
        queued_follow_ups: 0,
        cost_usd_micros: cost.cost_usd_micros(),
        cache_hit_pct_x10: cost.cache_hit_pct_x10(),
    }
}

/// 轻量、完全 `Send + Sync` 的会话 Actor 句柄。
#[derive(Clone)]
pub struct SessionHandle {
    session_id: SessionId,
    cmd_tx: mpsc::Sender<SessionCommand>,
    status_rx: watch::Receiver<SessionStatus>,
    events: EventBus,
    cancel_root: CancellationToken,
    runtime: Arc<Runtime>,
}

impl std::fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHandle")
            .field("session_id", &self.session_id)
            .field("phase", &self.status().phase)
            .finish_non_exhaustive()
    }
}

impl SessionHandle {
    /// 启动新的 Per-Session Actor 并返回其句柄。
    ///
    /// # Panics
    /// 必须在活跃的 Tokio 运行时上下文中调用。
    #[must_use]
    pub fn spawn(runtime: Arc<Runtime>) -> Self {
        SessionActor::spawn(runtime)
    }

    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// 零锁读取最新会话状态快照。
    #[must_use]
    pub fn status(&self) -> SessionStatus {
        self.status_rx.borrow().clone()
    }

    /// 订阅会话状态变更流。
    #[must_use]
    pub fn subscribe_status(&self) -> watch::Receiver<SessionStatus> {
        self.status_rx.clone()
    }

    #[must_use]
    pub fn events(&self) -> &EventBus {
        &self.events
    }

    #[must_use]
    pub fn runtime(&self) -> &Arc<Runtime> {
        &self.runtime
    }

    /// 初始化事件流。
    ///
    /// # Errors
    /// Actor 已关闭或事件流初始化失败时返回 `RuntimeError`。
    pub async fn init_event_stream(&self) -> Result<(), RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(SessionCommand::InitEventStream { reply: tx })
            .await?;
        recv_reply(rx).await?
    }

    /// 恢复会话历史到上下文管理器。
    ///
    /// # Errors
    /// Actor 已关闭或历史恢复失败时返回 `RuntimeError`。
    pub async fn restore_history(&self) -> Result<(), RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(SessionCommand::RestoreHistory { reply: tx })
            .await?;
        recv_reply(rx).await?
    }

    /// 提交一轮用户输入并等待结果（并发提交立即返回 `RuntimeError::TurnInProgress`）。
    ///
    /// # Errors
    /// Actor 已关闭、已有运行中 turn 或执行失败时返回 `RuntimeError`。
    pub async fn submit_turn(&self, input: UserInput) -> Result<TurnOutcome, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(SessionCommand::SubmitTurn { input, reply: tx })
            .await?;
        recv_reply(rx).await?
    }

    /// 轮中实时纠偏（Mid-Turn Steering）：不取消当前工具调用，在工具批次结束后注入补充指令。
    ///
    /// # Errors
    /// Actor 已关闭时返回 `RuntimeError::Interrupted`。
    pub async fn steer(&self, input: UserInput) -> Result<(), RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(SessionCommand::Steer { input, reply: tx })
            .await?;
        recv_reply(rx).await?
    }

    /// 将后续任务排入有界 `FollowUp` 队列（最多 `MAX_FOLLOW_UP_QUEUE` 条），当前 turn 完成后自动接续执行。
    ///
    /// # Errors
    /// 队列已满、Actor 已关闭或 turn 执行失败时返回 `RuntimeError`。
    pub async fn queue_follow_up(&self, input: UserInput) -> Result<TurnOutcome, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(SessionCommand::QueueFollowUp { input, reply: tx })
            .await?;
        recv_reply(rx).await?
    }

    /// 主动触发正交 V2 结构化压缩（`/compact [focus]`，与运行中 turn 互斥）。
    ///
    /// # Errors
    /// 正在运行 turn 或压缩失败时返回 `RuntimeError`。
    pub async fn compact(&self, focus: Option<String>) -> Result<CompactionSummary, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(SessionCommand::Compact { focus, reply: tx })
            .await?;
        recv_reply(rx).await?
    }

    /// 查询上下文各部分 token 占用透视（`/context`）。
    ///
    /// # Errors
    /// Actor 已关闭时返回 `RuntimeError::Interrupted`。
    pub async fn context_breakdown(&self) -> Result<ContextBreakdown, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(SessionCommand::ContextBreakdown { reply: tx })
            .await?;
        recv_reply(rx).await
    }

    /// 即时取消当前运行中的 turn（非阻塞，永远不会等待 turn 结束）。
    pub fn cancel(&self) {
        self.runtime.cancel();
        let _ = self.cmd_tx.try_send(SessionCommand::CancelTurn);
    }

    /// 切换工作区（与运行中 turn 互斥）。
    ///
    /// # Errors
    /// 正在运行 turn、路径非法或用户拒绝之外的错误时返回 `RuntimeError`。
    pub async fn switch_workspace(&self, target: Utf8PathBuf) -> Result<bool, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(SessionCommand::SwitchWorkspace { target, reply: tx })
            .await?;
        recv_reply(rx).await?
    }

    /// 运行期切换模型。
    ///
    /// # Errors
    /// Actor 已关闭时返回 `RuntimeError::Interrupted`。
    pub async fn set_model(&self, model: impl Into<String>) -> Result<(), RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(SessionCommand::SetModel {
            model: model.into(),
            reply: tx,
        })
        .await?;
        recv_reply(rx).await
    }

    /// 切换权限模式。
    ///
    /// # Errors
    /// Actor 已关闭时返回 `RuntimeError::Interrupted`。
    pub async fn set_permission_mode(&self, mode: PermissionMode) -> Result<(), RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(SessionCommand::SetPermissionMode { mode, reply: tx })
            .await?;
        recv_reply(rx).await
    }

    /// 执行文件改动撤销（与运行中 turn 互斥）。
    ///
    /// # Errors
    /// 正在运行 turn、journal 未启用或撤销失败时返回 `RuntimeError`。
    pub async fn undo(&self, steps: usize) -> Result<UndoReport, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(SessionCommand::Undo { steps, reply: tx })
            .await?;
        recv_reply(rx).await?
    }

    /// 生成会话摘要。
    ///
    /// # Errors
    /// Actor 已关闭或摘要落盘失败时返回 `RuntimeError`。
    pub async fn summarize(&self) -> Result<Option<String>, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(SessionCommand::Summarize { reply: tx })
            .await?;
        recv_reply(rx).await?
    }

    /// 经独立 Shadow Git 检查点回溯工作区代码与/或对话（与运行中 turn 互斥）。
    ///
    /// # Errors
    /// 正在运行 turn、无检查点或分支不匹配时返回 `RuntimeError`。
    pub async fn rewind(
        &self,
        steps: usize,
        mode: RewindMode,
    ) -> Result<RewindReport, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(SessionCommand::Rewind {
            steps,
            mode,
            reply: tx,
        })
        .await?;
        recv_reply(rx).await?
    }

    /// 撤销最近一次 `/rewind`（与运行中 turn 互斥）。
    ///
    /// # Errors
    /// 正在运行 turn、无 redo 快照或分支不匹配时返回 `RuntimeError`。
    pub async fn redo_rewind(&self) -> Result<RewindReport, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(SessionCommand::RedoRewind { reply: tx })
            .await?;
        recv_reply(rx).await?
    }

    /// 查询本会话实时 token、Prompt Cache 命中率与美元成本快照（`/cost`）。
    ///
    /// # Errors
    /// Actor 已关闭时返回 `RuntimeError::Interrupted`。
    pub async fn cost_stats(&self) -> Result<crate::provider::SessionCostStats, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(SessionCommand::CostStats { reply: tx })
            .await?;
        recv_reply(rx).await
    }

    /// 优雅关闭会话 Actor（取消运行中 turn 并回收任务）。
    pub fn shutdown(&self) {
        self.cancel_root.cancel();
        let _ = self.cmd_tx.try_send(SessionCommand::Shutdown);
    }

    async fn send_cmd(&self, cmd: SessionCommand) -> Result<(), RuntimeError> {
        self.cmd_tx
            .send(cmd)
            .await
            .map_err(|_| RuntimeError::Interrupted)
    }
}

async fn recv_reply<T>(rx: oneshot::Receiver<T>) -> Result<T, RuntimeError> {
    rx.await.map_err(|_| RuntimeError::Interrupted)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use crate::config::RuntimeConfig;
    use crate::context::{ContextManager, ContextSnapshot};
    use crate::model::{Message, StopReason};
    use crate::provider::{
        BoxFuture, BoxStream, Capabilities, ChatRequest, Delta, GenerationParams, LlmProvider,
        Tokenizer,
    };
    use crate::runtime::RuntimeBuilder;
    use crate::storage::{SessionListItem, Storage, StorageError};
    use crate::tool::ToolRegistry;
    use std::sync::Mutex;
    use tokio::sync::Notify;

    struct DummyTokenizer;
    impl Tokenizer for DummyTokenizer {
        fn count(&self, text: &str) -> usize {
            text.chars().count()
        }
        fn count_messages(&self, msgs: &[Message]) -> usize {
            msgs.iter().map(|m| self.count(&m.text())).sum()
        }
        fn id(&self) -> &'static str {
            "dummy"
        }
    }

    struct BlockingProvider {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    impl LlmProvider for BlockingProvider {
        fn id(&self) -> &'static str {
            "blocking-mock"
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                supports_tool_call: true,
                supports_vision: false,
                supports_streaming: true,
                supports_json_mode: false,
                context_window: 32_768,
                max_output: 4096,
            }
        }
        fn tokenizer(&self) -> Arc<dyn Tokenizer> {
            Arc::new(DummyTokenizer)
        }
        fn chat_stream(
            &self,
            _req: ChatRequest,
        ) -> BoxFuture<
            '_,
            Result<
                BoxStream<'static, Result<Delta, crate::model::LlmError>>,
                crate::model::LlmError,
            >,
        > {
            let started = Arc::clone(&self.started);
            let release = Arc::clone(&self.release);
            Box::pin(async move {
                started.notify_one();
                release.notified().await;
                let s = futures::stream::iter(vec![
                    Ok(Delta::Text("done".into())),
                    Ok(Delta::Stop(StopReason::EndTurn)),
                ]);
                Ok(Box::pin(s)
                    as BoxStream<
                        'static,
                        Result<Delta, crate::model::LlmError>,
                    >)
            })
        }
        fn count_tokens(&self, _messages: &[Message]) -> BoxFuture<'_, usize> {
            Box::pin(async { 0 })
        }
    }

    struct MemCtx(Mutex<Vec<Message>>);
    impl ContextManager for MemCtx {
        fn append(&self, msg: Message) -> BoxFuture<'_, ()> {
            self.0.lock().unwrap().push(msg);
            Box::pin(async {})
        }
        fn build_chat_request(
            &self,
            _tools: &ToolRegistry,
            config: &RuntimeConfig,
        ) -> BoxFuture<'_, Result<ChatRequest, RuntimeError>> {
            let msgs = self.0.lock().unwrap().clone();
            let model = config.provider.model.clone();
            Box::pin(async move {
                Ok(ChatRequest {
                    system: "sys".into(),
                    messages: msgs,
                    tools: Vec::new(),
                    params: GenerationParams {
                        model,
                        temperature: None,
                        top_p: None,
                        max_output_tokens: None,
                        stop: Vec::new(),
                        seed: None,
                        thinking_budget_tokens: None,
                        cache_key: None,
                    },
                })
            })
        }
        fn token_count(&self) -> usize {
            0
        }
        fn message_count(&self) -> usize {
            self.0.lock().unwrap().len()
        }
        fn snapshot(&self) -> BoxFuture<'_, ContextSnapshot> {
            let msgs = self.0.lock().unwrap().clone();
            Box::pin(async move {
                ContextSnapshot {
                    messages: msgs,
                    token_count: 0,
                }
            })
        }
        fn restore(&self, snap: ContextSnapshot) -> BoxFuture<'_, ()> {
            *self.0.lock().unwrap() = snap.messages;
            Box::pin(async {})
        }
    }

    struct MemStorage;
    impl Storage for MemStorage {
        fn append(&self, _s: &SessionId, _m: &Message) -> BoxFuture<'_, Result<(), StorageError>> {
            Box::pin(async { Ok(()) })
        }
        fn load(&self, _s: &SessionId) -> BoxFuture<'_, Result<Vec<Message>, StorageError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionListItem>, StorageError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn delete(&self, _s: &SessionId) -> BoxFuture<'_, Result<(), StorageError>> {
            Box::pin(async { Ok(()) })
        }
        fn update_summary(
            &self,
            _s: &SessionId,
            _sum: &str,
        ) -> BoxFuture<'_, Result<(), StorageError>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn actor_handles_concurrent_cancel_and_rejects_overlapping_turns() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let rt = RuntimeBuilder::new()
            .provider(Arc::new(BlockingProvider {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
            }))
            .context(Arc::new(MemCtx(Mutex::new(Vec::new()))))
            .storage(Arc::new(MemStorage))
            .workdir(".")
            .build()
            .expect("build runtime");
        let handle = SessionHandle::spawn(Arc::new(rt));

        let h1 = handle.clone();
        let turn_task =
            tokio::spawn(async move { h1.submit_turn(UserInput::from_text("hi")).await });

        started.notified().await;

        // Overlapping submit must fail immediately with TurnInProgress.
        let dup = handle.submit_turn(UserInput::from_text("dup")).await;
        assert!(matches!(dup, Err(RuntimeError::TurnInProgress)));

        // Cancel must interrupt immediately without waiting for `release`.
        handle.cancel();
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), turn_task)
            .await
            .expect("cancel must not block")
            .expect("join");
        assert!(matches!(outcome, Ok(TurnOutcome::Interrupted(_))));

        // Control commands update watch status cleanly after turn finishes.
        handle.set_model("claude-sonnet-4-6").await.unwrap();
        assert_eq!(handle.status().model, "claude-sonnet-4-6");
        handle
            .set_permission_mode(PermissionMode::Plan)
            .await
            .unwrap();
        assert_eq!(handle.status().permission_mode, PermissionMode::Plan);

        handle.shutdown();
    }
}
