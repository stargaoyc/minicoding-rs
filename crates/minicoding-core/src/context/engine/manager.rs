//! `ContextManagerImpl`：替代 `SimpleContextManager` 的完整实现（M3 ）。
//!
//! 持有消息列表、系统提示词、注入的 `Tokenizer`、`TokenBudget`、可选的
//! `LlmProvider`（供 L2 摘要使用）。在 `build_chat_request` 检查 token 是否超
//! 压缩阈值，超了则调 `compress`（4 级压缩管道 +熔断/降级链）。
//! `token_count` 用 `AtomicUsize` 缓存，`append` 增量更新、`restore`/`snapshot`
//! 全量重算。
//!
//! 详见 `docs/design.md` §3、`docs/modules.md` §2。

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use camino::Utf8PathBuf;
use minicoding_core::config::RuntimeConfig;
use minicoding_core::context::{
    CompactionSummary, ContextBreakdown, ContextManager, ContextSnapshot,
};
use minicoding_core::hooks::{DispatchConfig, HookEvent, HookInput, HookRegistry};
use minicoding_core::metrics;
use minicoding_core::model::{Message, RuntimeError};
use minicoding_core::otel::span_name;
use minicoding_core::prompt::{PromptContext, PromptPipeline};
use minicoding_core::provider::{BoxFuture, ChatRequest, GenerationParams, LlmProvider, Tokenizer};
use minicoding_core::storage::{AuditKind, AuditRecord, AuditSink};
use minicoding_core::tool::ToolRegistry;
use tokio::sync::Mutex;

use super::budget::TokenBudget;
use super::compress::{
    CircuitBreaker, CircuitBreakerConfig, CompactionPhase, CompressResult, PostCompactConfig,
    StateKeep, SummarizeConfig, compress_pipeline_with_options, extract_read_files,
    inject_post_compact,
};
use manager_helpers::{ActiveFilesScanState, compress_level};

///  低估检测常量——连续 3 次实际用量超本地估算 20% 触发压缩阈值收紧。
const UNDERESTIMATE_TRIGGER: usize = 3;
///  低估判定的整数百分比阈值（实际 ≥ 估算 × 120% 视为低估）。
const UNDERESTIMATE_RATIO_PCT: usize = 120;

/// 工作区切换时按需重载项目规则（`AGENTS.md`/`CLAUDE.md`）的依赖倒置回调类型。
pub type ProjectDocReloader =
    Arc<dyn Fn(&camino::Utf8Path) -> minicoding_core::prompt::ProjectDoc + Send + Sync>;

/// 完整上下文管理器（M3 ）。
///
/// 相比 M1 的 `SimpleContextManager`：注入 `Tokenizer` 做精确 token 计数、
/// 持有 `TokenBudget` 控制预算、`compress` 实现 4 级压缩管道+ 熔断
/// 状态机。`provider` 为 `None` 时跳过 L2 摘要（L1→L3→L4 仍按序执行）。
pub struct ContextManagerImpl {
    messages: tokio::sync::RwLock<Vec<Message>>,
    system_prompt: String,
    /// 可选 Prompt 管道（注入后 `build_chat_request` 动态构建 system prompt，
    /// 覆盖 `system_prompt` 静态字段；未注入时回退到 `system_prompt`）。
    ///
    /// 设计：`PromptPipeline` 与 `PromptContext` 定义在 `minicoding-core`，
    /// `ContextManagerImpl` 直接持有，无需引入 `extension-sdk` 依赖。
    /// 9 个内置 contributor 由 CLI 组装后注入（`minicoding-extension-sdk::builtin_contributors`）。
    pipeline: Option<Arc<PromptPipeline>>,
    /// `PromptContext` 模板（pipeline 启用时使用；支持 `set_workdir_hint` 动态更新）。
    prompt_ctx_template: std::sync::Mutex<Option<PromptContext>>,
    /// 可选项目规则重载回调（`switch_workdir` 时同步刷新新工作区的 `AGENTS.md`/`CLAUDE.md`）。
    project_doc_loader: Option<ProjectDocReloader>,
    tokenizer: Arc<dyn Tokenizer>,
    budget: std::sync::RwLock<TokenBudget>,
    provider: Option<Arc<dyn LlmProvider>>,
    count: AtomicUsize,
    token_cache: AtomicUsize,
    circuit_breaker: Mutex<CircuitBreaker>,
    underestimate_streak: AtomicUsize,
    append_seq: AtomicU64,
    audit: Option<Arc<dyn AuditSink>>,
    session_id: std::sync::Mutex<Option<String>>,
    summarize_config: SummarizeConfig,
    /// system prompt 与 tool schemas 的固定 token 开销缓存。
    fixed_overhead: AtomicUsize,
    /// 工具 Schema 列表 token 计数指纹缓存（避免每轮重复 JSON 序列化 + BPE 分词）。
    tools_token_cache: std::sync::Mutex<Option<(u64, usize)>>,
    /// 稳定 system prompt token 计数指纹缓存。
    system_token_cache: std::sync::Mutex<Option<(u64, usize)>>,
    /// 增量 `active_files` 扫描游标（O(Δ) 替代每步全量扫描历史消息）。
    active_files_scan: std::sync::Mutex<ActiveFilesScanState>,
    /// 动态 system prompt 构建产物缓存（同 `(gen, workdir, user_query, active_files, tools)` 命中直接复用 `Arc<str>`）。
    system_prompt_cache: std::sync::Mutex<Option<(u64, Arc<str>)>>,
    /// 动态 system prompt 缓存失效代际号（工作区切换/压缩/restore/记忆与规则变更时递增）。
    prompt_cache_gen: AtomicU64,
    /// 上一次执行 L1 软消息数微压缩时的消息计数（滞回间隔 ≥24 条，保护 Prompt Cache）。
    last_micro_compact_msg_count: AtomicUsize,
    hook_registry: Option<Arc<dyn HookRegistry>>,
}

