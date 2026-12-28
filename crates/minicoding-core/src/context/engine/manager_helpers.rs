//! `ContextManagerImpl` 缓存计数、构建器、Hook 派发与压缩审计辅助方法（自 `manager.rs` 拆分）。

use super::{
    Arc, AuditKind, AuditRecord, AuditSink, CircuitBreaker, CircuitBreakerConfig, CompressResult,
    ContextManagerImpl, DispatchConfig, HookEvent, HookInput, HookRegistry, LlmProvider, Message,
    Mutex, Ordering, RuntimeError, SummarizeConfig, TokenBudget, Tokenizer, Utf8PathBuf, metrics,
};

/// 增量提取 `active_files` 状态（避免每推理步全量重扫历史消息）。
#[derive(Default)]
pub(super) struct ActiveFilesScanState {
    scanned_len: usize,
    files: std::collections::VecDeque<String>,
    seen: std::collections::HashSet<String>,
}

impl ActiveFilesScanState {
    pub(super) fn reset(&mut self) {
        self.scanned_len = 0;
        self.files.clear();
        self.seen.clear();
    }

    /// 增量扫描新增消息并返回 `(最新优先路径列表, 指纹哈希)`；消息数缩水（压缩/restore）时自动重建。
    pub(super) fn update_and_snapshot(&mut self, messages: &[Message]) -> (Vec<String>, u64) {
        use std::hash::{Hash, Hasher};
        if messages.len() < self.scanned_len {
            self.reset();
        }
        for msg in &messages[self.scanned_len..] {
            extract_paths_from_message_incremental(msg, &mut self.seen, &mut self.files);
        }
        self.scanned_len = messages.len();
        let out: Vec<String> = self.files.iter().rev().cloned().collect();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        out.len().hash(&mut h);
        for p in &out {
            p.hash(&mut h);
        }
        (out, h.finish())
    }
}

fn extract_paths_from_message_incremental(
    msg: &Message,
    seen: &mut std::collections::HashSet<String>,
    out: &mut std::collections::VecDeque<String>,
) {
    for tc in &msg.tool_calls {
        extract_paths_from_tool_input(&tc.input, seen, out);
    }
    for block in &msg.content {
        if let minicoding_core::model::ContentBlock::ToolUse(tc) = block {
            extract_paths_from_tool_input(&tc.input, seen, out);
        }
    }
    if msg.role == minicoding_core::model::Role::User {
        for token in msg.text().split_whitespace() {
            if (token.contains('/') || token.contains('\\'))
                && token.contains('.')
                && token.len() <= 160
            {
                push_active_path(token, seen, out);
            }
        }
    }
}

fn extract_paths_from_tool_input(
    input: &serde_json::Value,
    seen: &mut std::collections::HashSet<String>,
    out: &mut std::collections::VecDeque<String>,
) {
    for key in ["path", "file"] {
        if let Some(p) = input.get(key).and_then(serde_json::Value::as_str) {
            push_active_path(p, seen, out);
        }
    }
    if let Some(arr) = input
        .get("focus_files")
        .and_then(serde_json::Value::as_array)
    {
        for item in arr.iter().filter_map(serde_json::Value::as_str) {
            push_active_path(item, seen, out);
        }
    }
}

fn push_active_path(
    raw: &str,
    seen: &mut std::collections::HashSet<String>,
    out: &mut std::collections::VecDeque<String>,
) {
    let norm = raw
        .trim()
        .trim_matches(|c| matches!(c, '`' | '"' | '\'' | ',' | ';' | '(' | ')'))
        .replace('\\', "/");
    let cleaned = norm.trim_start_matches("./");
    if !cleaned.is_empty()
        && !cleaned.starts_with('/')
        && !cleaned.contains("://")
        && !cleaned.contains("..")
        && (cleaned.contains('/') || cleaned.contains('.'))
        && seen.insert(cleaned.to_string())
    {
        if out.len() >= 64
            && let Some(oldest) = out.pop_front()
        {
            seen.remove(&oldest);
        }
        out.push_back(cleaned.to_string());
    }
}

