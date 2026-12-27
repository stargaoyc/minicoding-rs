//! `ContextManager` trait（见 `api.md` §3.7）。
//!
//! M1 简化：Runtime 直接持有消息列表，M3 完整实现压缩管道。
//!
//! 手动 `Pin<Box<dyn Future + Send>>` 返回类型保证 `dyn` 兼容。

use crate::config::RuntimeConfig;
use crate::model::{Message, RuntimeError};
use crate::provider::{BoxFuture, ChatRequest};
use crate::tool::ToolRegistry;

/// 上下文快照（用于压缩前后状态保留）。
#[derive(Debug, Clone, Default)]
pub struct ContextSnapshot {
    pub messages: Vec<Message>,
    pub token_count: usize,
}

/// 上下文空间占用透视报告（供 `/context` 命令展示）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextBreakdown {
    pub context_window: usize,
    pub high_watermark: usize,
    pub low_watermark: usize,
    pub system_tokens: usize,
    pub tools_tokens: usize,
    pub history_tokens: usize,
    pub message_count: usize,
}

impl ContextBreakdown {
    /// 已用总 token（system + tools + history）。
    #[must_use]
    pub const fn used_tokens(&self) -> usize {
        self.system_tokens
            .saturating_add(self.tools_tokens)
            .saturating_add(self.history_tokens)
    }

    /// 距高水位剩余可用 token。
    #[must_use]
    pub const fn free_until_compact(&self) -> usize {
        self.high_watermark.saturating_sub(self.used_tokens())
    }
}

/// 手动或自动压缩的结果摘要（供 `/compact` 反馈）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactionSummary {
    pub tokens_before: usize,
    pub tokens_after: usize,
    pub masked_count: usize,
    pub summarized_count: usize,
    pub truncated_count: usize,
}

/// 上下文管理器 trait（`dyn` 兼容）。
pub trait ContextManager: Send + Sync {
    fn append(&self, msg: Message) -> BoxFuture<'_, ()>;
    fn build_chat_request(
        &self,
        tools: &ToolRegistry,
        config: &RuntimeConfig,
    ) -> BoxFuture<'_, Result<ChatRequest, RuntimeError>>;
    fn snapshot(&self) -> BoxFuture<'_, ContextSnapshot>;
    fn restore(&self, snap: ContextSnapshot) -> BoxFuture<'_, ()>;
    fn token_count(&self) -> usize;
    fn message_count(&self) -> usize;
    /// 会话 id 提示：Runtime 构造时调用，供压缩审计等内部记录使用。
    fn set_session_hint(&self, _id: &str) {}

    /// 工作目录提示：供 `Runtime::switch_workdir` 同步动态 system prompt 与 Hook cwd。
    fn set_workdir_hint(&self, _workdir: &camino::Utf8Path) {}

