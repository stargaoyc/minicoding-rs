//! `Runtime` 聚合根 + 单轮 Agent 循环。
//!
//! M2 接入：`PermissionPolicy`/`PermissionPrompter`/`AuditSink`——副作用工具调用
//! 必须经权限检查（C-01），决策落 `audit.log`（AGENTS.md §5.5）。
//! M4 接入：`SandboxDriver`/`SandboxPolicy`/`Journal`——OS 沙箱第二道防线（C-22）。
//! M5 接入：`HookRegistry`——PreToolUse/PostToolUse/PermissionRequest Hook 触发点
//! （见 `hooks.md` §4）。Hook 在 `policy.check` 之后、工具执行前后运行，
//! 可阻断/改写/注入上下文，但不可覆盖内置黑名单 Deny（C-21）。
//! M5 接入：`PermissionMode`（Plan/AcceptEdits/Default/...）+ `PlanModeController`——
//! Plan 模式硬门（C-25）+ `plan.exit` 预批准缓存（见 `design.md` §16）。
//! 工具执行：无副作用并行、有副作用串行（串行段每个工具先过权限 + Hook）。
//!
//! 详见 `design.md` §2、§9、§16、§20。

use super::actor::{SessionHandle, WorkspaceSnapshot};
use super::plan_handle::PlanControllerHandle;
use super::repeat_guard;
use crate::config::{ConfigWatcher, RuntimeConfig};
use crate::context::ContextManager;
use crate::hooks::HookRegistry;
use crate::journal::Journal;
use crate::memory::SessionSummarizer;
use crate::metrics;
use crate::model::{
    ContentBlock, Message, Role, RuntimeError, Session, StopReason, ToolResult, TurnOutcome,
    UserInput,
};
use crate::otel::span_name;
use crate::policy::{PermissionPolicy, PermissionPrompter, PlanModeController, PlanModeSnapshot};
use crate::provider::{BoxFuture, ChatRequest, Delta, LlmProvider};
use crate::runtime::accumulator::DeltaAccumulator;
use crate::runtime::{Event, EventBus};
use crate::sandbox::SandboxDriver;
use crate::storage::{AtomicSessionOutbox, AuditSink, EventStore, SnapshotStore, Storage};
use crate::tool::ToolRegistry;
use camino::Utf8PathBuf;
use futures::StreamExt;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;
use tokio::sync::{Mutex as TokioMutex, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

/// Explicit turn execution state machine phase (lock-free atomic observability).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TurnPhase {
    /// No active turn.
    Idle = 0,
    /// Turn accepted; running pre-turn config reload, hooks, and prompt assembly.
    Preparing = 1,
    /// Streaming tokens or tool calls from the LLM provider.
    Streaming = 2,
    /// Executing read-only or side-effect tool calls.
    ExecutingTools = 3,
    /// Running emergency context compaction after a context-length error.
    Compacting = 4,
    /// Graceful cancellation requested; draining and backfilling dangling tool calls.
    Cancelling = 5,
}

impl TurnPhase {
    #[must_use]
    const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Preparing,
            2 => Self::Streaming,
            3 => Self::ExecutingTools,
            4 => Self::Compacting,
            5 => Self::Cancelling,
            _ => Self::Idle,
        }
    }
}

/// RAII guard resetting `turn_phase` back to [`TurnPhase::Idle`] on exit or panic.
struct TurnPhaseGuard<'a>(&'a std::sync::atomic::AtomicU8);

