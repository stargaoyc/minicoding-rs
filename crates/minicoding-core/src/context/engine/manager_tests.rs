#![allow(clippy::pedantic)]
use super::super::budget::TokenBudget;
use super::*;
use camino::Utf8PathBuf;
use minicoding_core::config::RuntimeConfig;
use minicoding_core::context::{ContextManager, ContextSnapshot};
use minicoding_core::hooks::{DispatchResult, Hook};
use minicoding_core::model::{
    Message, PromptError, RuntimeError, SideEffect, ToolError, ToolResult, ToolSchema,
};
use minicoding_core::prompt::{
    PromptContext, PromptContributor, PromptPipeline, PromptSection, PromptSectionOrder,
};
use minicoding_core::provider::Tokenizer;
use minicoding_core::tool::{Tool, ToolContext, ToolRegistry};
use std::sync::{Arc, Mutex};

struct TenTokensTokenizer;

impl Tokenizer for TenTokensTokenizer {
    fn count(&self, text: &str) -> usize {
        text.chars().count().max(10)
    }
    fn count_messages(&self, msgs: &[Message]) -> usize {
        msgs.len() * 10
    }
    fn id(&self) -> &'static str {
        "ten-tokens-test"
    }
}

struct CharTokenizer;

impl Tokenizer for CharTokenizer {
    fn count(&self, text: &str) -> usize {
        text.chars().count()
    }
    fn count_messages(&self, msgs: &[Message]) -> usize {
        msgs.iter().map(|m| m.text().chars().count()).sum()
    }
    fn id(&self) -> &'static str {
        "char-test"
    }
}

struct MockTool {
    schema: ToolSchema,
}

impl MockTool {
    fn new(name: &str, description: &str) -> Self {
        Self {
            schema: ToolSchema {
                name: name.to_string(),
                description: description.to_string(),
                input_schema: serde_json::json!({"type": "object", "properties": {}}),
            },
        }
    }
}

impl Tool for MockTool {
    fn name(&self) -> &str {
        &self.schema.name
    }
    fn schema(&self) -> &ToolSchema {
        &self.schema
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::None
    }
    fn execute(
        &self,
        _input: serde_json::Value,
        _ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        Box::pin(async { Err(ToolError::NotFound("mock tool".into())) })
    }
}

#[test]
fn new_creates_empty_manager() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(TenTokensTokenizer);
    let mgr = ContextManagerImpl::new("system prompt".into(), tokenizer, 10_000, None);
    assert_eq!(mgr.message_count(), 0);
    assert_eq!(mgr.token_count(), 0);
}

#[test]
fn with_default_system_creates_empty_manager() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(TenTokensTokenizer);
    let mgr = ContextManagerImpl::with_default_system(tokenizer, 10_000, None);
    assert_eq!(mgr.message_count(), 0);
    assert_eq!(mgr.token_count(), 0);
}

#[tokio::test]
async fn append_single_message_increments_counts() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(TenTokensTokenizer);
    let mgr = ContextManagerImpl::new("sys".into(), tokenizer, 10_000, None);
    mgr.append(Message::user_text("hello")).await;
    assert_eq!(mgr.message_count(), 1);
    assert_eq!(mgr.token_count(), 10);
}

#[tokio::test]
async fn append_multiple_messages_accumulates_counts() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(TenTokensTokenizer);
    let mgr = ContextManagerImpl::new("sys".into(), tokenizer, 10_000, None);
    for i in 0..5u32 {
        mgr.append(Message::user_text(format!("msg {i}"))).await;
    }
    assert_eq!(mgr.message_count(), 5);
    assert_eq!(mgr.token_count(), 50);
}

#[tokio::test]
async fn snapshot_returns_messages_and_token_count() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(TenTokensTokenizer);
    let mgr = ContextManagerImpl::new("sys".into(), tokenizer, 10_000, None);
    mgr.append(Message::user_text("first")).await;
    mgr.append(Message::user_text("second")).await;
    let snap = mgr.snapshot().await;
    assert_eq!(snap.messages.len(), 2);
    assert_eq!(snap.token_count, 20);
    assert_eq!(snap.messages[0].text(), "first");
    assert_eq!(snap.messages[1].text(), "second");
}