/// 根据压缩结果计算压缩级别（0-3，用于 metrics 维度）。
///
/// 级别语义：`0`=无操作；`1`=L1 前缀观测遮罩；`2`=L2 连续前缀结构化交接；`3`=L3 按 token 硬截断。
pub(super) fn compress_level(result: &CompressResult) -> u8 {
    if result.truncated_count > 0 {
        3
    } else if result.summarized_count > 0 {
        2
    } else {
        u8::from(result.masked_count > 0 || result.clipped_count > 0)
    }
}

impl ContextManagerImpl {
    /// 缓存计算工具 Schema 列表的 token 数（同指纹命中 O(1)，避免每步全量 BPE 分词）。
    pub(super) fn count_tools_cached(
        &self,
        tool_schemas: &[minicoding_core::model::ToolSchema],
    ) -> usize {
        use std::hash::{Hash, Hasher};
        fn hash_json_value(v: &serde_json::Value, h: &mut impl Hasher) {
            std::mem::discriminant(v).hash(h);
            match v {
                serde_json::Value::Null => {}
                serde_json::Value::Bool(b) => b.hash(h),
                serde_json::Value::Number(n) => n.to_string().hash(h),
                serde_json::Value::String(s) => s.hash(h),
                serde_json::Value::Array(arr) => {
                    arr.len().hash(h);
                    for item in arr {
                        hash_json_value(item, h);
                    }
                }
                serde_json::Value::Object(map) => {
                    map.len().hash(h);
                    for (k, val) in map {
                        k.hash(h);
                        hash_json_value(val, h);
                    }
                }
            }
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        tool_schemas.len().hash(&mut hasher);
        for t in tool_schemas {
            t.name.hash(&mut hasher);
            t.description.len().hash(&mut hasher);
            t.description.hash(&mut hasher);
            hash_json_value(&t.input_schema, &mut hasher);
        }
        let fingerprint = hasher.finish();
        if let Some((cached_fp, cached_tokens)) = *self
            .tools_token_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            && cached_fp == fingerprint
        {
            return cached_tokens;
        }
        let tokens = tool_schemas
            .iter()
            .map(|t| {
                self.tokenizer.count(&t.name)
                    + self.tokenizer.count(&t.description)
                    + serde_json::to_string(&t.input_schema)
                        .map_or_default(|j| self.tokenizer.count(&j))
            })
            .sum::<usize>();
        *self
            .tools_token_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((fingerprint, tokens));
        tokens
    }

    /// 缓存计算 system prompt 的 token 数（按内容哈希命中，避免每步重复 BPE 编码）。
    pub(super) fn count_system_cached(&self, base_system: &str) -> usize {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        base_system.len().hash(&mut hasher);
        base_system.hash(&mut hasher);
        let fingerprint = hasher.finish();
        if let Some((cached_fp, cached_tokens)) = *self
            .system_token_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            && cached_fp == fingerprint
        {
            return cached_tokens;
        }
        let tokens = self.tokenizer.count(base_system);
        *self
            .system_token_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((fingerprint, tokens));
        tokens
    }

    /// 注入压缩审计 sink（未注入时不落 `AuditKind::Compress` 审计）。
    pub fn set_audit(&mut self, audit: Arc<dyn AuditSink>) {
        self.audit = Some(audit);
    }

    /// 压缩前最后一条消息的序号（`None` = 尚无消息）。
    pub(super) fn last_append_seq(&self) -> Option<u64> {
        let n = self.append_seq.load(Ordering::SeqCst);
        (n > 0).then_some(n)
    }

    /// 创建使用默认系统提示词的上下文管理器。
    #[must_use]
    pub fn with_default_system(
        tokenizer: Arc<dyn Tokenizer>,
        context_window: usize,
        provider: Option<Arc<dyn LlmProvider>>,
    ) -> Self {
        Self::new(
            "You are minicoding, a terminal AI coding assistant. Follow the user's instructions carefully.".into(),
            tokenizer,
            context_window,
            provider,
        )
    }

    /// 注入压缩熔断器配置。
    #[must_use]
    pub fn with_circuit_breaker_config(mut self, config: CircuitBreakerConfig) -> Self {
        self.circuit_breaker = Mutex::new(CircuitBreaker::with_config(config));
        self
    }

    /// 注入 L2 摘要配置。
    #[must_use]
    pub fn with_summarize_config(mut self, config: SummarizeConfig) -> Self {
        self.summarize_config = config;
        self
    }

    /// 链式设置压缩触发比例（clamp 到 `[0.1, 1.0]`）。
    #[must_use]
    pub fn with_budget_ratio(self, ratio: f64) -> Self {
        let mut guard = self
            .budget
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = guard.with_ratio(ratio);
        drop(guard);
        self
    }

    /// 原子读取当前上下文预算快照（不跨 await 持锁）。
    #[must_use]
    pub(super) fn current_budget(&self) -> TokenBudget {
        *self
            .budget
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 注入 Hook 注册表（PreCompact/PostCompact 事件接线）。
    #[must_use]
    pub fn with_hook_registry(mut self, registry: Option<Arc<dyn HookRegistry>>) -> Self {
        self.hook_registry = registry;
        self
    }

    /// 派发压缩生命周期 Hook。
    pub(super) async fn dispatch_compress_hook(&self, event: HookEvent, extras: serde_json::Value) {
        let Some(registry) = &self.hook_registry else {
            return;
        };
        let session = self
            .session_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let cwd = self
            .prompt_ctx_template
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map_or_else(
                || {
                    std::env::current_dir()
                        .ok()
                        .and_then(|p| Utf8PathBuf::from_path_buf(p).ok())
                        .unwrap_or_else(|| Utf8PathBuf::from("."))
                },
                |t| t.workdir.clone(),
            );
        let input = HookInput::new(event, session.unwrap_or_default(), 0, cwd);
        let input = HookInput { extras, ..input };
        let _ = registry.dispatch(input, DispatchConfig::default()).await;
    }

    /// 压缩成功审计：记录级别、压缩区间、掉 token 量。
    pub(super) async fn record_compress_audit(
        &self,
        result: &CompressResult,
        level: u8,
        tokens_before: usize,
        tokens_after: usize,
    ) {
        let Some(audit) = &self.audit else {
            return;
        };
        let detail = serde_json::json!({
            "level": level,
            "clipped_count": result.clipped_count,
            "summarized_count": result.summarized_count,
            "dropped_count": result.dropped_count,
            "truncated_count": result.truncated_count,
            "fallback_used": result.fallback_used,
            "dropped_range": result.dropped_range.map(|(from, to)| {
                serde_json::json!({ "from_seq": from, "to_seq": to })
            }),
            "dropped_tokens": result.dropped_tokens,
            "tokens_before": tokens_before,
            "tokens_after": tokens_after,
        })
        .to_string();
        let rec = AuditRecord {
            ts: time::OffsetDateTime::now_utc(),
            session: self
                .session_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
                .unwrap_or_default(),
            kind: AuditKind::Compress,
            tool: None,
            decision: None,
            detail,
        };
        if let Err(e) = audit.record(rec).await {
            tracing::warn!(error = %e, "compress audit record failed (best-effort)");
        }
    }

    /// 构建基础 system prompt（pipeline 启用时带指纹缓存动态构建，否则回退静态字段）。
    ///
    /// # Errors
    /// pipeline `build` 失败时返回 `RuntimeError::Prompt`。
    pub(super) async fn build_base_system_prompt(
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

    /// 压缩触发阈值（考虑低估收紧）。
    ///
    /// 正常情况下与 `budget.compact_threshold()` 一致；检测到持续低估（
    /// `ContextManager::calibrate` 累计 streak）时按低估强度提前触发压缩。
    #[must_use]
    pub(super) fn effective_compact_threshold(&self) -> usize {
        let streak = self.underestimate_streak.load(Ordering::SeqCst);
        let base = self.current_budget().compact_threshold();
        if streak == 0 {
            return base;
        }
        let tighten_pct = (streak / 3).min(4) * 10;
        base.saturating_mul(100 - tighten_pct) / 100
    }
}

/// 处理“压缩成功但 token 仍超阈值”分支（Thrash 检测）。
///
/// 返回 `Err(BudgetExceeded)` 表示 Thrash 熔断触发（中止本轮）；
/// 返回 `Ok(())` 表示未熔断（继续发送）。
pub(super) fn handle_oversize(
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