impl ContextManagerImpl {
    /// 创建指定系统提示词、分词器、上下文窗口与可选 provider 的上下文管理器。
    ///
    /// `provider` 为 `Some` 时启用 L2 摘要压缩；为 `None` 时跳过 L2。
    #[must_use]
    pub fn new(
        system_prompt: String,
        tokenizer: Arc<dyn Tokenizer>,
        context_window: usize,
        provider: Option<Arc<dyn LlmProvider>>,
    ) -> Self {
        let mut budget = TokenBudget::new(context_window);
        if let Some(p) = &provider {
            budget = budget.with_reserved_output(p.capabilities().max_output);
        }
        Self {
            messages: tokio::sync::RwLock::new(Vec::new()),
            system_prompt,
            pipeline: None,
            prompt_ctx_template: std::sync::Mutex::new(None),
            project_doc_loader: None,
            tokenizer,
            budget: std::sync::RwLock::new(budget),
            provider,
            count: AtomicUsize::new(0),
            token_cache: AtomicUsize::new(0),
            circuit_breaker: Mutex::new(CircuitBreaker::new()),
            underestimate_streak: AtomicUsize::new(0),
            append_seq: AtomicU64::new(0),
            audit: None,
            session_id: std::sync::Mutex::new(None),
            summarize_config: SummarizeConfig::default(),
            fixed_overhead: AtomicUsize::new(0),
            tools_token_cache: std::sync::Mutex::new(None),
            system_token_cache: std::sync::Mutex::new(None),
            active_files_scan: std::sync::Mutex::new(ActiveFilesScanState::default()),
            system_prompt_cache: std::sync::Mutex::new(None),
            prompt_cache_gen: AtomicU64::new(0),
            last_micro_compact_msg_count: AtomicUsize::new(0),
            hook_registry: None,
        }
    }

    /// 链式注入 Prompt 管道与 context 模板（启用动态 system prompt 构建）。
    #[must_use]
    pub fn with_prompt_pipeline(
        mut self,
        pipeline: Arc<PromptPipeline>,
        prompt_ctx_template: PromptContext,
    ) -> Self {
        self.pipeline = Some(pipeline);
        self.prompt_ctx_template = std::sync::Mutex::new(Some(prompt_ctx_template));
        self
    }

    /// 注入工作区项目规则重载回调（`switch_workdir` 时同步加载新目录的 `AGENTS.md`/`CLAUDE.md`）。
    #[must_use]
    pub fn with_project_doc_loader(mut self, loader: ProjectDocReloader) -> Self {
        self.project_doc_loader = Some(loader);
        self
    }

    /// 构建基础 system prompt（pipeline 启用时带指纹缓存动态构建，否则回退静态字段）。
    ///
    /// # Errors
    /// pipeline `build` 失败时返回 `RuntimeError::Prompt`。
    async fn build_base_system_prompt(
        &self,
        enabled_tools: &[minicoding_core::model::ToolSchema],
        deferred_tools: &[String],
    ) -> Result<String, RuntimeError> {
        use std::hash::{Hash, Hasher};

        let Some(pipeline) = &self.pipeline else {
            return Ok(self.system_prompt.clone());
        };
        let workdir_opt = self
            .prompt_ctx_template
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|t| t.workdir.clone());
        let Some(workdir) = workdir_opt else {
            return Ok(self.system_prompt.clone());
        };

        // 增量更新 active_files（O(Δ)）并提取最新用户输入，同时计算 system prompt 缓存指纹。
        let (latest_user_id, latest_user_query, active_files, active_files_hash) = {
            let guard = self.messages.read().await;
            let (uid, query) = guard
                .iter()
                .rev()
                .find(|m| m.role == minicoding_core::model::Role::User)
                .map_or((None, None), |m| {
                    let t = m.text();
                    (Some(m.id.clone()), (!t.trim().is_empty()).then_some(t))
                });
            let (files, files_hash) = self
                .active_files_scan
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .update_and_snapshot(&guard);
            (uid, query, files, files_hash)
        };