#[tokio::test]
async fn restore_resets_to_snapshot_state() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(TenTokensTokenizer);
    let mgr = ContextManagerImpl::new("sys".into(), tokenizer, 10_000, None);
    for i in 0..3u32 {
        mgr.append(Message::user_text(format!("msg {i}"))).await;
    }
    let snap = mgr.snapshot().await;
    mgr.append(Message::user_text("extra1")).await;
    mgr.append(Message::user_text("extra2")).await;
    assert_eq!(mgr.message_count(), 5);
    mgr.restore(snap).await;
    assert_eq!(mgr.message_count(), 3);
    assert_eq!(mgr.token_count(), 30);
}

#[tokio::test]
async fn build_chat_request_returns_system_and_tools() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(TenTokensTokenizer);
    let mgr = ContextManagerImpl::new("test system prompt".into(), tokenizer, 10_000, None);
    mgr.append(Message::user_text("hello")).await;

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(MockTool::new("mock_tool", "a mock tool")));

    let config = RuntimeConfig::default();
    let req = mgr
        .build_chat_request(&tools, &config)
        .await
        .expect("build_chat_request 应成功");
    assert_eq!(req.system, "test system prompt");
    assert_eq!(req.messages.len(), 1);
    assert_eq!(req.tools.len(), 1);
    assert_eq!(req.tools[0].name, "mock_tool");
}

#[tokio::test]
async fn build_chat_request_triggers_compression_when_over_threshold() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(CharTokenizer);
    let mgr = ContextManagerImpl::new("sys".into(), tokenizer, 6_000, None);
    for _ in 0..100 {
        mgr.append(Message::user_text("0123456789")).await;
    }
    let threshold = TokenBudget::new(6_000).compact_threshold();
    assert!(
        mgr.token_count() > threshold,
        "压缩前应超阈值: {} > {}",
        mgr.token_count(),
        threshold
    );

    let tools = ToolRegistry::new();
    let config = RuntimeConfig::default();
    let req = mgr
        .build_chat_request(&tools, &config)
        .await
        .expect("压缩后 build_chat_request 应成功");
    assert!(
        req.messages.len() < 100,
        "压缩后消息数应减少: {}",
        req.messages.len()
    );
    assert!(
        mgr.token_count() <= threshold,
        "压缩后应降至阈值下: {}",
        mgr.token_count()
    );
}

#[tokio::test]
async fn compress_without_provider_runs_degradation_chain() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(CharTokenizer);
    let mgr = ContextManagerImpl::new("sys".into(), tokenizer, 6_000, None);
    for _ in 0..100 {
        mgr.append(Message::user_text("0123456789")).await;
    }
    let tokens_before = mgr.token_count();
    let threshold = TokenBudget::new(6_000).compact_threshold();
    assert!(tokens_before > threshold);

    mgr.compress()
        .await
        .expect("无 provider 时 compress 应成功");

    assert!(
        mgr.message_count() < 100,
        "L3 截断后消息数应减少: {}",
        mgr.message_count()
    );
    assert!(
        mgr.token_count() <= threshold,
        "L3 截断后应降至阈值下: {} <= {threshold}",
        mgr.token_count()
    );
    assert!(
        mgr.token_count() < tokens_before,
        "压缩后 token 应减少: before={tokens_before}, after={}",
        mgr.token_count()
    );
}

#[tokio::test]
async fn compress_reduces_token_count() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(CharTokenizer);
    let mgr = ContextManagerImpl::new("sys".into(), tokenizer, 6_000, None);
    for _ in 0..50 {
        mgr.append(Message::user_text("012345678901234567890123456789"))
            .await;
    }
    let tokens_before = mgr.token_count();
    assert!(tokens_before > TokenBudget::new(6_000).compact_threshold());

    mgr.compress().await.expect("compress 应成功");

    let tokens_after = mgr.token_count();
    assert!(
        tokens_after < tokens_before,
        "压缩后 token 应减少: before={tokens_before}, after={tokens_after}"
    );
}

struct StaticContributor {
    content: &'static str,
}

