//! `ContextManagerImpl` 缓存计数、构建器、Hook 派发与压缩审计辅助方法（自 `manager.rs` 拆分）。

use super::{
    Arc, AuditKind, AuditRecord, AuditSink, CircuitBreaker, CircuitBreakerConfig, CompressResult,
    ContextManagerImpl, DispatchConfig, HookEvent, HookInput, HookRegistry, LlmProvider, Mutex,
    Ordering, SummarizeConfig, TokenBudget, Tokenizer, Utf8PathBuf,
};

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
}