        let cache_gen = self.prompt_cache_gen.load(Ordering::SeqCst);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        cache_gen.hash(&mut hasher);
        workdir.as_str().hash(&mut hasher);
        latest_user_id.hash(&mut hasher);
        latest_user_query.hash(&mut hasher);
        active_files_hash.hash(&mut hasher);
        enabled_tools.len().hash(&mut hasher);
        for t in enabled_tools {
            t.name.hash(&mut hasher);
            t.description.len().hash(&mut hasher);
        }
        deferred_tools.hash(&mut hasher);
        let fingerprint = hasher.finish();

        if let Some((cached_fp, cached_prompt)) = self
            .system_prompt_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            && *cached_fp == fingerprint
        {
            return Ok(cached_prompt.to_string());
        }

        let template_opt = self
            .prompt_ctx_template
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(mut ctx) = template_opt else {
            return Ok(self.system_prompt.clone());
        };
        ctx.enabled_tools = enabled_tools.to_vec();
        ctx.deferred_tools = deferred_tools.to_vec();
        ctx.user_query = latest_user_query;
        ctx.active_files = active_files;
        let built = pipeline.build(&ctx).await?;
        let shared: Arc<str> = Arc::from(built.text.as_str());
        *self
            .system_prompt_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((fingerprint, shared));
        Ok(built.text)
    }

    /// 压缩管道入口（含熔断/降级链）。
    ///
    /// 按 `docs/design.md` §3.3 实现 4 级压缩（裁剪→摘要→滚动→硬截断），并集成
    /// §3.6 熔断状态机与 §3.7 状态保留：
    ///
    /// 1. 快照跨压缩状态（`StateKeep`，§3.7）
    /// 2. 调 `compress_pipeline`（含 L2 降级链，§3.8）
    /// 3. 压缩成功且 token ≤ 阈值 → `record_success`
    /// 4. 压缩成功但 token 仍超阈值 → `record_oversize`；`is_thrashing` 时熔断
    /// 5. 压缩失败 → `record_failure`；`should_trip`/`should_force_end` 时熔断
    /// 6. 断言跨压缩状态未被篡改（debug 模式）
    ///
    /// # Errors
    /// - 熔断触发（`should_trip`/`should_force_end`/`is_thrashing`）→ `BudgetExceeded`
    /// - 压缩管道发生不可恢复错误 → 原始 `RuntimeError`
    #[tracing::instrument(
        skip(self),
        fields(
            otel.name = span_name::COMPRESS,
            compress.tokens_before = tracing::field::Empty,
            compress.tokens_after = tracing::field::Empty,
        )
    )]
    pub async fn compress(&self) -> Result<(), RuntimeError> {
        let _ = self
            .compress_with_options(CompactionPhase::PreTurn, None)
            .await?;
        Ok(())
    }

    /// 带触发阶段与可选聚焦指引的压缩入口（供 `/compact [focus]`、`MidTurn` 与 `ModelSwitch` 共用）。
    ///
    /// # Errors
    /// 熔断触发返回 `BudgetExceeded`；管道致命失败透传 `RuntimeError`。
    #[allow(clippy::too_many_lines)]
    #[tracing::instrument(
        skip(self, focus),
        fields(
            otel.name = span_name::COMPRESS,
            compress.phase = ?phase,
            compress.tokens_before = tracing::field::Empty,
            compress.tokens_after = tracing::field::Empty,
        )
    )]
    pub async fn compress_with_options(
        &self,
        phase: CompactionPhase,
        focus: Option<&str>,
    ) -> Result<CompactionSummary, RuntimeError> {
        let state_keep = StateKeep::snapshot(&self.system_prompt);
        let provider_ref = self.provider.as_deref();

        let tokens_estimate_before = self.token_count();
        self.dispatch_compress_hook(
            HookEvent::PreCompact,
            serde_json::json!({ "tokens_before": tokens_estimate_before }),
        )
        .await;

        let budget_now = self.current_budget();
        let threshold = self.effective_compact_threshold();
        let fixed_overhead = self.fixed_overhead.load(Ordering::SeqCst);
        let effective_threshold = threshold.saturating_sub(fixed_overhead);
        let effective_budget =
            if effective_threshold > 0 && effective_threshold < budget_now.compact_threshold() {
                TokenBudget {
                    context_window: effective_threshold,
                    reserved_output: 0,
                    safety_margin: 0,
                    ratio: 1.0,
                }
            } else {
                budget_now
            };

        let (outcome, new_tokens, tokens_before) = {
            let mut guard = self.messages.write().await;
            let tokens_before = self.tokenizer.count_messages(&guard);
            let anchor_seq = self.last_append_seq();
            let outcome = compress_pipeline_with_options(
                &mut guard,
                self.tokenizer.as_ref(),
                &effective_budget,
                provider_ref,
                anchor_seq,
                &self.summarize_config,
                phase,
                focus,
            )
            .await;
            let tokens = self.tokenizer.count_messages(&guard);
            self.token_cache.store(tokens, Ordering::SeqCst);
            self.count.store(guard.len(), Ordering::SeqCst);
            self.active_files_scan
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .reset();
            self.prompt_cache_gen.fetch_add(1, Ordering::SeqCst);
            (outcome, tokens, tokens_before)
        };

        let span = tracing::Span::current();
        span.record("compress.tokens_before", tokens_before);
        span.record("compress.tokens_after", new_tokens);

        metrics::record_context_tokens("before_compress", tokens_before as u64);
        metrics::record_context_tokens("after_compress", new_tokens as u64);

        if let Ok(result) = &outcome {
            let level = compress_level(result);
            self.record_compress_audit(result, level, tokens_before, new_tokens)
                .await;
            self.dispatch_compress_hook(
                HookEvent::PostCompact,
                serde_json::json!({
                    "tokens_before": tokens_before,
                    "tokens_after": new_tokens,
                }),
            )
            .await;
        }

        let mut breaker = self.circuit_breaker.lock().await;

        let summary = match outcome {
            Ok(result) => {
                let level = compress_level(&result);
                if effective_threshold > 0 && new_tokens > effective_threshold {
                    Self::handle_oversize(&mut breaker, level, new_tokens, effective_threshold)?;
                } else {
                    breaker.record_success();
                    metrics::record_compress(level, "ok");
                    metrics::set_circuit_breaker("compress", "normal");
                }
                CompactionSummary {
                    tokens_before,
                    tokens_after: new_tokens,
                    masked_count: result.masked_count.max(result.clipped_count),
                    summarized_count: result.summarized_count,
                    truncated_count: result.truncated_count,
                }
            }
            Err(e) => {
                breaker.record_failure();
                metrics::record_error("context");
                if breaker.should_force_end() {
                    tracing::warn!(
                        fail_count = breaker.fail_count(),
                        "压缩熔断：失败计数 ≥ 5，强制 TurnEnd"
                    );
                    metrics::record_compress(0, "err");
                    metrics::set_circuit_breaker("compress", "force_end");
                    return Err(RuntimeError::BudgetExceeded {
                        used: new_tokens.saturating_add(fixed_overhead),
                        budget: threshold,
                    });
                }
                if breaker.should_trip() {
                    tracing::warn!(
                        fail_count = breaker.fail_count(),
                        "压缩熔断：失败计数 ≥ 3，中止本轮"
                    );
                    metrics::record_compress(0, "err");
                    metrics::set_circuit_breaker("compress", "fused");
                    return Err(RuntimeError::BudgetExceeded {
                        used: new_tokens.saturating_add(fixed_overhead),
                        budget: threshold,
                    });
                }
                tracing::warn!(
                    fail_count = breaker.fail_count(),
                    "压缩失败但未达熔断阈值，传播错误"
                );
                metrics::record_compress(0, "err");
                return Err(e);
            }
        };

        state_keep.assert_unchanged(&self.system_prompt);
        Ok(summary)
    }

    /// 处理"压缩成功但 token 仍超阈值"分支（Thrash 检测）。
    ///
    /// 返回 `Err(BudgetExceeded)` 表示 Thrash 熔断触发（中止本轮）；
    /// 返回 `Ok(())` 表示未熔断（继续发送，调用方在外层完成 breaker 锁释放后继续）。
    fn handle_oversize(
        breaker: &mut CircuitBreaker,
        level: u8,
        new_tokens: usize,
        threshold: usize,
    ) -> Result<(), RuntimeError> {
        breaker.record_oversize();
        if breaker.is_thrashing() {
            tracing::warn!(
                fail_count = breaker.fail_count(),
                consecutive_oversize = breaker.consecutive_oversize(),
                "压缩熔断：Thrash 检测触发（连续超阈值），中止本轮"
            );
            metrics::record_compress(level, "err");
            metrics::set_circuit_breaker("compress", "fused");
            metrics::record_error("context");
            return Err(RuntimeError::BudgetExceeded {
                used: new_tokens,
                budget: threshold,
            });
        }
        tracing::warn!(
            tokens = new_tokens,
            threshold,
            consecutive_oversize = breaker.consecutive_oversize(),
            "压缩后仍超阈值（未 Thrash，继续发送）"
        );
        metrics::record_compress(level, "oversize");
        metrics::set_circuit_breaker("compress", "warning");
        Ok(())
    }

    ///  压缩触发阈值（考虑低估收紧）。
    ///
    /// 正常情况下与 `budget.compact_threshold()` 一致；检测到持续低估（
    /// [`ContextManager::calibrate`] 累计 streak）时按低估强度提前触发压缩——
    /// 低估方向越强触发越早，避免"压缩触发晚 → 真实 400 → `force_compress` →
    /// 熔断"静默降级路径。
    #[must_use]
    fn effective_compact_threshold(&self) -> usize {
        let streak = self.underestimate_streak.load(Ordering::SeqCst);
        let base = self.current_budget().compact_threshold();
        if streak == 0 {
            return base;
        }
        // 每连续低估 3 次收紧 10%，最多收紧 40%（低估严重时几乎每轮都收紧）。
        // 用整数百分比运算避免 f64 精度/截断告警。
        let tighten_pct = (streak / 3).min(4) * 10;
        base.saturating_mul(100 - tighten_pct) / 100
    }
}