impl PromptContributor for StaticContributor {
    fn name(&self) -> &'static str {
        "test-identity"
    }
    fn order(&self) -> PromptSectionOrder {
        PromptSectionOrder::Identity
    }
    fn cacheable(&self) -> bool {
        true
    }
    fn build(&self, _ctx: &PromptContext) -> BoxFuture<'_, Result<PromptSection, PromptError>> {
        let content = self.content;
        Box::pin(async move {
            Ok(PromptSection {
                contributor_name: "test-identity".into(),
                content: content.into(),
                order: PromptSectionOrder::Identity,
                cacheable: true,
                boundary: None,
            })
        })
    }
}

#[tokio::test]
async fn with_prompt_pipeline_overrides_static_system() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(CharTokenizer);
    let mut pipeline = PromptPipeline::new();
    pipeline.register(Arc::new(StaticContributor {
        content: "dynamic system prompt from pipeline",
    }));
    let ctx = PromptContext::new("session-1".to_string(), Utf8PathBuf::from("/tmp"));
    let mgr = ContextManagerImpl::new("static fallback".into(), tokenizer, 10_000, None)
        .with_prompt_pipeline(Arc::new(pipeline), ctx);

    mgr.append(Message::user_text("hello")).await;
    let tools = ToolRegistry::new();
    let config = RuntimeConfig::default();
    let req = mgr
        .build_chat_request(&tools, &config)
        .await
        .expect("build_chat_request 应成功");
    assert!(
        req.system.contains("dynamic system prompt from pipeline"),
        "system 应来自 pipeline: {}",
        req.system
    );
    assert!(
        !req.system.contains("static fallback"),
        "不应回退到静态 system_prompt: {}",
        req.system
    );
}

#[tokio::test]
async fn compress_records_compress_audit() {
    use minicoding_core::provider::BoxFuture;
    use minicoding_core::storage::{AuditKind, AuditRecord, AuditSink, StorageError};

    #[derive(Default)]
    struct InMemoryAudit(std::sync::Mutex<Vec<AuditRecord>>);
    impl AuditSink for InMemoryAudit {
        fn record(&self, rec: AuditRecord) -> BoxFuture<'_, Result<(), StorageError>> {
            self.0.lock().expect("poisoned").push(rec);
            Box::pin(async move { Ok(()) })
        }
    }

    let tokenizer: Arc<dyn Tokenizer> = Arc::new(CharTokenizer);
    let audit = Arc::new(InMemoryAudit::default());
    let mut mgr = ContextManagerImpl::new("sys".into(), tokenizer, 6_000, None);
    mgr.set_audit(audit.clone());
    mgr.set_session_hint("sess-compress-1");
    for _ in 0..30 {
        mgr.append(Message::user_text("x".repeat(200))).await;
    }
    assert!(mgr.token_count() > TokenBudget::new(6_000).compact_threshold());

    mgr.compress().await.expect("compress 应成功");

    let records = audit.0.lock().expect("poisoned").clone();
    assert_eq!(records.len(), 1, "应落一条 Compress 审计");
    let rec = &records[0];
    assert!(matches!(rec.kind, AuditKind::Compress));
    assert_eq!(rec.session, "sess-compress-1");
    let detail: serde_json::Value = serde_json::from_str(&rec.detail).expect("detail 应为 JSON");
    assert!(
        detail["level"].as_u64().unwrap_or(0) > 0,
        "应记录压缩级别: {detail}"
    );
    assert!(
        detail["dropped_range"]["from_seq"].as_u64().is_some(),
        "应记录丢弃区间: {detail}"
    );
    assert!(
        detail["dropped_tokens"].as_u64().unwrap_or(0) > 0,
        "应记录掉 token 量: {detail}"
    );
    assert!(
        detail["tokens_before"].as_u64().unwrap_or(0)
            > detail["tokens_after"].as_u64().unwrap_or(0)
    );
}

#[tokio::test]
async fn compress_throws_budget_exceeded_on_thrash() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(CharTokenizer);
    let mgr = ContextManagerImpl::new("sys".into(), tokenizer, 6_000, None);
    mgr.append(Message::system_text("x".repeat(1_000))).await;
    let threshold = TokenBudget::new(6_000).compact_threshold();
    assert!(
        mgr.token_count() > threshold,
        "压缩前应超阈值: {} > {}",
        mgr.token_count(),
        threshold
    );

    mgr.compress().await.expect("第一次 compress 不应熔断");

    let res = mgr.compress().await;
    assert!(
        matches!(res, Err(RuntimeError::BudgetExceeded { .. })),
        "第二次 compress 应触发 thrash 熔断: {res:?}"
    );
}