    /// 异步工作目录切换提示：将新目录 `AGENTS.md`/`CLAUDE.md` 磁盘加载移入阻塞线程池，
    /// 避免在 Tokio async worker 线程上同步读盘。默认回退同步 [`Self::set_workdir_hint`]。
    fn set_workdir_hint_async(&self, workdir: camino::Utf8PathBuf) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.set_workdir_hint(&workdir);
        })
    }

    /// 使动态 system prompt 增量缓存失效（当记忆、任务进度或规则文件变更后调用）。
    fn invalidate_system_prompt_cache(&self) {}

    /// 用 provider 返回的真实 `Usage.input_tokens` 校准本地 token 估算
    /// 本地 BPE/近似分词与 provider 实际计费口径
    /// 存在漂移，长会话累积显著。默认 no-op；实现方以指数平滑吸收校准值，
    /// 避免单次异常值抖动。
    fn calibrate(&self, _actual_input_tokens: usize) {}

    /// 强制压缩：真实 400 上下文超长
    /// （`LlmError::ContextLength`）时由 Runtime 主动触发一次压缩后重试——
    /// 此时上下文可能未超**本地**阈值（模型真实窗口 < 配置窗口，如 `DeepSeek` 64K
    /// 配成 128K），`build_chat_request` 的阈值判定不会压缩，必须强制。
    ///
    /// 默认 no-op（兼容只读/测试实现）；`ContextManagerImpl` 实现为走完整
    /// 4 级压缩管道 + 熔断/降级链（C-29）。
    ///
    /// # Errors
    /// 压缩失败或熔断触发时返回 `RuntimeError`。
    fn force_compress(&self) -> BoxFuture<'_, Result<(), RuntimeError>> {
        Box::pin(async { Ok(()) })
    }

    /// 主动压缩上下文（供 `/compact [focus]`、`MidTurn` 或 `ModelSwitch` 触发）。
    ///
    /// 默认降级为 `force_compress` 并返回前后 token 快照。
    ///
    /// # Errors
    /// 压缩失败或熔断触发时返回 `RuntimeError`。
    fn compact_with_focus(
        &self,
        _focus: Option<String>,
    ) -> BoxFuture<'_, Result<CompactionSummary, RuntimeError>> {
        Box::pin(async move {
            let before = self.token_count();
            self.force_compress().await?;
            let after = self.token_count();
            Ok(CompactionSummary {
                tokens_before: before,
                tokens_after: after,
                ..Default::default()
            })
        })
    }

    /// 按指定三轴触发阶段（`PreTurn` / `MidTurn` / `ModelSwitch` / `Manual`）执行压缩。
    ///
    /// 默认委托 [`Self::compact_with_focus`]，保证所有测试 mock 与自定义实现零破坏兼容。
    ///
    /// # Errors
    /// 压缩失败或熔断触发时返回 `RuntimeError`。
    fn compact_phase(
        &self,
        _phase: crate::context::CompactionPhase,
        focus: Option<String>,
    ) -> BoxFuture<'_, Result<CompactionSummary, RuntimeError>> {
        self.compact_with_focus(focus)
    }

    /// 查询上下文各部分 token 占比（供 `/context` 命令透明展示）。
    fn context_breakdown(&self, _tools: &ToolRegistry) -> BoxFuture<'_, ContextBreakdown> {
        let history_tokens = self.token_count();
        let message_count = self.message_count();
        Box::pin(async move {
            ContextBreakdown {
                history_tokens,
                message_count,
                ..Default::default()
            }
        })
    }

    /// 按 [`crate::config::ToolProfile`] 精确统计上下文各部分 token 占比（确保 `/context` 与实际下发工具集口径一致）。
    fn context_breakdown_for_profile(
        &self,
        tools: &ToolRegistry,
        _profile: crate::config::ToolProfile,
    ) -> BoxFuture<'_, ContextBreakdown> {
        self.context_breakdown(tools)
    }

    /// 按 [`crate::config::ToolProfile`] 与 `deferred_tools` 开关精确统计上下文各部分 token 占比。
    fn context_breakdown_for_request(
        &self,
        tools: &ToolRegistry,
        profile: crate::config::ToolProfile,
        _deferred_tools: bool,
    ) -> BoxFuture<'_, ContextBreakdown> {
        self.context_breakdown_for_profile(tools, profile)
    }

    /// 运行期切换模型后同步更新上下文窗口与输出预留（供 `/model` 与 `ModelSwitch` 使用）。
    fn set_context_window(&self, _context_window: usize, _max_output: Option<usize>) {}

    /// 返回最近一次 L2/L3 压缩覆盖到的最后一条原始消息 ID（供 Web UI 渲染压缩分割线）。
    ///
    /// 未发生过 L2/L3 压缩或已恢复为未压缩历史时返回 `None`。
    fn compacted_through_message_id(&self) -> Option<String> {
        None
    }

    /// 恢复持久化快照中记录的压缩分割线锚点 ID（跨重启/驱逐保留 Web UI 压缩分割线）。
    fn set_compacted_through_message_id(&self, _id: Option<String>) {}
}