impl fmt::Debug for ContextManagerImpl {
    // `Arc<dyn Tokenizer>` 不要求 `Debug`，且 `RwLock` 内消息无法在同步 fmt 中加锁，
    // 故手动实现：展示预算与计数快照，其余用 non_exhaustive。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContextManagerImpl")
            .field("system_prompt", &self.system_prompt)
            .field("budget", &self.current_budget())
            .field("message_count", &self.count.load(Ordering::SeqCst))
            .field("token_cache", &self.token_cache.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl ContextManager for ContextManagerImpl {
    fn set_session_hint(&self, id: &str) {
        *self
            .session_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id.to_string());
    }

    fn set_workdir_hint(&self, workdir: &camino::Utf8Path) {
        let reloaded_doc = self
            .project_doc_loader
            .as_ref()
            .map(|loader| loader(workdir));
        if let Some(template) = self
            .prompt_ctx_template
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
        {
            template.workdir = workdir.to_owned();
            if let Some(doc) = reloaded_doc {
                template.project_rules = doc;
            }
        }
        self.invalidate_system_prompt_cache();
    }

    fn set_workdir_hint_async(&self, workdir: camino::Utf8PathBuf) -> BoxFuture<'_, ()> {
        let loader = self.project_doc_loader.clone();
        Box::pin(async move {
            let reloaded_doc = if let Some(loader_fn) = loader {
                let wd_bg = workdir.clone();
                tokio::task::spawn_blocking(move || loader_fn(&wd_bg))
                    .await
                    .ok()
            } else {
                None
            };
            if let Some(template) = self
                .prompt_ctx_template
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_mut()
            {
                template.workdir = workdir;
                if let Some(doc) = reloaded_doc {
                    template.project_rules = doc;
                }
            }
            self.invalidate_system_prompt_cache();
        })
    }