#[tokio::test]
async fn build_chat_request_rejects_when_thrashing() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(CharTokenizer);
    let mgr = ContextManagerImpl::new("sys".into(), tokenizer, 6_000, None);
    mgr.append(Message::system_text("x".repeat(1_000))).await;

    let _ = mgr.compress().await;
    let _ = mgr.compress().await;

    let tools = ToolRegistry::new();
    let config = RuntimeConfig::default();
    let res = mgr.build_chat_request(&tools, &config).await;
    assert!(
        matches!(res, Err(RuntimeError::BudgetExceeded { .. })),
        "thrash 后 build_chat_request 应返回 BudgetExceeded"
    );
}

#[tokio::test]
async fn restore_empty_snapshot_clears_messages() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(TenTokensTokenizer);
    let mgr = ContextManagerImpl::new("sys".into(), tokenizer, 10_000, None);
    for i in 0..5u32 {
        mgr.append(Message::user_text(format!("msg {i}"))).await;
    }
    assert_eq!(mgr.message_count(), 5);
    assert_eq!(mgr.token_count(), 50);

    let empty_snap = ContextSnapshot::default();
    mgr.restore(empty_snap).await;
    assert_eq!(mgr.message_count(), 0);
    assert_eq!(mgr.token_count(), 0);
}

#[tokio::test]
async fn snapshot_updates_token_cache() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(TenTokensTokenizer);
    let mgr = ContextManagerImpl::new("sys".into(), tokenizer, 10_000, None);
    mgr.append(Message::user_text("hello")).await;
    mgr.append(Message::user_text("world")).await;
    assert_eq!(mgr.token_count(), 20);

    let snap = mgr.snapshot().await;
    assert_eq!(snap.token_count, 20);
    assert_eq!(mgr.token_count(), 20);
}

#[tokio::test]
async fn build_chat_request_skips_compression_when_disabled() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(CharTokenizer);
    let mgr = ContextManagerImpl::new("sys".into(), tokenizer, 6_000, None);
    for _ in 0..100 {
        mgr.append(Message::user_text("0123456789")).await;
    }
    let tokens_before = mgr.token_count();
    let threshold = TokenBudget::new(6_000).compact_threshold();
    assert!(tokens_before > threshold);

    let tools = ToolRegistry::new();
    let mut config = RuntimeConfig::default();
    config.context.compress = false;
    let req = mgr
        .build_chat_request(&tools, &config)
        .await
        .expect("compress=false 时应成功");
    assert_eq!(req.messages.len(), 100, "compress=false 时不应裁剪消息");
    assert_eq!(
        mgr.token_count(),
        tokens_before,
        "compress=false 时 token 不应变化"
    );
}

#[tokio::test]
async fn build_chat_request_returns_multiple_tools() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(TenTokensTokenizer);
    let mgr = ContextManagerImpl::new("sys".into(), tokenizer, 10_000, None);
    mgr.append(Message::user_text("hi")).await;

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(MockTool::new("tool_a", "first tool")));
    tools.register(Arc::new(MockTool::new("tool_b", "second tool")));
    tools.register(Arc::new(MockTool::new("tool_c", "third tool")));

    let config = RuntimeConfig::default();
    let req = mgr
        .build_chat_request(&tools, &config)
        .await
        .expect("build_chat_request 应成功");
    assert_eq!(req.tools.len(), 3);
    let names: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
    assert!(names.contains(&"tool_a"));
    assert!(names.contains(&"tool_b"));
    assert!(names.contains(&"tool_c"));
}

#[test]
fn debug_format_shows_budget_and_counts() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(TenTokensTokenizer);
    let mgr = ContextManagerImpl::new("my system".into(), tokenizer, 10_000, None);
    let debug_str = format!("{mgr:?}");
    assert!(debug_str.contains("ContextManagerImpl"));
    assert!(debug_str.contains("my system"));
    assert!(debug_str.contains("message_count: 0"));
    assert!(debug_str.contains("token_cache: 0"));
}