impl Drop for TurnPhaseGuard<'_> {
    fn drop(&mut self) {
        self.0
            .store(TurnPhase::Idle as u8, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Runtime 聚合根（所有可替换能力的持有者）。
///
/// 由 `RuntimeBuilder` 构造，frontend 长期持有。
/// `run_turn` 驱动单轮 Agent 循环（用户输入 → LLM → 工具 → ... → 最终回复）。
pub struct Runtime {
    pub(crate) provider: Arc<dyn LlmProvider>,
    pub(crate) ctx: Arc<dyn ContextManager>,
    pub(crate) storage: Arc<dyn Storage>,
    pub(crate) tools: ToolRegistry,
    /// 运行期配置（锁保护，见 `tech-stack.md` §13 决策记录）。
    ///
    /// turn 边界 `reload_safe_config` 做白名单热更新（`provider.model`/
    /// `context.turn_timeout_sec`/`tools.parallel_reads`），其余字段变更仅告警
    /// 提示重启。用 `std::sync::RwLock`（非 tokio）：`build_dispatch_config`
    /// 是同步 fn 无法 `read().await`；所有读取点均为短临界区，guard 不跨 await
    /// （满足 clippy `await_holding_lock`）。
    pub(crate) config: std::sync::RwLock<RuntimeConfig>,
    /// config.toml 路径（`Some` 时 turn 边界白名单热更新启用）。
    ///
    /// CLI 注入 `paths::config_path()`；server 不注入（配置全部来自参数，保持不启用）。
    pub(crate) config_path: Option<Utf8PathBuf>,
    /// 上次文件版本的非白名单签名（`reload_safe_config` 用：首次加载不告警，
    /// 检测到后续非白名单变更时 warn 提示重启）。
    pub(crate) last_non_whitelist_sig: std::sync::Mutex<Option<u64>>,
    /// 显式覆盖字段集合（替代原"热更新基线"）。
    ///
    /// CLI flag/env 覆盖（builder 登记）与 `/model` 运行期切换（`set_model`
    /// 登记）的字段名在此集合内——turn 边界热更新永不回退这些字段，
    /// 维持"CLI 参数 > 环境变量 > config.toml > 默认"优先级。std Mutex：
    /// 临界区仅集合读写、不跨 await。
    pub(crate) explicit_overrides: std::sync::Mutex<HashSet<&'static str>>,
    pub(crate) session: Session,
    pub(crate) events: EventBus,
    /// 原子工作区快照（统一封装 `workdir` 与 `sandbox_policy`，切换工作区时整体替换）。
    pub(crate) workspace: std::sync::RwLock<WorkspaceSnapshot>,
    pub(crate) policy: Arc<dyn PermissionPolicy>,
    pub(crate) prompter: Arc<dyn PermissionPrompter>,
    pub(crate) audit: Arc<dyn AuditSink>,
    /// Root cancellation token (optional external handle from `RuntimeBuilder::cancel_token`).
    ///
    /// Per-turn tokens are derived via `child_token()` so per-turn resets never sever
    /// an externally held shutdown/abort token.
    pub(crate) root_cancel_token: CancellationToken,
    /// Active per-turn cancellation token (derived from `root_cancel_token`).
    pub(crate) cancel_token: std::sync::Mutex<CancellationToken>,
    /// Current turn FSM phase (`TurnPhase` encoded as `u8`).
    pub(crate) turn_phase: std::sync::atomic::AtomicU8,
    /// 会话摘要生成器（可选）。
    ///
    /// `None` 时 `summarize_session` 为 no-op；`Some` 时由 CLI 在会话退出前
    /// 显式调用 `summarize_session`，将摘要落盘到 `index.json` 供跨会话恢复。
    pub(crate) session_summarizer: Option<Arc<dyn SessionSummarizer>>,
    /// OS 沙箱驱动（`shell.run` / `git.apply` 在 spawn 子进程前 `apply`，C-22）。
    pub(crate) sandbox_driver: Arc<dyn SandboxDriver>,
    /// 沙箱不可用/初始化失败时 fail-closed（`true` → 拒绝执行而非询问沙箱外运行）。
    pub(crate) sandbox_fail_closed: bool,
    /// 文件改动 journal（可选，`fs.write/edit/delete` 成功后 `record`，C-28）。
    pub(crate) journal: Option<Arc<dyn Journal>>,
    /// 沙箱拒绝检测器（抽象注入，默认 `NoopDenialDetector` 兜底）。
    pub(crate) denial_detector: Arc<dyn crate::sandbox::SandboxDenialDetector>,
    /// 当前 turn 内 LLM 迭代下标（0-based，每次工具循环迭代覆写）。
    pub(crate) current_turn: std::sync::atomic::AtomicU32,
    /// 沙箱拒绝熔断器（单 turn 内有效，C-30 不可被 LLM 绕过；抽象注入）。
    pub(crate) sandbox_breaker: Arc<dyn crate::sandbox::SandboxDenialTracker>,
    /// Hook 注册表（M5，默认 `NoopHookRegistry` 兜底）。
    ///
    /// PreToolUse/PostToolUse/PermissionRequest Hook 在 `execute_side_effect_call`
    /// 中触发（见 `hooks.md` §4）。未注入时所有 Hook 事件为 no-op。
    pub(crate) hook_registry: Arc<dyn HookRegistry>,
    /// Plan 模式状态（M5，`PermissionMode` + `allowed_prompts` 缓存）。
    ///
    /// `Runtime` 实现 `PlanModeController`，`plan.exit` 工具通过持有的
    /// `Arc<dyn PlanModeController>` 反向调用 `exit_plan` 切换模式 + 缓存预批准。
    /// `execute_side_effect_call` 在构造 `PermissionContext` 时读快照注入。
    /// `tokio::sync::RwLock` 因 `exit_plan/set_mode` 是跨 await 的写操作。
    pub(crate) plan_state: Arc<RwLock<PlanModeSnapshot>>,
    /// 子 Agent runner（M5，默认 `NoopSubagentRunner` 兜底）。
    ///
    /// `task.spawn` 工具持有 `Arc<dyn SubagentRunner>` 反向调用 Runtime 派发子 Agent
    /// （与 `plan.exit` 持有 `Arc<dyn PlanModeController>` 同构）。未注入时
    /// `task.spawn` 调用直接返回 `RuntimeError::Config`（不静默 no-op）。
    pub(crate) subagent_runner: Arc<dyn crate::agent::SubagentRunner>,
    /// 配置文件监听器（可选）。
    ///
    /// `Some` 时随 `Runtime` 存活，drop 时自动停止监听并结束后台 task；`None` 表示
    /// 未启用热更新（`ConfigWatcher::start` 监听失败降级或 CLI 未注入）。
    // 仅持有以控制生命周期（Drop 时停止后台 task），不需要读取字段值
    #[allow(dead_code)]
    pub(crate) config_watcher: Option<ConfigWatcher>,
    /// 事件存储（Event Sourcing，可选，见 `design.md` §25）。
    ///
    /// `Some` 时 Runtime 在 `emit(Event)` 同时持久化 `PersistedEvent` 到事件流。
    /// 未注入时（`NoopEventStore`）退化为 no-op，兼容旧会话。
    pub(crate) event_store: Arc<dyn EventStore>,
    /// Snapshot 存储（Event Sourcing，可选，见 `design.md` §25.3）。
    ///
    /// `Some` 时 Runtime 在每 `SNAPSHOT_INTERVAL` 条 `MessageAppended` 事件后
    /// 落盘 snapshot。未注入时（`NoopSnapshotStore`）退化为 no-op。
    pub(crate) snapshot_store: Arc<dyn SnapshotStore>,
    /// 技能存储（声明式 SKILL.md，可选，见 `design.md` §22）。
    ///
    /// 未注入时（`NoopSkillStore`）退化为空技能集。技能清单经 `skill_store()`
    /// 暴露给 frontend，并在 prompt 构建时注入 `PromptContext.skills`（渐进披露）。
    pub(crate) skill_store: Arc<dyn crate::skill::SkillStore>,
    /// 当前会话的事件 seq 计数器（单调递增，从 1 开始）。
    ///
    /// 由 `EventStore::next_seq` 初始化（Runtime 构造时调用一次），此后由
    /// `allocate_seq` 原子递增。`TokioMutex` 因 `allocate_seq` 在 async 上下文中调用。
    pub(crate) event_seq: Arc<TokioMutex<u64>>,
    /// 自上次 snapshot 后的 `MessageAppended` 事件计数（用于触发周期 snapshot）。
    pub(crate) message_since_snapshot: AtomicU64,
    /// `init_event_stream` 是否已完成首轮初始化（确保重复调用为 O(1) 幂等，不重置快照计数或回退 `durable_seq`）。
    pub(crate) event_stream_initialized: std::sync::atomic::AtomicBool,
    /// 已持久化的最大 seq（`EventStore::append` 成功后更新，供 SSE cursor 协同）。
    ///
    /// `Arc<TokioMutex>` 因 `--replay`/SSE handler 需读取此值判断 `durable_seq`。
    pub(crate) durable_seq: Arc<TokioMutex<u64>>,
    /// 工具执行中间件管道（默认空；注入后同时拦截只读与副作用工具调用）。
    pub(crate) tool_pipeline: crate::tool::ToolPipeline,
    /// 可选单事务原子 Outbox（SQLite 后端下将消息 + 事件合并在单事务内原子提交）。
    pub(crate) atomic_outbox: Option<Arc<dyn AtomicSessionOutbox>>,
    /// 最近一条已落盘消息 ID（用于 Session Tree `parent_id` 链表维护）。
    pub(crate) last_message_id: std::sync::Mutex<Option<String>>,
    /// Hook 注入上下文缓冲：PreToolUse Hook 的
    /// `inject_context` 在工具调用间隙**不能**直接 append（会插入
    /// `assistant(tool_calls)` 与 `tool_result` 之间，破坏配对）——先缓冲，
    /// 下一请求构建时包裹 `<hook_context>` 边界并入 system 段头部。
    pub(crate) pending_hook_contexts: std::sync::Mutex<Vec<String>>,
    /// AllowAlways/DenyAlways 持久化存储（`None` 时 Always 决策折叠
    /// 但不落盘）。sdk 默认注入 `~/.minicoding/policy.toml`。
    pub(crate) policy_persist: Option<Arc<crate::policy::PolicyPersist>>,
    /// 会话级 Allow 缓存。
    ///
    /// 无路径输入的工具（`shell.run`/`web.fetch` 等）用户选择 `AllowAlways` 时
    /// **只做会话级放行**，不再落盘为跨会话/跨项目的工具级全局规则（一次按键
    /// 即永久放行的放大效应）。带路径工具仍按目录粒度
    /// 持久化。std Mutex：临界区仅集合读写、不跨 await。
    pub(crate) session_allows: std::sync::Mutex<HashSet<String>>,
    /// asyncRewake 调度器（全量接线；默认 Noop 拒绝 spawn）。
    pub(crate) rewake: Arc<dyn crate::hooks::AsyncRewakeScheduler>,
    /// 沙箱拒绝权威标记防伪 nonce。
    ///
    /// 每次 `Runtime` 构造随机生成（UUID v4）。`build_denial_result` 合成权威
    /// 标记时嵌入：`\x01MINICODING_DENIED_ERRNO=<errno>:<nonce>\x02`——子进程
    /// stderr 可打印裸 `\x01MINICODING_DENIED_ERRNO=` 前缀（此前检测器对含前缀
    /// 文本直接置 authoritative，恶意命令可伪造标记触发 C-30 熔断 DoS），但
    /// **不知道本 nonce**，无法伪造完整标记；权威判定由 `build_denial_result`
    /// 验证"Runtime 自己追加的标记行"决定，不再信任检测器的裸前缀匹配。
    pub(crate) denial_nonce: String,
    /// `SessionStart` Hook 是否已派发（每会话恰一次）。
    pub(crate) session_start_done: std::sync::atomic::AtomicBool,
    /// 单 turn 门闩：同一 Runtime 任意时刻至多允许一个 turn 执行，并发调用返回 `TurnInProgress`。
    pub(crate) turn_gate: TokioMutex<()>,
    /// Mid-Turn Steering 队列（RFC-0003 Stage 3）：轮中接收的补充纠偏指令，在工具批次结束后
    /// 原子追加为正式 `Role::User` 消息，绝不破坏 `assistant(tool_calls)` / `tool_result` 配对。
    pub(crate) steering_queue: std::sync::Mutex<VecDeque<UserInput>>,
    /// 独立 Shadow Git 工作区检查点存储（RFC-0003 Stage 4：支持撤销含 shell.run 改动）。
    pub(crate) checkpoints: Arc<dyn crate::journal::CheckpointStore>,
    /// `/rewind` 前保存的对话历史快照栈（`None` 对应 `CodeOnly` 回溯，与 `checkpoints.redo_stack` 1:1 对齐）。
    pub(crate) redo_messages_stack: std::sync::Mutex<Vec<Option<Vec<Message>>>>,
    /// 会话级实时 token 用量、Prompt Cache 命中率与美元花费统计（RFC-0004 Track 2）。
    pub(crate) cost_stats: Arc<std::sync::Mutex<crate::provider::SessionCostStats>>,
}

impl Runtime {
    /// 返回当前会话。
    #[must_use]
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// 当前模型名（`/model` 查看用）。
    #[must_use]
    pub fn model(&self) -> String {
        self.config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .provider
            .model
            .clone()
    }

    /// 运行期切换模型（遗留：`/model <name>` 命令）。
    ///
    /// 写运行期配置锁，下一 `build_chat_request` 即生效（model 取自
    /// `req.params.model`）。会话级生效，不回写 config.toml；同时刷新热更新
    /// 基线，避免 turn 边界被文件值回退覆盖。
    pub fn set_model(&self, model: &str) {
        let mut cfg = self
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cfg.provider.model.clone_from(&model.to_string());
        drop(cfg);
        if let Ok(mut o) = self.explicit_overrides.lock() {
            o.insert("provider.model");
        }
        if let Some(spec) = crate::provider::lookup_model(model) {
            self.ctx
                .set_context_window(spec.context_window, Some(spec.max_output));
        }
        tracing::info!(model, "runtime model switched");
    }

    /// 切换模型并在目标窗口缩小时自动执行 `CompactionPhase::ModelSwitch` 预压缩（RFC-0004）。
    pub async fn set_model_and_compact(&self, model: &str) {
        self.set_model(model);
        if let Some(spec) = crate::provider::lookup_model(model) {
            let threshold = spec.context_window.saturating_mul(85) / 100;
            if threshold > 0 && self.ctx.token_count() > threshold {
                tracing::info!(
                    model,
                    new_window = spec.context_window,
                    current_tokens = self.ctx.token_count(),
                    "model switch shrunk context window; triggering ModelSwitch compaction"
                );
                if let Err(e) = self
                    .ctx
                    .compact_phase(crate::context::CompactionPhase::ModelSwitch, None)
                    .await
                {
                    tracing::warn!(error = %e, "ModelSwitch pre-compaction failed (continuing)");
                }
            }
        }
    }

    /// 查询配置是否启用了完成前独立只读 Code Review Sensor（`[verify] review_diff`）。
    #[must_use]
    pub fn verify_review_diff(&self) -> bool {
        self.config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .verify
            .review_diff
    }

    /// 运行期覆盖完成前自动验证门命令（供 `minicoding exec --verify` 与 TOML Recipes 强制启用）。
    pub fn set_verify_command(&self, command: Option<String>) {
        let mut cfg = self
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cfg.verify.command = command
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty());
    }

    /// 运行期覆盖会话最大美元花费预算上限（供 `minicoding exec --max-budget-usd` 使用）。
    pub fn set_max_budget_usd(&self, budget: Option<f64>) {
        let mut cfg = self
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cfg.context.max_budget_usd = budget.filter(|b| b.is_finite() && *b >= 0.0);
    }

    /// 获取本会话累计 token 用量、Prompt Cache 命中率与美元成本快照（`/cost`）。
    #[must_use]
    pub fn cost_stats(&self) -> crate::provider::SessionCostStats {
        self.cost_stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// 返回共享成本统计句柄（供 `task.spawn` 将子 Agent 费用冒泡汇总至父会话并纳入 `max_budget_usd` 护栏）。
    #[must_use]
    pub fn cost_stats_handle(&self) -> Arc<std::sync::Mutex<crate::provider::SessionCostStats>> {
        self.cost_stats.clone()
    }

    /// 推入一条轮中纠偏（Mid-Turn Steering）指令；当前 turn 下一推理步前自动注入。
    pub fn push_steering(&self, input: UserInput) {
        self.steering_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(input);
    }

    /// 当前待消费的轮中纠偏指令数。
    #[must_use]
    pub fn pending_steering_count(&self) -> usize {
        self.steering_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// 主动触发上下文压缩（`/compact [focus]`）。
    ///
    /// # Errors
    /// 压缩管道或熔断器报错时返回 `RuntimeError`。
    pub async fn compact_context(
        &self,
        focus: Option<String>,
    ) -> Result<crate::context::CompactionSummary, RuntimeError> {
        self.ctx.compact_with_focus(focus).await
    }

    /// 获取当前上下文各部分 token 占用透视（`/context`，与 `config.tools.profile` 与 `deferred_tools` 实际下发口径一致）。
    #[must_use]
    pub async fn context_breakdown(&self) -> crate::context::ContextBreakdown {
        let (profile, deferred_tools) = {
            let cfg = self
                .config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (cfg.tools.profile, cfg.tools.deferred_tools)
        };
        self.ctx
            .context_breakdown_for_request(&self.tools, profile, deferred_tools)
            .await
    }

    /// 经独立 Shadow Git 检查点回溯工作区代码与/或对话历史（`/rewind [steps]`）。
    ///
    /// # Errors
    /// 检查点为空、分支不匹配或 IO 失败时返回 `RuntimeError`。
    pub async fn rewind_checkpoint(
        &self,
        steps: usize,
        mode: crate::journal::RewindMode,
    ) -> Result<crate::journal::RewindReport, RuntimeError> {
        let workdir = self.workspace_snapshot().workdir;
        let report = self
            .checkpoints
            .rewind(&self.session.id, &workdir, steps.max(1), mode)
            .await
            .map_err(|e| RuntimeError::Config(format!("rewind failed: {e}")))?;

        if matches!(
            mode,
            crate::journal::RewindMode::ConversationOnly | crate::journal::RewindMode::Both
        ) {
            let current_snap = self.ctx.snapshot().await;
            let mut restored = current_snap.messages.clone();
            if report.restored_message_count < restored.len() {
                restored.truncate(report.restored_message_count);
            }
            self.redo_messages_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Some(current_snap.messages));
            self.ctx
                .restore(crate::context::ContextSnapshot {
                    messages: restored,
                    token_count: 0,
                })
                .await;
        } else {
            self.redo_messages_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(None);
        }
        Ok(report)
    }

    /// 撤销最近一次 `/rewind`，恢复回溯前的工作区代码与对话历史（`/redo-rewind`）。
    ///
    /// # Errors
    /// 无可恢复的 redo 快照、分支不匹配或 IO 失败时返回 `RuntimeError`。
    pub async fn redo_rewind_checkpoint(
        &self,
    ) -> Result<crate::journal::RewindReport, RuntimeError> {
        let workdir = self.workspace_snapshot().workdir;
        let mut report = self
            .checkpoints
            .redo_rewind(&self.session.id, &workdir)
            .await
            .map_err(|e| RuntimeError::Config(format!("redo-rewind failed: {e}")))?;
        let saved_msgs = self
            .redo_messages_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .flatten();
        if let Some(messages) = saved_msgs {
            report.restored_message_count = messages.len();
            report.mode = crate::journal::RewindMode::Both;
            self.ctx
                .restore(crate::context::ContextSnapshot {
                    messages,
                    token_count: 0,
                })
                .await;
        }
        Ok(report)
    }

    /// 统一文件撤销入口（RFC-0007 Track 6：由 `ShadowGitCheckpointStore` 全面主导）：
    /// 优先通过独立 Shadow Git 检查点回溯工作区代码（`RewindMode::CodeOnly`，同时覆盖 `fs.*`
    /// 与 `shell.run` 改动并支持跨重启）；仅当 Shadow Git 无检查点（如 `NoopCheckpointStore`
    /// 单测或无 git 环境回退）且注入了内存 `FileChangeJournal` 时才回退内存账本，并统一落 C-28 审计。
    ///
    /// # Errors
    /// 路径越界、无可撤销条目、文件冲突或底层 IO 失败时返回 [`crate::model::JournalError`]。
    pub async fn undo_workspace(
        &self,
        steps: usize,
    ) -> Result<crate::journal::UndoReport, crate::model::JournalError> {
        let steps = steps.max(1);
        let outcome = match self.undo_via_checkpoint_fallback(steps).await {
            Ok(report) => Ok(report),
            Err(crate::model::JournalError::NoEntries) => {
                if let Some(journal) = &self.journal {
                    journal.undo(steps).await
                } else {
                    Err(crate::model::JournalError::NoEntries)
                }
            }
            Err(e) => Err(e),
        };

        let (decision, detail) = match &outcome {
            Ok(report) => (
                "allow",
                format!(
                    "steps={steps} undone_entries={} restored={} conflicts={}",
                    report.undone_entries,
                    report.restored_files.len(),
                    report.failed_files.len(),
                ),
            ),
            Err(e) => ("deny", format!("steps={steps} failed: {e}")),
        };
        if let Err(e) = self
            .audit
            .record(crate::storage::AuditRecord {
                ts: time::OffsetDateTime::now_utc(),
                session: self.session.id.clone(),
                kind: crate::storage::AuditKind::FileUndone,
                tool: Some("undo".to_string()),
                decision: Some(decision.to_string()),
                detail,
            })
            .await
        {
            tracing::warn!(error = %e, "undo audit record failed");
        }
        outcome
    }

    /// 统一工作区文件差异入口（RFC-0006 Track 5）：
    /// 优先返回独立 Shadow Git 检查点自会话起点至今的持久化差异（涵盖 `fs.*` 与 `shell.run` 改动，
    /// 跨重启不丢失且已按 C-04 脱敏）；若尚未产生检查点则回退至内存 `FileChangeJournal`。
    ///
    /// # Errors
    /// Shadow Git 或内存账本读取失败时返回 [`crate::model::JournalError`]。
    pub async fn workspace_diff(
        &self,
    ) -> Result<Vec<crate::journal::DiffEntry>, crate::model::JournalError> {
        let workdir = self.workspace_snapshot().workdir;
        match self
            .checkpoints
            .diff_session(&self.session.id, &workdir)
            .await
        {
            Ok(entries) if !entries.is_empty() => return Ok(entries),
            Ok(_) => {}
            Err(e) => {
                tracing::debug!(error = %e, "shadow git workspace_diff unavailable; falling back to journal");
            }
        }
        if let Some(journal) = &self.journal {
            return journal.diff().await;
        }
        Ok(Vec::new())
    }

    async fn undo_via_checkpoint_fallback(
        &self,
        steps: usize,
    ) -> Result<crate::journal::UndoReport, crate::model::JournalError> {
        let workdir = self.workspace_snapshot().workdir;
        let cp = self
            .checkpoints
            .rewind(
                &self.session.id,
                &workdir,
                steps,
                crate::journal::RewindMode::CodeOnly,
            )
            .await?;
        let short_sha = &cp.tree_sha[..cp.tree_sha.len().min(8)];
        Ok(crate::journal::UndoReport {
            undone_entries: steps,
            restored_files: vec![camino::Utf8PathBuf::from(format!("checkpoint:{short_sha}"))],
            failed_files: Vec::new(),
        })
    }

    /// 返回审计 sink（只读浏览审计，`workspace.rs` 用）。
    #[must_use]
    pub fn audit(&self) -> Arc<dyn AuditSink> {
        self.audit.clone()
    }

    /// 返回事件总线引用（订阅事件流）。
    #[must_use]
    pub fn events(&self) -> &EventBus {
        &self.events
    }

    /// 返回上下文管理器引用（供 frontend/test 查询 `message_count` 等）。
    #[must_use]
    pub fn context(&self) -> &Arc<dyn ContextManager> {
        &self.ctx
    }

    /// 返回存储引用（供 frontend/test 查询会话消息）。
    #[must_use]
    pub fn storage(&self) -> &Arc<dyn Storage> {
        &self.storage
    }

    /// 启动该会话的独立 Per-Session Actor 并返回可克隆的 [`SessionHandle`]。
    #[must_use]
    pub fn spawn_actor(self: Arc<Self>) -> SessionHandle {
        SessionHandle::spawn(self)
    }

    /// 原子读取当前工作区快照（`workdir` + `sandbox_policy` 始终保持一致）。
    #[must_use]
    pub fn workspace_snapshot(&self) -> WorkspaceSnapshot {
        self.workspace
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// 返回当前工作目录（工作区切换后返回新值）。
    pub fn workdir(&self) -> std::future::Ready<Utf8PathBuf> {
        std::future::ready(self.workspace_snapshot().workdir)
    }

    /// 返回沙箱拒绝标记 nonce（供 `build_denial_result` 防伪）。
    #[must_use]
    pub fn denial_nonce(&self) -> &str {
        &self.denial_nonce
    }

    /// 返回取消 token 的克隆（供 frontend 在 `select!` 中组合等待，如 Ctrl-C handler）。
    #[must_use]
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel_token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// 返回会话级根取消 token（随会话关闭/Actor shutdown 取消，供后台监督任务监听）。
    #[must_use]
    pub fn root_cancel_token(&self) -> CancellationToken {
        self.root_cancel_token.clone()
    }

    /// 查询当前 turn 状态机阶段。
    #[must_use]
    pub fn turn_phase(&self) -> TurnPhase {
        TurnPhase::from_u8(self.turn_phase.load(std::sync::atomic::Ordering::SeqCst))
    }

    fn set_turn_phase(&self, phase: TurnPhase) {
        self.turn_phase
            .store(phase as u8, std::sync::atomic::Ordering::SeqCst);
    }

    /// 当前是否有 turn 在运行（`turn_phase() != TurnPhase::Idle`）。
    #[must_use]
    pub fn turn_running(&self) -> bool {
        self.turn_phase() != TurnPhase::Idle
    }

    /// 触发当前运行中 turn 的优雅取消（仅在非 `Idle` 时生效，不毒化下一轮）。
    pub fn cancel(&self) {
        if !self.turn_running() {
            return;
        }
        self.set_turn_phase(TurnPhase::Cancelling);
        self.cancel_token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancel();
    }

    /// 返回 `PlanModeController` 引用（`plan.exit` 工具注入用，M5 ）。
    ///
    /// `plan.exit` 是 `SideEffect::None` 工具（只读桶并行调度），不经
    /// `execute_side_effect_call`，故需通过持有的 controller 反向调用 Runtime
    /// 切换 `PermissionMode` + 缓存 `allowed_prompts`。
    #[must_use]
    pub fn plan_controller(&self) -> Arc<dyn PlanModeController> {
        // PlanModeController 由 Runtime 实现；这里返回一个共享 plan_state 的适配器。
        // Event Sourcing：注入 event_store/event_seq/durable_seq/session_id，
        // 让 `PermissionModeChanged` 事件持久化（replay 时重建 final_permission_mode）。
        Arc::new(PlanControllerHandle {
            state: self.plan_state.clone(),
            events: self.events.clone(),
            session_id: self.session.id.clone(),
            event_store: self.event_store.clone(),
            event_seq: self.event_seq.clone(),
            durable_seq: self.durable_seq.clone(),
        })
    }

    /// 返回 `SubagentRunner` 引用（`task.spawn` 工具注入用，M5 ）。
    ///
    /// `task.spawn` 是 `SideEffect::None` 工具（父 Agent 只接收 `summary`，
    /// 子 Agent 的副作用在其自身的权限检查中处理，C-05），不经
    /// `execute_side_effect_call`，故需通过持有的 runner 反向调用 Runtime 派发。
    #[must_use]
    pub fn subagent_runner(&self) -> Arc<dyn crate::agent::SubagentRunner> {
        self.subagent_runner.clone()
    }

    /// 返回 `Journal` 引用（`/undo` REPL 命令用，M5 ）。
    ///
    /// `file-undo` feature 未启用时返回 `None`，CLI 据此决定 `/undo` 是否可用。
    #[must_use]
    pub fn journal(&self) -> Option<Arc<dyn Journal>> {
        self.journal.clone()
    }

    /// 注册依赖 Runtime 自身引用的工具（`plan.exit`/`task.spawn`，M5 ）。
    ///
    /// 这些工具需要 `plan_controller()`/`subagent_runner()`，只能在 Runtime 构造后
    /// 注册（chicken-and-egg：tools 需要 Runtime 引用，Runtime 需要 tools）。
    /// CLI 在 `build_runtime` 后调用此方法补注册。
    ///
    /// # Panics
    /// 不会 panic；重复注册同名工具会覆盖（与 `ToolRegistry::register` 语义一致）。
    pub fn register_dynamic_tool(&mut self, tool: Arc<dyn crate::tool::Tool>) {
        self.tools.register(tool);
    }

    /// 恢复会话历史到上下文管理器（`--resume`/`--fork-session` 用）。
    ///
    /// 将 `self.session.messages` 逐条注入 `ContextManager`，使后续 `run_turn` 能
    /// 基于历史上下文继续对话。仅在 `RuntimeBuilder::session` 设置预加载会话后调用
    /// 一次；对新建会话（空消息）调用是 no-op。
    ///
    /// 消息已在磁盘（首次 `storage.append` 时落盘），此处只回填内存上下文,
    /// **不重复落盘**——后续 `run_turn` 的新消息才走 `storage.append`。
    ///
    /// # Errors
    /// 当前 `ContextManager::append` 不返回错误；保留 `Result` 为未来扩展（如
    /// 压缩管道在回填时触发熔断）预留。
    pub async fn restore_history(&self) -> Result<(), RuntimeError> {
        let count = self.session.messages.len();
        // 防御修复：历史中仍悬空的 tool_calls 补合成错误结果
        // （防"崩溃发生在 persist 之前"的极端情况）。磁盘消息不动，仅在 ctx 层
        // 修复——每次 resume 幂等重建，保证发给 provider 的历史对严格 provider 合法。
        let repaired = super::repair::repair_dangling_tool_calls(self.session.messages.clone());
        for msg in &repaired {
            self.ctx.append(msg.clone()).await;
        }
        if count > 0 {
            tracing::info!(session = %self.session.id, restored = count, "history restored");
        }
        Ok(())
    }

    /// 返回 `EventStore` 引用（SSE cursor durable recovery 用，见 `design.md` §25.5）。
    ///
    /// SSE handler 在 `Last-Event-ID` 已从内存 ring buffer evict 但 ≤ `durable_seq`
    /// 时，通过此引用调 `EventStore::load_after` 重放持久化事件，避免发
    /// `RehydrateRequired`（与协同）。
    ///
    /// 返回 `Arc<dyn EventStore>`：未注入 event sourcing 时为 `NoopEventStore`，
    /// `load_after` 返回空 Vec（调用方据此回退到 `RehydrateRequired`）。
    #[must_use]
    pub fn event_store(&self) -> Arc<dyn EventStore> {
        self.event_store.clone()
    }

    /// 返回技能存储引用（供 frontend 读取技能清单，`skill.list` 工具使用）。
    #[must_use]
    pub fn skill_store(&self) -> Arc<dyn crate::skill::SkillStore> {
        self.skill_store.clone()
    }

    /// 生成会话摘要并落盘 `index.json`。
    ///
    /// 在会话退出前调用：从 `ContextManager` 快照消息 → 调注入的
    /// `SessionSummarizer` 生成摘要（降级链：主 provider → 备用 → 启发式兜底，
    /// C-29 永不失败）→ `Storage::update_summary` 落盘。
    ///
    /// 返回 `Ok(Some(summary))` 表示成功生成并落盘；`Ok(None)` 表示 no-op
    /// （未注入 summarizer 或会话无消息）—— `/summary` 命令与 TUI 展示需要
    /// 拿回摘要文本，CLI 退出路径忽略返回值。
    ///
    /// 摘要的**消费方**仅会话列表展示
    /// （`Storage::list_sessions` 的 `summary` 字段，server 侧 `session_mgr` 用）——
    /// "跨会话恢复"（新会话 system 段注入 `session_context` 块，见 rules.md §5
    /// `[Context]`）的注入半边**未实现**。注入涉及工作目录作用域设计决策
    /// （`SessionListItem` 无 workdir 字段，无法按项目过滤摘要来源），
    /// 误注入会把无关项目上下文带入新会话——修复列为设计决策项，不在此
    /// 半实现（避免行为惊吓）。
    ///
    /// `session_summarizer` 未注入或会话无消息时为 no-op（返回 `Ok(None)`）。
    /// 摘要失败仅记 `warn` 日志，不阻塞会话退出（best effort，与会话生命周期解耦）。
    ///
    /// # Errors
    /// 仅当 `Storage::update_summary` 失败时返回 `RuntimeError::Storage`；
    /// 摘要生成本身永不失败（启发式兜底，C-29）。
    pub async fn summarize_session(&self) -> Result<Option<String>, RuntimeError> {
        let Some(summarizer) = &self.session_summarizer else {
            return Ok(None);
        };
        let snap = self.ctx.snapshot().await;
        if snap.messages.is_empty() {
            return Ok(None);
        }
        let summary = match summarizer.summarize(&snap.messages).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    session = %self.session.id,
                    "session summary generation failed"
                );
                return Ok(None);
            }
        };
        if let Err(e) = self
            .storage
            .update_summary(&self.session.id, &summary)
            .await
        {
            tracing::warn!(
                error = %e,
                session = %self.session.id,
                "会话摘要落盘失败（best effort，不阻塞退出）"
            );
            return Err(RuntimeError::Storage(e));
        }
        tracing::info!(
            session = %self.session.id,
            summary_chars = summary.chars().count(),
            "会话摘要已落盘"
        );
        Ok(Some(summary))
    }

    /// 驱动单轮对话（用户输入 → 最终回复或失败）。
    ///
    /// 循环不变量（见 `design.md` §2.1）：
    /// 1. 消息先写盘（`storage.append`）再入上下文（`ctx.append`）再广播
    /// 2. 无工具调用时立即 `TurnEnd` 退出
    /// 3. 有工具调用则执行后回到步骤 2
    ///
    /// 三道终止防御（C-13 单轮调用上限的补充）：
    /// - `max_tool_iters`：迭代轮次硬上限（默认 50）
    /// - 重复检测：整轮签名连续命中末级阈值（默认 `[3, 5, 8]` 为 8 轮；空数组回退 3 轮）则提前终止
    /// - `turn_timeout`：整个 turn 超时（默认 600s）→ `Stopped`
    /// - Ctrl-C cancel：`cancel()` 触发 → `Interrupted`（已落盘消息不丢失）
    /// - 沙箱拒绝熔断（C-30）：单 turn 内 ≥3 次拒绝注入提醒，≥5 次强制 `TurnEnd`
    ///
    /// # Errors
    /// LLM 调用失败、工具执行失败、存储失败等返回 `RuntimeError`。
    #[allow(clippy::too_many_lines)]
    pub fn run_turn(
        &self,
        user_input: UserInput,
    ) -> impl Future<Output = Result<TurnOutcome, RuntimeError>> + '_ {
        let span = tracing::info_span!("turn", session = %self.session.id);
        // 详细日志：turn 总耗时（跨多次 LLM 调用 + 工具执行，见 observability.md §7.2）
        let turn_start = std::time::Instant::now();
        // 使用 `.instrument(span)` 而非 `span.enter()`——`Entered` guard 是 `!Send`，
        // 跨 await 持有会导致 future 非 `Send`（axum / `tokio::spawn` 需要 `Send`）。
        async move {
            // Single-turn invariant: reject concurrent turns on the same Runtime immediately.
            let _turn_gate = self
                .turn_gate
                .try_lock()
                .map_err(|_| RuntimeError::TurnInProgress)?;

            // Enter Preparing phase; RAII guard resets back to Idle on any exit or panic.
            self.set_turn_phase(TurnPhase::Preparing);
            let turn_guard = TurnPhaseGuard(&self.turn_phase);

            // turn 开始：重置沙箱拒绝熔断器（单 turn 内有效，C-30）
            self.sandbox_breaker.reset();
            metrics::set_circuit_breaker("sandbox", "closed");

            // turn 边界白名单配置热更新（ConfigWatcher 仅探测变更并
            // 广播 `Event::ConfigChanged`，具体应用在本方法执行，见 tech-stack.md §13）。
            self.reload_safe_config().await;

            // 全量接线：SessionStart（每会话恰一次）
            if !self
                .session_start_done
                .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                self.run_lifecycle_hook(crate::hooks::HookEvent::SessionStart, serde_json::Value::Null)
                    .await;
            }

            // 全量接线：UserPromptSubmit（携带 prompt 文本）
            self.run_lifecycle_hook(
                crate::hooks::HookEvent::UserPromptSubmit,
                serde_json::json!({ "prompt": user_input.text }),
            )
            .await;

            // 全量接线：asyncRewake 完成结果注入下一请求 system 头部
            for r in self.rewake.poll_completed().await {
                self.pending_hook_contexts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(format!(
                        "<async_rewake hook=\"{}\">\n{}\n</async_rewake>",
                        r.hook_name, r.context
                    ));
            }

            // 0. 轮前捕获独立 Shadow Git 工作区检查点（best-effort，Tree SHA 相同自动去重）。
            //    只读沙箱策略无法修改工作区，跳过扫描消除首轮冷启动延迟。
            {
                let ws_snap = self.workspace_snapshot();
                if !matches!(
                    ws_snap.sandbox_policy,
                    crate::sandbox::SandboxPolicy::ReadOnly
                ) {
                    let ws_dir = ws_snap.workdir;
                    let turn_idx = self.current_turn.load(std::sync::atomic::Ordering::Relaxed);
                    let msg_count = self.ctx.message_count();
                    match self
                        .checkpoints
                        .capture(&self.session.id, &ws_dir, turn_idx, msg_count)
                        .await
                    {
                        Ok(Some(_)) => {
                            // 新检查点落盘会清空 Shadow Git 的 redo 栈，同步清空对话 redo 栈防错位
                            self.redo_messages_stack
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .clear();
                        }
                        Ok(None) => {}
                        Err(e) => {
                            tracing::debug!(error = %e, "shadow checkpoint capture skipped");
                        }
                    }
                }
            }

            // 1. 构造用户消息并入库（消费多模态 attachments 与 context_hint，RFC-0004 Track 2）
            let ws_dir_for_input = self.workspace_snapshot().workdir;
            let user_msg =
                super::harness::build_user_message_from_input(user_input, &ws_dir_for_input);
            self.persist_message_and_emit(user_msg).await?;

            // 配置快照：锁内短读后克隆（turn 循环内多处读取不再重复取锁）。
            // `max_iters`/`turn_timeout` 为 Copy 值，供外层 select! 超时分支复用。
            let config_snapshot = {
                let cfg = self.config.read().unwrap_or_else(std::sync::PoisonError::into_inner);
                cfg.clone()
            };
            let max_iters = config_snapshot.context.max_tool_iters;
            let turn_timeout = Duration::from_secs(config_snapshot.context.turn_timeout_sec);

            // 主循环封装为 future，由外层 select! 与 timeout/cancel 组合。
            // 使用 `async move` 避免 `async` 捕获 `&self` 的引用（产生 `&&self`），
            // 让 future 类型只借用 `&self`（单层引用），可与 SDK 的 `Box::pin` 配合。
            let turn_fut = async move {
                // 重复检测：整轮签名用于硬停止（连续 ≥ 末级阈值），
                // 单工具指纹用于软提醒（逐级阈值 [3,5,8]）。
                let mut call_signatures: Vec<String> = Vec::new();
                // 指纹 → 本 turn 内连续出现次数
                let mut fingerprint_streaks: HashMap<String, u32> = HashMap::new();
                // 指纹 → 已提醒的最高阈值级（避免同一级重复提醒）
                let mut reminded_levels: HashMap<String, u32> = HashMap::new();
                // Verification Gate 本轮已执行的自动校验重试计数（RFC-0003 Stage 6）
                let mut verify_attempts: u32 = 0;

                for iter in 0..max_iters {
                    self.current_turn
                        .store(iter, std::sync::atomic::Ordering::Relaxed);
                    // 会话级美元花费预算硬护栏（RFC-0004 Track 2）：超限时 fail-closed 停止新推理步
                    if let Some(max_usd) = config_snapshot.context.max_budget_usd {
                        let spent = self.cost_stats().total_cost_usd;
                        if spent >= max_usd {
                            let notice = format!(
                                "[预算护栏触发：本会话累计估算费用 ${spent:.4} 已达到上限 ${max_usd:.4}，已停止继续推理]"
                            );
                            tracing::warn!(spent, max_usd, "session max_budget_usd reached; stopping turn");
                            self.append_terminal_notice(&notice).await;
                            let event = Event::TurnEnd {
                                stop_reason: StopReason::Stopped,
                            };
                            self.persist_event(&event).await;
                            self.events.emit(event);
                            return Ok(TurnOutcome::Finished(Message::assistant_text(notice)));
                        }
                    }
                    // 2. 构建请求（system + tools + 压缩后的历史）
                    let mut req = match self.ctx.build_chat_request(&self.tools, &config_snapshot).await {
                        Ok(r) => r,
                        Err(e) => {
                            metrics::record_error("context");
                            return Err(e);
                        }
                    };

                    // 3. 流式调用 LLM
                    // Hook 注入上下文消费：包裹 `<hook_context>` 边界并追加到瞬态尾段
                    // （保持稳定 system 前缀字节不变，避免击穿 Anthropic/OpenAI Prompt Cache）。
                    // 保留本步排空的 hook 上下文，避免紧急 ContextLength 压缩重建请求时丢失。
                    let mut step_hook_contexts =
                        Self::drain_pending_hook_contexts(&self.pending_hook_contexts);
                    Self::append_hook_contexts_to_system(&step_hook_contexts, &mut req.system);

                    // 配对完整性最后防线：压缩管道丢弃边界可能切断
                    // tool_use/tool_result 配对 → 严格 provider 400 死局。幂等
                    // 纯函数，仅作用于本次请求副本，不回写 storage/ctx。
                    req.messages = super::repair::repair_request_messages(req.messages);
                    // Emergency compaction: on a first ContextLength error, compact once and retry.
                    let mut emergency_compressed = false;
                    let (assistant_msg, llm_stop_reason, llm_usage) = loop {
                        self.set_turn_phase(TurnPhase::Streaming);
                        match self.stream_llm(req).await {
                            Ok(msg) => break msg,
                            Err(e)
                                if !emergency_compressed
                                    && matches!(&e, crate::model::LlmError::ContextLength(_)) =>
                            {
                                tracing::warn!(
                                    error = %e,
                                    "LLM 400 上下文超长：紧急压缩后重试一次"
                                );
                                self.set_turn_phase(TurnPhase::Compacting);
                                emergency_compressed = true;
                                let compress_res = if iter > 0 {
                                    self.ctx
                                        .compact_phase(crate::context::CompactionPhase::MidTurn, None)
                                        .await
                                        .map(|_| ())
                                } else {
                                    self.ctx.force_compress().await
                                };
                                if let Err(ce) = compress_res {
                                    metrics::record_error("context");
                                    //   返回压缩管道本身的错误（熔断/降级链），
                                    // 而非原始 ContextLength——审计可区分"LLM 400"与"压缩熔断"。
                                    return Ok(TurnOutcome::Failed(ce));
                                }
                                match self
                                    .ctx
                                    .build_chat_request(&self.tools, &config_snapshot)
                                    .await
                                {
                                    Ok(new_req) => req = new_req,
                                    Err(ce) => {
                                        metrics::record_error("context");
                                        return Ok(TurnOutcome::Failed(ce));
                                    }
                                }
                                step_hook_contexts.extend(Self::drain_pending_hook_contexts(
                                    &self.pending_hook_contexts,
                                ));
                                Self::append_hook_contexts_to_system(
                                    &step_hook_contexts,
                                    &mut req.system,
                                );
                                // 紧急压缩可能切断配对或产生 assistant 首消息，重试前必须执行配对修复
                                req.messages = super::repair::repair_request_messages(req.messages);
                            }
                            Err(e) => {
                                metrics::record_error("llm");
                                return Ok(TurnOutcome::Failed(e.into()));
                            }
                        }
                    };

                    // 4. 落盘 assistant 消息
                    self.persist_message_and_emit(assistant_msg.clone()).await?;
                    // count_tokens 校准：真实 input_tokens 回灌本地估算
                    if let Some(u) = llm_usage {
                        self.ctx.calibrate(u.input_tokens);
                    }

                    // 5. 无工具调用 → 先检查轮中纠偏队列，再执行 Verification Gate（如配置），通过后终止。
                    if assistant_msg.tool_calls.is_empty() {
                        if self.drain_steering_messages().await? > 0 {
                            continue;
                        }
                        if let Some(ref verify_cmd) = config_snapshot.verify.command
                            && !verify_cmd.trim().is_empty()
                            && verify_attempts < config_snapshot.verify.max_retries
                        {
                            verify_attempts += 1;
                            if let Some(failure_feedback) = self
                                .run_verification_gate(
                                    verify_cmd,
                                    config_snapshot.verify.timeout_sec,
                                    verify_attempts,
                                    config_snapshot.verify.max_retries,
                                )
                                .await
                            {
                                let fb_msg = Message::user_text(failure_feedback);
                                self.persist_message_and_emit(fb_msg).await?;
                                continue;
                            }
                        }
                        let event = Event::TurnEnd {
                            stop_reason: llm_stop_reason.unwrap_or(StopReason::EndTurn),
                        };
                        self.persist_event(&event).await;
                        self.events.emit(event);
                        return Ok(TurnOutcome::Finished(assistant_msg));
                    }

                    // 5.1 重复检测：中间级触发软提醒，末级阈值（空数组回退 3）触发硬停止。
                    let thresholds = &config_snapshot.tools.repeat_guard_thresholds;
                    let hard_stop_count = thresholds.last().copied().unwrap_or(3);
                    let sig = repeat_guard::tool_calls_signature(&assistant_msg.tool_calls);

                    // 5.1a 单工具指纹软提醒：**每轮**出现的指纹计数 +1（一轮内
                    //     多个相同调用只算一轮， 轮次语义），未出现的清零
                    //     （"连续"语义：中间隔一轮未调用即视为中断）。命中中间级
                    //     阈值且未提醒过该级时，缓冲提醒并入下一请求 system
                    //     头部（不替换工具输出、不 return——模型可见历史不失真）。
                    let mut current_fingerprints: HashSet<String> = HashSet::new();
                    for c in &assistant_msg.tool_calls {
                        current_fingerprints.insert(repeat_guard::tool_fingerprint(c));
                    }
                    {
                        for fp in &current_fingerprints {
                            *fingerprint_streaks.entry(fp.clone()).or_insert(0) += 1;
                        }
                        // 清理本轮未出现的指纹
                        fingerprint_streaks
                            .retain(|fp, _| current_fingerprints.contains(fp));
                    }
                    if !thresholds.is_empty() {
                        let mut reminder_ctx = None;
                        for (fp, streak) in &fingerprint_streaks {
                            if *streak > 1 {
                                for lvl in thresholds.iter().copied() {
                                    if *streak == lvl && lvl < hard_stop_count {
                                        let already = reminded_levels.get(fp).copied().unwrap_or(0);
                                        if lvl > already {
                                            reminder_ctx = Some((fp.clone(), lvl));
                                            reminded_levels.insert(fp.clone(), lvl);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some((fp, lvl)) = reminder_ctx {
                            // Buffer repeat warning into next request system header rather than inserting
                            // an inline System message between assistant(tool_calls) and tool_result.
                            self.pending_hook_contexts
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(format!(
                                    "<repeat_warning level=\"{lvl}\">\n\
                                     [系统提醒] 检测到重复工具调用 {fp} 已达 {lvl} 次。\
                                     若陷入死循环，请改变策略或调用 'stop' 结束本轮。\n\
                                     </repeat_warning>"
                                ));
                            tracing::warn!(fingerprint = %fp, lvl, "buffered soft repeat reminder");
                        }
                    }

                    // 5.1b 硬停止：整轮签名连续 ≥ 末级阈值 → 死循环，提前终止
                    //     （C-13 补充：max_tool_iters 之外的早期止损，避免无谓消耗）
                    call_signatures.push(sig);
                    if repeat_guard::is_repeating(&call_signatures, hard_stop_count) {
                        tracing::warn!("turn terminated: repeated tool calls detected");
                        // 回填已落盘 assistant tool_calls 的合成错误结果，防止后续 resume 400
                        self.backfill_missing_tool_results().await;
                        self.append_terminal_notice("[检测到重复工具调用，已终止以避免死循环]")
                            .await;
                        let event = Event::TurnEnd {
                            stop_reason: StopReason::Stopped,
                        };
                        self.persist_event(&event).await;
                        self.events.emit(event);
                        return Ok(TurnOutcome::Finished(Message::assistant_text(
                            "[检测到重复工具调用，已终止以避免死循环]".to_string(),
                        )));
                    }

                    // 6. 执行工具调用前：记录 step 边界开始（定位压缩点/中断点）。
                    //    log-only 事件（C-05：不进 transcript），携带将执行的
                    //    tool_call_ids 供回放/审计定位。
                    let step_ids: Vec<String> = assistant_msg
                        .tool_calls
                        .iter()
                        .map(|c| c.id.clone())
                        .collect();
                    let event = Event::StepStarted {
                        iter,
                        tool_call_ids: step_ids,
                    };
                    self.persist_event(&event).await;
                    self.events.emit(event);

                    self.set_turn_phase(TurnPhase::ExecutingTools);
                    let results = match self.execute_tool_calls(&assistant_msg.tool_calls).await {
                        Ok(r) => r,
                        Err(e) => {
                            metrics::record_error("tool");
                            self.backfill_missing_tool_results().await;
                            return Ok(TurnOutcome::Failed(e));
                        }
                    };

                    // 7. 落盘 tool_result 并入上下文
                    for (id, result) in &results {
                        let msg = Self::tool_result_message(id.clone(), result.clone());
                        self.persist_message_and_emit(msg).await?;
                    }

                    // 7.1 step 边界结束：结果已全部回灌。
                    //     cancel/timeout 中断时此事件缺失，可据此定位中断点。
                    let event = Event::StepEnded { iter };
                    self.persist_event(&event).await;
                    self.events.emit(event);

                    // C-30: force turn termination once sandbox denial breaker hard-trips.
                    if matches!(
                        self.sandbox_breaker.state(),
                        crate::sandbox::BreakerState::HardTripped
                    ) {
                        tracing::warn!("sandbox denial breaker hard-tripped: forcing turn end");
                        metrics::record_error("sandbox");
                        self.append_terminal_notice("[沙箱拒绝硬熔断：已强制终止本轮]").await;
                        let event = Event::TurnEnd {
                            stop_reason: StopReason::Stopped,
                        };
                        self.persist_event(&event).await;
                        self.events.emit(event);
                        return Ok(TurnOutcome::Finished(Message::assistant_text(
                            "[沙箱拒绝硬熔断：连续多次被内核级拒绝，已强制终止本轮]".to_string(),
                        )));
                    }

                    // 7.2 消费工具批次执行期间到达的 Mid-Turn Steering 纠偏指令（此时 tool_result
                    //     已全部回灌，追加 Role::User 严格满足 provider 消息配对不变式）。
                    let _ = self.drain_steering_messages().await?;
                }

                // 达到 max_iters 上限
                tracing::warn!(max_iters, "turn exceeded max tool iterations");
                self.append_terminal_notice("[达到最大工具调用轮次上限]").await;
                let event = Event::TurnEnd {
                    stop_reason: StopReason::Stopped,
                };
                self.persist_event(&event).await;
                self.events.emit(event);
                Ok(TurnOutcome::Finished(Message::assistant_text(
                    "[达到最大工具调用轮次上限]".to_string(),
                )))
            };

            // turn_timeout + Ctrl-C cancel（graceful stop；已落盘消息不丢失，C-13）
            // 三路 select：cancel 优先返回 Interrupted；timeout 返回 Finished(Stopped)；
            // turn_fut 正常完成则透传其 outcome（内部已 emit TurnEnd）。
            // 取消 future：锁内克隆当前 token（guard 即刻释放，无锁跨 await），
            // 克隆体绑定为具名局部变量，随 `cancelled()` future 存活。
            let cancel_token_now = self
                .cancel_token
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let cancel_fut = cancel_token_now.cancelled();
            let result: Result<TurnOutcome, RuntimeError> = tokio::select! {
                () = cancel_fut => {
                    self.set_turn_phase(TurnPhase::Cancelling);
                    tracing::info!("turn cancelled by user");
                    self.backfill_missing_tool_results().await;
                    self.append_terminal_notice("[已取消]").await;
                    let event = Event::TurnEnd {
                        stop_reason: StopReason::Interrupted,
                    };
                    self.persist_event(&event).await;
                    self.events.emit(event);
                    Ok(TurnOutcome::Interrupted(Message::assistant_text(
                        "[已取消]".to_string(),
                    )))
                }
                () = tokio::time::sleep(turn_timeout) => {
                    self.set_turn_phase(TurnPhase::Cancelling);
                    tracing::warn!(
                        timeout_sec = turn_timeout.as_secs(),
                        "turn timed out"
                    );
                    self.backfill_missing_tool_results().await;
                    self.append_terminal_notice("[turn 超时终止]").await;
                    let event = Event::TurnEnd {
                        stop_reason: StopReason::Stopped,
                    };
                    self.persist_event(&event).await;
                    self.events.emit(event);
                    Ok(TurnOutcome::Finished(Message::assistant_text(
                        "[turn 超时终止]".to_string(),
                    )))
                }
                outcome = turn_fut => outcome,
            };
            // Emit TurnEnd on Failed/Err paths so stream consumers always observe turn completion.
            if matches!(&result, Ok(TurnOutcome::Failed(_)) | Err(_)) {
                let event = Event::TurnEnd {
                    stop_reason: StopReason::Stopped,
                };
                self.persist_event(&event).await;
                self.events.emit(event);
            }
            // 详细日志：turn 结果摘要（重复工具循环/超时/取消均可从日志定位）
            match &result {
                Ok(o) => tracing::info!(
                    turn.elapsed_ms = u64::try_from(turn_start.elapsed().as_millis()).unwrap_or(u64::MAX),
                    turn.outcome = ?o,
                    "turn finished"
                ),
                Err(e) => tracing::warn!(
                    turn.elapsed_ms = u64::try_from(turn_start.elapsed().as_millis()).unwrap_or(u64::MAX),
                    error = %e,
                    "turn failed"
                ),
            }
            // Reset phase to Idle before deriving a fresh child token for the next turn
            // so concurrent cancel() calls between turns cannot cancel the new child token.
            drop(turn_guard);
            *self
                .cancel_token
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                self.root_cancel_token.child_token();
            // 清空本轮未消费的 Hook 注入缓冲——软重复提醒/
            // inject_context 在第 N 轮迭代末尾入缓冲，若随后硬停止/超时/取消，
            // 缓冲残留到下一个用户轮次的首个请求 system 头部（用户看到针对
            // 上一轮已终结问题的陈旧提醒）。
            self.pending_hook_contexts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
            self.steering_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
            result
        }
        .instrument(span)
    }

    /// `run_turn` 的 `'static` 变体：取 `Arc<Runtime>` owned，返回 `BoxFuture<'static>`。
    ///
    /// **设计原因**：`run_turn(&self) -> impl Future + '_` 的 future 借用 `&self`，
    /// 当被 server handler（axum `Handler` trait 要求 `'static` + HRTB）`.await` 时，
    /// 生命周期参数泄漏到外层 future 类型，编译器报 "implementation of `FnOnce`
    /// is not general enough"。
    ///
    /// **实现**：`self: Arc<Self>` owned 移入 `async move` 块，`run_turn(&*self)` 的
    /// 借用是块内局部借用，await 后即释放。`Box::pin` 把块装箱为 `BoxFuture<'static>`。
    ///
    /// # Errors
    /// 同 [`Runtime::run_turn`] 的运行时错误。
    pub fn run_turn_owned(
        self: Arc<Self>,
        user_input: UserInput,
    ) -> BoxFuture<'static, Result<TurnOutcome, RuntimeError>> {
        Box::pin(async move { self.run_turn(user_input).await })
    }

    /// 为会话中"有 `tool_calls` 但缺 `tool_result`"的 assistant 消息补合成错误结果
    ///。
    ///
    /// cancel/timeout 可能发生在工具执行中途：assistant 消息（含 `tool_calls`）已
    /// 落盘，但部分/全部 `tool_result` 未落盘，留下悬空调用——严格 provider（如
    /// Anthropic）要求每个 `tool_use` 必有 `tool_result`，resume 后请求会 400。
    /// 本方法对最后一个含 `tool_calls` 的 assistant 消息中**尚无结果**的调用补一条
    /// `is_error=true` 的合成 Tool 消息（落盘 + 入上下文 + 广播）。幂等：已齐的
    /// 调用跳过。
    ///
    /// 注意：事实源是 `storage` 而非 `self.session.messages`——后者仅含预加载
    /// 历史，运行期新增消息只写 storage/ctx，不更新 `session.messages`。
    async fn backfill_missing_tool_results(&self) {
        let Ok(msgs) = self.storage.load(&self.session.id).await else {
            return;
        };
        let Some(asst) = msgs
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant && !m.tool_calls.is_empty())
        else {
            return;
        };
        // 收集本 turn 已落盘（含 before-history）的 tool_result call_id
        let answered: std::collections::HashSet<&str> = msgs
            .iter()
            .filter_map(|m| {
                m.content.iter().find_map(|b| {
                    if let ContentBlock::ToolResult { call_id, .. } = b {
                        Some(call_id.as_str())
                    } else {
                        None
                    }
                })
            })
            .collect();
        for call in &asst.tool_calls {
            if answered.contains(call.id.as_str()) {
                continue;
            }
            let msg = Self::tool_result_message(
                call.id.clone(),
                ToolResult::err_text("[interrupted] 工具调用未执行（turn 被取消/超时）"),
            );
            // 统一经 persist_message_and_emit（SQLite 后端走单事务 Outbox + Session Tree parent_id）
            if let Err(e) = self.persist_message_and_emit(msg).await {
                tracing::warn!(error = %e, call_id = %call.id, "synthetic tool_result backfill persist failed");
            }
        }
    }

    /// 排空当前缓冲的 `<hook_context>` / `<repeat_warning>` 列表。
    fn drain_pending_hook_contexts(pending: &std::sync::Mutex<Vec<String>>) -> Vec<String> {
        pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect()
    }

    /// 将 `<hook_context>` / `<repeat_warning>` 追加到 `system` 的瞬态尾段，
    /// 保持稳定前缀字节不变以保护 Prompt Cache 命中率。
    fn append_hook_contexts_to_system(contexts: &[String], system: &mut String) {
        use std::fmt::Write as _;
        if contexts.is_empty() {
            return;
        }
        if !system.contains(crate::prompt::EPHEMERAL_SYSTEM_DELIMITER) {
            system.push_str(crate::prompt::EPHEMERAL_SYSTEM_DELIMITER);
        }
        for c in contexts {
            let _ = writeln!(system, "<hook_context>\n{c}\n</hook_context>");
        }
    }

    /// 排空并持久化轮中纠偏队列中的全部用户输入，返回实际注入条数。
    async fn drain_steering_messages(&self) -> Result<usize, RuntimeError> {
        let pending: Vec<UserInput> = self
            .steering_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect();
        if pending.is_empty() {
            return Ok(0);
        }
        let mut injected = 0usize;
        for input in pending {
            if input.text.trim().is_empty() {
                continue;
            }
            let msg = Message::user_text(input.text);
            self.persist_message_and_emit(msg).await?;
            injected += 1;
        }
        if injected > 0 {
            tracing::info!(
                session = %self.session.id,
                injected,
                "mid-turn steering messages injected"
            );
        }
        Ok(injected)
    }

    /// 完成前自动验证门（Verification Gate，RFC-0003 Stage 6）：
    /// 先经 Shell AST L0 黑名单拦截危险命令，再经 `shell.run`（复用 OS 沙箱 + `SAFE_ENV_WHITELIST`）
    /// 执行校验命令；通过返回 `None`，失败返回 `<verification_failed>` 反馈供模型自修。
    async fn run_verification_gate(
        &self,
        verify_cmd: &str,
        timeout_sec: u64,
        attempt: u32,
        max_retries: u32,
    ) -> Option<String> {
        let input = serde_json::json!({
            "command": verify_cmd,
            "timeout_ms": timeout_sec.saturating_mul(1000),
        });
        if crate::policy::engine::shell_ast::shell_hits_blacklist(&input) {
            tracing::warn!(command = %verify_cmd, "verification gate command blocked by L0 Shell AST blacklist");
            return None;
        }
        self.tools.get("shell.run")?;
        let ws = self.workspace_snapshot();
        let cancel_token = self.cancel_token();
        let ctx = crate::tool::ToolContext::new(ws.workdir, self.session.id.clone())
            .with_limits(Duration::from_secs(timeout_sec), 64 * 1024, 64 * 1024)
            .with_canceller(cancel_token)
            .with_sandbox(self.sandbox_driver.clone(), ws.sandbox_policy)
            .with_sandbox_fail_closed(self.sandbox_fail_closed);
        let call = crate::model::ToolCall {
            id: format!("verify-{attempt}-{}", ulid::Ulid::new()),
            name: "shell.run".to_string(),
            input,
        };
        match self.tools.dispatch(&call, &ctx).await {
            Ok(res) if !res.is_error => {
                tracing::info!(attempt, command = %verify_cmd, "verification gate passed");
                None
            }
            Ok(res) => {
                let output = match res.content {
                    crate::model::ToolContent::Text(t) => t,
                    crate::model::ToolContent::Json(v) => v.to_string(),
                    _ => "(non-text verification output)".to_string(),
                };
                tracing::warn!(attempt, max_retries, command = %verify_cmd, "verification gate failed; feeding back to agent");
                Some(format!(
                    "<verification_failed attempt=\"{attempt}/{max_retries}\" command=\"{verify_cmd}\">\n\
                     自动验证未通过，请根据下方输出修复问题后重新完成任务：\n\n{output}\n\
                     </verification_failed>"
                ))
            }
            Err(e) => {
                tracing::warn!(attempt, error = %e, command = %verify_cmd, "verification gate execution error");
                Some(format!(
                    "<verification_failed attempt=\"{attempt}/{max_retries}\" command=\"{verify_cmd}\">\n\
                     自动验证执行失败: {e}\n\
                     </verification_failed>"
                ))
            }
        }
    }

    /// 持久化并广播终态提示消息（失败仅告警不阻断中断路径；统一走单事务 Outbox 路径）。
    async fn append_terminal_notice(&self, text: &str) {
        let msg = Message::assistant_text(text.to_string());
        if let Err(e) = self.persist_message_and_emit(msg).await {
            tracing::warn!(error = %e, "terminal notice persist failed");
        }
    }

    /// 流式调用 LLM 并聚合为 assistant 消息。
    ///
    /// 返回 `(Message, Option<StopReason>)`：`stop_reason` 为 provider 报告的停止
    /// 原因（`MaxTokens` 截断等），供 `run_turn` 透传到 `Event::TurnEnd`——不再
    /// 硬编码 `EndTurn`。
    ///
    /// `OTel`：`llm_call` span 包裹整次 provider 调用（design.md §15.1），字段不含
    /// 凭证（C-04：仅记 model 与消息数，不记 input 原文）。
    #[allow(clippy::too_many_lines)]
    async fn stream_llm(
        &self,
        req: ChatRequest,
    ) -> Result<(Message, Option<StopReason>, Option<crate::provider::Usage>), crate::model::LlmError>
    {
        let timer = metrics::start_timer();
        let model_name = req.params.model.clone();
        let provider_id = self.provider.id();
        let span = tracing::info_span!(
            "llm_call",
            session.id = %self.session.id,
            llm.provider = %provider_id,
            llm.model = %model_name,
            message_count = req.messages.len(),
            otel.name = span_name::LLM_CHAT_STREAM,
        );

        // 详细日志（排查用）：请求元信息 + 响应统计。字段不含 input 原文与凭证（C-04）。
        tracing::info!(
            llm.provider = %provider_id,
            llm.model = %model_name,
            llm.message_count = req.messages.len(),
            phase = "request",
            "llm_call started"
        );

        // `.instrument(span)` 替代 `span.enter()` guard：
        // entered guard 跨 `.await` 持有依赖线程局部语义，与 `run_turn` 的
        // instrument 风格自相矛盾且 future 搬移时 span 归属错误。整个流式消费
        // 体作为 inner future 被 instrument，span 跟随执行位置。
        async move {
        let mut stream = self.provider.chat_stream(req).await?;
        let mut acc = DeltaAccumulator::new();
        self.events.emit(Event::TurnStreamingStarted);

        let mut text_chars = 0usize;
        let mut reasoning_chars = 0usize;
        let mut tool_calls = 0usize;
        while let Some(delta) = stream.next().await {
            // 流中错误：若已累积**纯文本**内容（UI 已通过
            // Token 事件展示），直接上抛会把它连同 acc 一起丢弃——重放/审计与会话
            // 不一致。此时记错误指标后降级为 `StopReason::Stopped` 的部分消息返回；
            // 工具调用中途出错则参数完整性无法保证，维持原语义上抛。
            let delta = match delta {
                Ok(d) => d,
                Err(e) => {
                    if !acc.has_tool_calls() && !acc.text().is_empty() {
                        metrics::record_error("llm");
                        tracing::warn!(
                            error = %e,
                            salvaged_chars = text_chars,
                            "llm stream error mid-turn; salvaging partial text output (stop_reason=Stopped)"
                        );
                        let usage = acc.usage().cloned();
                        return Ok((acc.finalize(), Some(StopReason::Stopped), usage));
                    }
                    return Err(e);
                }
            };
            match &delta {
                Delta::Text(s) => {
                    text_chars += s.chars().count();
                    self.events.emit(Event::Token(s.clone()));
                }
                Delta::Reasoning(s) => {
                    reasoning_chars += s.chars().count();
                    self.events.emit(Event::ReasoningDelta(s.clone()));
                }
                Delta::ToolCall(_) => tool_calls += 1,
                _ => {}
            }
            acc.push(delta);
        }

        // Metrics & SessionCostStats: 记录 LLM token 消耗与实时成本
        if let Some(usage) = acc.usage() {
            {
                let mut stats = self
                    .cost_stats
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                stats.record_usage(&model_name, usage);
            }
            metrics::record_llm_tokens(&model_name, "input", usage.input_tokens as u64);
            metrics::record_llm_tokens(&model_name, "output", usage.output_tokens as u64);
            if let Some(cached) = usage.cache_read {
                metrics::record_llm_tokens(&model_name, "cached", cached as u64);
                metrics::record_llm_cache_hit_ratio(
                    provider_id,
                    usage.input_tokens as u64,
                    cached as u64,
                );
            }
            // 详细日志：响应统计（模型调用过程可观测，见 observability.md §7.2）
            tracing::info!(
                llm.elapsed_ms = u64::try_from(timer.elapsed().as_millis()).unwrap_or(u64::MAX),
                llm.input_tokens = usage.input_tokens,
                llm.output_tokens = usage.output_tokens,
                llm.cache_read_tokens = usage.cache_read.unwrap_or(0),
                llm.text_chars = text_chars,
                llm.reasoning_chars = reasoning_chars,
                llm.tool_calls = tool_calls,
                llm.stop_reason = ?acc.stop_reason(),
                phase = "response",
                "llm_call finished"
            );
        } else {
            tracing::info!(
                llm.elapsed_ms = u64::try_from(timer.elapsed().as_millis()).unwrap_or(u64::MAX),
                llm.text_chars = text_chars,
                llm.reasoning_chars = reasoning_chars,
                llm.tool_calls = tool_calls,
                phase = "response",
                "llm_call finished (no usage)"
            );
        }
        // Metrics: 记录 LLM 调用延迟
        metrics::record_elapsed("llm_call_duration_ms", "model", &model_name, timer);
        let stop_reason = acc.stop_reason().cloned();
        let usage = acc.usage().cloned();
        Ok((acc.finalize(), stop_reason, usage))
        }
        .instrument(span)
        .await
    }
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runtime")
            .field("session_id", &self.session.id)
            .field(
                "workdir",
                &self.workspace.try_read().map_or_else(
                    |_| camino::Utf8PathBuf::from("<locked>"),
                    |guard| guard.workdir.clone(),
                ),
            )
            .field("tools_count", &self.tools.len())
            .finish_non_exhaustive()
    }
}

// 静态断言：`Runtime` 是 `Send + Sync`（多线程 runtime / axum 需要）。
// 通过 `const` 绑定强制 trait bound 检查，无需运行时调用。
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Runtime>();
};