    fn invalidate_system_prompt_cache(&self) {
        self.prompt_cache_gen.fetch_add(1, Ordering::SeqCst);
        *self
            .system_prompt_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// 校准：`actual` 反映刚发送请求的真实 prompt 规模，直接覆盖缓存
    /// （比增量估算可信）；指数平滑系数 0.5 抑制单次异常。
    ///
    /// 护栏：`actual == 0` 直接跳过——部分
    /// provider/解析缺失路径会产出零值 Usage，midpoint(current, 0) 会把
    /// 缓存直接砍半（低估 → 该压缩时不压缩 → 真实超窗）。另注意口径差：
    /// `actual` 含 system+tools 固定开销而缓存仅 messages，混入 midpoint 会
    /// 系统性高估基数（方向保守、浪费预算但安全），此处保留并文档化。
    fn calibrate(&self, actual_input_tokens: usize) {
        if actual_input_tokens == 0 {
            tracing::debug!("calibrate skipped: zero actual (provider usage missing)");
            return;
        }
        //   `actual`（provider 返回的完整请求用量）含 system +
        // tools schema 固定开销，而 `token_cache` 仅计 messages——直接混合
        // 会让校准值系统性高于消息量（工具多的会话固定开销数千 token），
        // 导致过早压缩（浪费预算）。校准前扣减本次请求的固定开销基线
        // （`fixed_overhead` 由 `build_chat_request` 触发判定时计算缓存）。
        let fixed = self.fixed_overhead.load(Ordering::SeqCst);
        let messages_actual = actual_input_tokens.saturating_sub(fixed);
        let current = self.token_cache.load(Ordering::SeqCst);
        let blended = usize::midpoint(current, messages_actual);
        self.token_cache.store(blended, Ordering::SeqCst);
        //  低估检测——provider 实际用量（扣固定开销后）持续高于本地
        // 估算（token_cache），说明分词器/估算系统性低估（压缩触发过晚 → 真实
        // 400 → force_compress → 熔断的静默降级路径）。连续
        // [`ContextManagerImpl::UNDERESTIMATE_TRIGGER`] 次超 20% 后，
        // `effective_compact_threshold` 按低估强度收紧触发阈值（提前压缩，而非
        // 等真实 400）。整数百分比比较避免浮点转换（CLIPPY pedantic）。
        if messages_actual > 0 && current > 0 {
            let ratio_pct = messages_actual.saturating_mul(100) / current;
            if ratio_pct > UNDERESTIMATE_RATIO_PCT {
                let streak = self.underestimate_streak.fetch_add(1, Ordering::SeqCst) + 1;
                if streak >= UNDERESTIMATE_TRIGGER {
                    tracing::warn!(
                        streak,
                        estimate = current,
                        actual = messages_actual,
                        "上下文 token 估算连续低估（>20%），已收紧压缩触发阈值（防真实 400 熔断）"
                    );
                }
            } else {
                self.underestimate_streak.store(0, Ordering::SeqCst);
            }
        }
        tracing::debug!(
            current,
            actual = actual_input_tokens,
            fixed_overhead = fixed,
            messages_actual,
            blended,
            "token cache calibrated"
        );
    }

    fn append(&self, msg: Message) -> BoxFuture<'_, ()> {
        // 增量计算新消息 token（含消息框架开销），append 后加到缓存。
        // `count_messages` 在末尾统一加
        // `TOKENS_REPLY_PRIMING`（3 token，单次消息列表开销），逐条 append
        // 调用时每消息多计 3 token——N 条后缓存虚高 3×(N-1)，系统性提前触发
        // 压缩（方向安全但浪费预算）且 `snapshot().token_count` 与 `token_count()`
        // 不一致。`count_messages(&[])` 返回独立 priming 量，delta 扣除该值。
        let delta = self.tokenizer.count_messages(std::slice::from_ref(&msg));
        let priming = self.tokenizer.count_messages(&[]);
        let delta_no_priming = delta.saturating_sub(priming);
        Box::pin(async move {
            // 先更新 token_cache 再 push 消息——
            // 此前 push 后 fetch_add 间存在锁外窗口：并发 compress 读 token_cache
            // 含新消息但未计入对应 token，预算系统性低估（超窗风险）。先更新
            // 缓存再 push 使 compress 看到的 cache ≥ 真实值（方向保守，提前触发
            // 压缩而非超窗）。
            //
            // 增量更新必须与 push 一起在写锁内
            // 原子完成—— 修复后 fetch_add 仍在锁外，compress 的全量重算
            // （`store` 覆盖缓存，见 compact/restore 路径）可插在 fetch_add 与
            // push 之间：cache 被覆盖为"不含新消息"的旧值 → push 后缓存比真实
            // 值少一条消息的 token（低估方向，可致超窗）。移入写锁后与 push
            // 串行，compress 的 store 不可能吞掉本消息的增量。
            let mut guard = self.messages.write().await;
            self.token_cache
                .fetch_add(delta_no_priming, Ordering::SeqCst);
            self.count.fetch_add(1, Ordering::SeqCst);
            guard.push(msg);
            // 消息序号锚点递增（压缩追溯区间推算基准）
            self.append_seq.fetch_add(1, Ordering::SeqCst);
        })
    }