#[tokio::test]
async fn append_restore_append_maintains_correct_counts() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(TenTokensTokenizer);
    let mgr = ContextManagerImpl::new("sys".into(), tokenizer, 10_000, None);
    mgr.append(Message::user_text("first")).await;
    mgr.append(Message::user_text("second")).await;
    let snap = mgr.snapshot().await;

    mgr.append(Message::user_text("third")).await;
    mgr.append(Message::user_text("fourth")).await;
    assert_eq!(mgr.message_count(), 4);
    assert_eq!(mgr.token_count(), 40);

    mgr.restore(snap).await;
    assert_eq!(mgr.message_count(), 2);
    assert_eq!(mgr.token_count(), 20);

    mgr.append(Message::user_text("fifth")).await;
    assert_eq!(mgr.message_count(), 3);
    assert_eq!(mgr.token_count(), 30);
}

#[derive(Default)]
struct RecordingRegistry {
    events: Mutex<Vec<HookEvent>>,
}

impl HookRegistry for RecordingRegistry {
    fn register(&self, _hook: Arc<dyn Hook>) {}
    fn for_event(&self, _event: HookEvent) -> Vec<Arc<dyn Hook>> {
        Vec::new()
    }
    fn count(&self) -> usize {
        0
    }
    fn dispatch(&self, input: HookInput, _config: DispatchConfig) -> BoxFuture<'_, DispatchResult> {
        self.events.lock().expect("lock").push(input.event);
        Box::pin(async move { DispatchResult::default() })
    }
}

#[tokio::test]
async fn compress_dispatches_pre_and_post_compact_hooks() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(CharTokenizer);
    let registry = Arc::new(RecordingRegistry::default());
    let mgr = ContextManagerImpl::new("sys".into(), tokenizer, 6_000, None)
        .with_hook_registry(Some(registry.clone() as Arc<dyn HookRegistry>));
    mgr.set_session_hint("sess-hook-1");
    for _ in 0..30 {
        mgr.append(Message::user_text("x".repeat(200))).await;
    }
    assert!(mgr.token_count() > TokenBudget::new(6_000).compact_threshold());

    mgr.compress().await.expect("compress 应成功");

    let events = registry.events.lock().expect("lock").clone();
    assert!(
        events.iter().any(|e| matches!(e, HookEvent::PreCompact)),
        "应派发 PreCompact: {events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(e, HookEvent::PostCompact)),
        "应派发 PostCompact: {events:?}"
    );
    let pre_idx = events
        .iter()
        .position(|e| matches!(e, HookEvent::PreCompact))
        .expect("PreCompact 存在");
    let post_idx = events
        .iter()
        .position(|e| matches!(e, HookEvent::PostCompact))
        .expect("PostCompact 存在");
    assert!(
        pre_idx < post_idx,
        "PreCompact 必须先于 PostCompact: {events:?}"
    );
}

#[tokio::test]
async fn compress_without_registry_no_hook_dispatch() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(CharTokenizer);
    let mgr = ContextManagerImpl::new("sys".into(), tokenizer, 6_000, None);
    for _ in 0..30 {
        mgr.append(Message::user_text("x".repeat(200))).await;
    }
    mgr.compress().await.expect("compress 应成功");
}

#[test]
fn calibrate_tracks_underestimate_streak() {
    let tokenizer: Arc<dyn Tokenizer> = Arc::new(CharTokenizer);
    let mgr = ContextManagerImpl::new("sys".into(), tokenizer, 128_000, None);
    mgr.token_cache.store(1_000, Ordering::SeqCst);
    mgr.calibrate(10_000);
    assert_eq!(mgr.underestimate_streak.load(Ordering::SeqCst), 1);
    mgr.calibrate(10_000);
    assert_eq!(mgr.underestimate_streak.load(Ordering::SeqCst), 2);
    mgr.calibrate(10_000);
    assert_eq!(mgr.underestimate_streak.load(Ordering::SeqCst), 3);
    let base = TokenBudget::new(128_000).compact_threshold();
    let eff = mgr.effective_compact_threshold();
    assert!(
        eff < base,
        "低估 streak 后阈值应收紧: eff={eff} base={base}"
    );
    mgr.token_cache.store(10_000, Ordering::SeqCst);
    mgr.calibrate(11_000);
    assert_eq!(
        mgr.underestimate_streak.load(Ordering::SeqCst),
        0,
        "正常用量应重置低估 streak"
    );
}
