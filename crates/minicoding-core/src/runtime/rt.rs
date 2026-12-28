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
use crate::config::{ConfigWatcher, RuntimeConfig};
use crate::context::ContextManager;
use crate::hooks::HookRegistry;
use crate::model::{Message, RuntimeError, Session, UserInput};
use crate::policy::{PermissionPolicy, PermissionPrompter, PlanModeController, PlanModeSnapshot};
use crate::provider::LlmProvider;
use crate::runtime::EventBus;
use crate::sandbox::SandboxDriver;
use crate::storage::{AtomicSessionOutbox, AuditSink, EventStore, SnapshotStore, Storage};
use crate::tool::ToolRegistry;
use camino::Utf8PathBuf;
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use tokio::sync::{Mutex as TokioMutex, RwLock};
use tokio_util::sync::CancellationToken;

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

/// 统一 Redo 操作栈条目类型，确保 `ConversationOnly` 锚点回溯与 Shadow Git 检查点回溯按真实 LIFO 顺序撤销。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RedoKind {
    /// 纯对话锚点回溯（未触及 Shadow Git 检查点）。
    ConvOnly,
    /// Shadow Git 检查点回溯（含 `CodeOnly` / `Both` / 回退型 `ConversationOnly` / `/undo`）。
    Checkpoint,
}

/// 纯对话锚点回溯 Redo 快照：`(回溯前完整消息, 全部弹出锚点[按原栈序], 回溯前压缩分割线锚点)`。
pub(crate) type RedoConvOnlyEntry = (Vec<Message>, Vec<usize>, Option<String>);
/// 检查点回溯 Redo 快照：`(回溯前完整消息, 回溯前压缩分割线锚点)`。
pub(crate) type RedoMessagesEntry = (Vec<Message>, Option<String>);

/// RAII guard resetting `turn_phase` back to [`TurnPhase::Idle`] on exit or panic.
pub(super) struct TurnPhaseGuard<'a>(pub(super) &'a std::sync::atomic::AtomicU8);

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
    /// 上次热更新读取的 `config.toml` `(modified, len)` 缓存指纹，未变更时 O(1) 跳过磁盘读与双解析。
    pub(crate) last_config_stamp: std::sync::Mutex<Option<(std::time::SystemTime, u64)>>,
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
    /// OS 沙箱驱动（`shell.run` / `git.apply` 在 spawn 子进程前 `apply`，C-22）。
    pub(crate) sandbox_driver: Arc<dyn SandboxDriver>,
    /// 沙箱不可用/初始化失败时 fail-closed（`true` → 拒绝执行而非询问沙箱外运行）。
    pub(crate) sandbox_fail_closed: bool,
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
    /// 本回合是否已懒触发 Shadow Git 工作区检查点（推迟至首个变更类工具执行前单次捕获，纯问答/只读探索零 TTFT 延迟）。
    pub(crate) turn_checkpoint_captured: std::sync::atomic::AtomicBool,
    /// 本回合开始前的消息计数快照（供懒触发 Shadow Git 检查点记录回溯锚点）。
    pub(crate) turn_start_msg_count: std::sync::atomic::AtomicUsize,
    /// 每回合开始时的独立对话消息数锚点栈（最多保留 64 轮），使纯问答/只读回合在未触发
    /// 懒 Shadow Git 检查点时依然支持精准 `/rewind --mode conversation_only` 与 `/redo-rewind`。
    pub(crate) turn_msg_anchors: std::sync::Mutex<Vec<usize>>,
    /// `/rewind --mode conversation_only` 专用的无 Git 对话 Redo 栈（`(回溯前完整消息, 弹出锚点, 回溯前压缩锚点)`）。
    pub(crate) redo_conv_only_stack: std::sync::Mutex<Vec<RedoConvOnlyEntry>>,
    /// `/rewind` 前保存的对话历史快照栈（`None` 对应 `CodeOnly` 回溯，与 `checkpoints.redo_stack` 1:1 对齐）。
    pub(crate) redo_messages_stack: std::sync::Mutex<Vec<Option<RedoMessagesEntry>>>,
    /// 统一 Redo 顺序栈（严格对齐 `ConversationOnly` 锚点回溯与 Shadow Git 检查点回溯的 LIFO 顺序）。
    pub(crate) redo_order: std::sync::Mutex<Vec<RedoKind>>,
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
                match self
                    .ctx
                    .compact_phase(crate::context::CompactionPhase::ModelSwitch, None)
                    .await
                {
                    Ok(summary) => {
                        if summary.summarized_count > 0 || summary.truncated_count > 0 {
                            self.persist_snapshot_now().await;
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "ModelSwitch pre-compaction failed (continuing)");
                    }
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

    pub(super) fn set_turn_phase(&self, phase: TurnPhase) {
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
            audit: self.audit.clone(),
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

    /// 生成会话标题/列表摘要并落盘至 `sessions.summary`（供会话列表展示与 `/summary` 命令）。
    ///
    /// 直接复用核心降级链 `crate::context::summarize_with_fallback_focus`（主 provider → 启发式兜底，C-29），
    /// 不再维护独立的 `SessionSummarizer` trait 注入链。会话无消息时为 no-op（返回 `Ok(None)`）。
    ///
    /// # Errors
    /// 仅当 `Storage::update_summary` 失败时返回 `RuntimeError::Storage`。
    pub async fn summarize_session(&self) -> Result<Option<String>, RuntimeError> {
        let snap = self.ctx.snapshot().await;
        if snap.messages.is_empty() {
            return Ok(None);
        }
        let refs: Vec<&Message> = snap.messages.iter().collect();
        let cfg = crate::context::SummarizeConfig {
            ratio: 1.0,
            max_summary_tokens: 512,
            llm_timeout_secs: 30,
        };
        let summary = match crate::context::summarize_with_fallback_focus(
            &refs,
            self.provider.as_ref(),
            None,
            &cfg,
            Some(
                "Produce a concise session title/summary (<= 500 chars) covering goals, key files changed, and outcome.",
            ),
        )
        .await
        {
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

    /// 显式设置并锁定当前会话标题（供 CLI `/rename <标题>` 等前端调用，规范化空白与控制字符并限长 120 字符）。
    ///
    /// # Errors
    /// 标题规范化后为空返回 `RuntimeError::Config`，存储落盘失败返回 `RuntimeError::Storage`。
    pub async fn set_session_title(&self, title: &str) -> Result<String, RuntimeError> {
        const MAX_TITLE_CHARS: usize = 120;
        let normalized: String = title
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_TITLE_CHARS)
            .collect();
        if normalized.is_empty() {
            return Err(RuntimeError::Config("会话标题不能为空".to_string()));
        }
        self.storage
            .set_title(&self.session.id, &normalized)
            .await
            .map_err(RuntimeError::Storage)?;
        Ok(normalized)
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