    #[tracing::instrument(skip(self, tools, config), fields(otel.name = span_name::CONTEXT_BUILD))]
    fn build_chat_request(
        &self,
        tools: &ToolRegistry,
        config: &RuntimeConfig,
    ) -> BoxFuture<'_, Result<ChatRequest, RuntimeError>> {
        // 在 async 块外提取所需数据，避免 future 捕获 tools/config 引用
        // （其生命周期与 &self 独立，捕获会导致生命周期不匹配）。
        let tool_schemas = if config.tools.deferred_tools {
            tools.schemas_for_request(config.tools.profile, true)
        } else {
            tools.schemas_for_profile(config.tools.profile)
        };
        let deferred_names =
            tools.deferred_tool_names(config.tools.profile, config.tools.deferred_tools);
        let model = config.provider.model.clone();
        let compress_enabled = config.context.compress;
        let soft_compact_messages = config.context.soft_compact_messages;
        let post_compact_cfg = PostCompactConfig::default();
        Box::pin(async move {
            let threshold = self.effective_compact_threshold();
            let current_tokens = self.token_count();

            // Metrics：请求阶段 token 分布
            metrics::record_context_tokens("request", current_tokens as u64);

            // 阈值判定计入 **system prompt 与 tool schemas** 固定开销。
            let base_system = self
                .build_base_system_prompt(&tool_schemas, &deferred_names)
                .await?;
            let tools_fixed = self.count_tools_cached(&tool_schemas);
            let fixed_overhead = self.count_system_cached(&base_system) + tools_fixed;
            self.fixed_overhead.store(fixed_overhead, Ordering::SeqCst);
            let effective_tokens = current_tokens + fixed_overhead;

            let will_compress = compress_enabled && effective_tokens > threshold;
            let pre_compress_read_files = if will_compress {
                let guard = self.messages.read().await;
                let files = extract_read_files(&guard, post_compact_cfg.max_files);
                drop(guard);
                files
            } else {
                Vec::new()
            };
            let did_compress = if will_compress {
                // C-29：熔断状态机在 Runtime 层，压缩前检查是否已熔断。
                {
                    let breaker = self.circuit_breaker.lock().await;
                    if breaker.should_trip() || breaker.is_thrashing() {
                        tracing::warn!(
                            fail_count = breaker.fail_count(),
                            consecutive_oversize = breaker.consecutive_oversize(),
                            "压缩熔断已触发，拒绝 build_chat_request"
                        );
                        metrics::record_error("context");
                        metrics::record_compress(0, "skipped");
                        return Err(RuntimeError::BudgetExceeded {
                            used: current_tokens,
                            budget: threshold,
                        });
                    }
                } // 熔断器锁释放
                self.compress().await?;
                self.last_micro_compact_msg_count
                    .store(self.count.load(Ordering::SeqCst), Ordering::SeqCst);
                true
            } else {
                // 轻量级 L1 软消息数微压缩：防止多步短工具链（如 100+ 消息）在未达 token 硬阈值前
                // 持续全量重发旧工具输出触发上游 TPM/RPM 429 限流；带 24 条消息滞回间隔，保护 Prompt Cache。
                let msg_count = self.count.load(Ordering::SeqCst);
                let mut last_micro = self.last_micro_compact_msg_count.load(Ordering::SeqCst);
                if msg_count < last_micro {
                    self.last_micro_compact_msg_count
                        .store(msg_count, Ordering::SeqCst);
                    last_micro = msg_count;
                }
                if compress_enabled
                    && soft_compact_messages > 0
                    && msg_count >= soft_compact_messages
                    && msg_count.saturating_sub(last_micro) >= 24
                {
                    let mut guard = self.messages.write().await;
                    let tokens_before = self.tokenizer.count_messages(&guard);
                    let target = tokens_before.saturating_mul(65) / 100;
                    let mut micro_res = CompressResult::default();
                    let mask_cfg = super::compress::MaskConfig {
                        protect_tail_messages: 8,
                        min_mask_chars: 200,
                        ..super::compress::MaskConfig::default()
                    };
                    super::compress::mask_old_observations(
                        &mut guard,
                        &mask_cfg,
                        self.tokenizer.as_ref(),
                        target,
                        &mut micro_res,
                    );
                    if micro_res.masked_count > 0 || micro_res.clipped_count > 0 {
                        let tokens_after = self.tokenizer.count_messages(&guard);
                        self.token_cache.store(tokens_after, Ordering::SeqCst);
                        tracing::info!(
                            msg_count,
                            masked = micro_res.masked_count,
                            tokens_before,
                            tokens_after,
                            "soft message-count L1 micro-compaction folded old tool observations"
                        );
                    }
                    self.last_micro_compact_msg_count
                        .store(msg_count, Ordering::SeqCst);
                }
                false
            };

            // 基础 system prompt 已在上方提前构建——post-compact 注入
            // 在 base 之上叠加（无论 pipeline/static 都适用）。

            // C-09：post-compact 上下文恢复——压缩后重新注入最近读过的文件
            //（路径已在压缩前提取，见上方残留修复）
            let system = if did_compress {
                let read_files = pre_compress_read_files;
                if read_files.is_empty() {
                    base_system
                } else {
                    // 相对路径基于会话 workdir 解析而非进程
                    // cwd——server/sdk 多会话下两者可能不同；模板未注入时（测试路径）
                    // 退回进程 cwd 兜底。
                    let workdir = self
                        .prompt_ctx_template
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .as_ref()
                        .map_or_else(
                            || {
                                std::env::current_dir()
                                    .unwrap_or_else(|_| std::path::PathBuf::from("."))
                            },
                            |t| t.workdir.as_std_path().to_path_buf(),
                        );
                    // post_compact 注入预算必须服从**剩余窗口**——
                    // 此前独立用配置的 `post_compact_token_budget`（默认 50K token），
                    // 压缩"成功"判据（仅计 base_system+tools）漏计注入内容，
                    // 大文件重注入 + 小窗口模型下真实请求超窗且熔断检测不到。
                    // 现按 `threshold - (压缩后 messages + fixed_overhead)` 收缩
                    // token_budget（剩余窗口为 0 时跳过注入）。
                    let tokens_after_compress = self.token_count();
                    let remaining_window = threshold
                        .saturating_sub(tokens_after_compress.saturating_add(fixed_overhead));
                    let mut effective_cfg = post_compact_cfg.clone();
                    effective_cfg.token_budget = effective_cfg.token_budget.min(remaining_window);
                    if effective_cfg.token_budget == 0 {
                        tracing::debug!(remaining_window, "post-compact: 剩余窗口不足，跳过注入");
                        base_system
                    } else {
                        inject_post_compact(
                            &base_system,
                            &read_files,
                            &effective_cfg,
                            self.tokenizer.as_ref(),
                            &workdir,
                        )
                        .await
                    }
                }
            } else {
                base_system
            };

            let guard = self.messages.read().await;
            // ProviderConfig 暂无 temperature/max_output_tokens 字段，M1 置 None。
            // 会话 id 作为 prompt_cache_key（OpenAI 缓存路由），提升
            // 长会话 prompt cache 命中率；其他 provider 忽略该字段。
            let params = GenerationParams {
                model,
                temperature: None,
                top_p: None,
                max_output_tokens: None,
                stop: Vec::new(),
                seed: None,
                thinking_budget_tokens: None,
                cache_key: self
                    .session_id
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            };
            Ok(ChatRequest {
                system,
                messages: guard.clone(),
                tools: tool_schemas,
                params,
            })
        })
    }

    fn snapshot(&self) -> BoxFuture<'_, ContextSnapshot> {
        Box::pin(async move {
            // 先 clone 释放读锁，再精确计算 token，避免长持有锁阻塞写者。
            let messages = self.messages.read().await.clone();
            let token_count = self.tokenizer.count_messages(&messages);
            // 同步缓存，保持 token_count() 与快照一致。
            self.token_cache.store(token_count, Ordering::SeqCst);
            ContextSnapshot {
                messages,
                token_count,
            }
        })
    }

    fn restore(&self, snap: ContextSnapshot) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            // 全量重算 token 与计数（await 前完成同步借用，避免跨 await 持有 snap 借用）。
            let new_count = snap.messages.len();
            let new_tokens = self.tokenizer.count_messages(&snap.messages);
            let mut guard = self.messages.write().await;
            *guard = snap.messages;
            self.count.store(new_count, Ordering::SeqCst);
            self.token_cache.store(new_tokens, Ordering::SeqCst);
            self.last_micro_compact_msg_count
                .store(new_count, Ordering::SeqCst);
            // 重置消息序号锚点——`/clear` 走
            // restore（空快照）后 append_seq 若继续递增，压缩追溯区间（按
            // append_seq 推算）产生天文序号，审计日志的 CompressedRange 与
            // 事件流 seq 失准。锚点与消息数对齐（0-based：下一条 append 得 0）。
            self.append_seq.store(0, Ordering::SeqCst);
            self.active_files_scan
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .reset();
            self.invalidate_system_prompt_cache();
        })
    }

    fn token_count(&self) -> usize {
        self.token_cache.load(Ordering::SeqCst)
    }

    fn message_count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }

    fn force_compress(&self) -> BoxFuture<'_, Result<(), RuntimeError>> {
        Box::pin(async move { self.compress().await })
    }

    fn compact_with_focus(
        &self,
        focus: Option<String>,
    ) -> BoxFuture<'_, Result<CompactionSummary, RuntimeError>> {
        Box::pin(async move {
            self.compress_with_options(CompactionPhase::Manual, focus.as_deref())
                .await
        })
    }

    fn compact_phase(
        &self,
        phase: CompactionPhase,
        focus: Option<String>,
    ) -> BoxFuture<'_, Result<CompactionSummary, RuntimeError>> {
        Box::pin(async move { self.compress_with_options(phase, focus.as_deref()).await })
    }

    fn context_breakdown(&self, tools: &ToolRegistry) -> BoxFuture<'_, ContextBreakdown> {
        self.context_breakdown_for_profile(tools, minicoding_core::config::ToolProfile::Full)
    }

    fn context_breakdown_for_profile(
        &self,
        tools: &ToolRegistry,
        profile: minicoding_core::config::ToolProfile,
    ) -> BoxFuture<'_, ContextBreakdown> {
        self.context_breakdown_for_request(tools, profile, true)
    }

    fn context_breakdown_for_request(
        &self,
        tools: &ToolRegistry,
        profile: minicoding_core::config::ToolProfile,
        deferred_tools: bool,
    ) -> BoxFuture<'_, ContextBreakdown> {
        let tool_schemas = tools.schemas_for_request(profile, deferred_tools);
        let deferred_names = tools.deferred_tool_names(profile, deferred_tools);
        Box::pin(async move {
            let base_system = self
                .build_base_system_prompt(&tool_schemas, &deferred_names)
                .await
                .unwrap_or_else(|_| self.system_prompt.clone());
            let system_tokens = self.count_system_cached(&base_system);
            let tools_tokens = self.count_tools_cached(&tool_schemas);
            let history_tokens = self.token_count();
            let message_count = self.message_count();
            let budget_now = self.current_budget();
            ContextBreakdown {
                context_window: budget_now.context_window,
                high_watermark: self.effective_compact_threshold(),
                low_watermark: budget_now.target_threshold(),
                system_tokens,
                tools_tokens,
                history_tokens,
                message_count,
            }
        })
    }

    fn set_context_window(&self, context_window: usize, max_output: Option<usize>) {
        if context_window == 0 {
            return;
        }
        let mut guard = self
            .budget
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.context_window = context_window;
        if let Some(out) = max_output {
            guard.reserved_output = out.min(context_window / 2);
        }
    }
}

#[path = "manager_helpers.rs"]
mod manager_helpers;

#[cfg(test)]
#[path = "manager_tests.rs"]
mod tests;
