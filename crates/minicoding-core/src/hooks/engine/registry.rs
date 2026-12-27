//! `HookRegistryImpl`：实现 `core::hooks::HookRegistry`。
//!
//! 按 `HookEvent` 索引 Hook，提供 `register`/`for_event`/`count`。`dispatch` 用
//! core trait 的默认实现（串行聚合 + L0 优先 + `on_hook_error`，见
//! `core::hooks::trait_def::HookRegistry::dispatch`）。
//!
//! 线程安全：`register` 用 `std::sync::Mutex<Vec<...>>` 保护（注册阶段短锁，
//! `for_event` 返回克隆的 `Vec`，`dispatch` 不持锁）。`Arc<dyn Hook>` 本身 `Send+Sync`。
//!
//! 详见 `docs/hooks.md` §5、`docs/modules.md` §5。

use minicoding_core::hooks::{
    DispatchConfig, DispatchResult, Hook, HookDecision, HookError, HookEvent, HookInput,
    HookRegistry,
};
use minicoding_core::metrics;
use minicoding_core::provider::BoxFuture;
use tracing::Instrument;

use super::dispatch::{HookErrorAction, merge_decision, run_hook_once};
use std::sync::{Arc, Mutex};

/// `HookRegistry` 的默认实现（线程安全）。
///
/// `Runtime` 持有 `Arc<HookRegistryImpl>`（或 `Arc<dyn HookRegistry>`）。
/// `dispatch` 由 core trait 默认实现提供，串行聚合所有匹配 Hook。
///
/// 可选注入 `AuditSink`——Hook 协议违规
/// （ExitCode/Timeout/JSON 解析失败等 `HookError`）落 `audit.log`（AGENTS.md
/// §5.5 承诺）。未注入时为 `None`（兼容既有调用方与测试，不记审计）。
#[derive(Default)]
pub struct HookRegistryImpl {
    /// 全部已注册 Hook（按注册顺序）。`for_event` 时按 matcher 过滤。
    hooks: Mutex<Vec<Arc<dyn Hook>>>,
    /// Hook 错误审计 sink（可选）。
    audit: Option<Arc<dyn minicoding_core::storage::AuditSink>>,
}

impl HookRegistryImpl {
    /// 创建空注册表。
    #[must_use]
    pub fn new() -> Self {
        Self {
            hooks: Mutex::new(Vec::new()),
            audit: None,
        }
    }

    /// 创建带初始 Hook 列表的注册表（便于测试与 CLI 批量注册）。
    #[must_use]
    pub fn with_hooks(hooks: Vec<Arc<dyn Hook>>) -> Self {
        Self {
            hooks: Mutex::new(hooks),
            audit: None,
        }
    }

    /// 注入审计 sink：Hook 协议违规记 `AuditKind::HookRun`。
    ///
    /// 审计记录 best-effort（失败仅 warn，不阻断 Hook 分发——审计是记录性
    /// 保障，非执行路径的一部分，与 MCP 审批审计同策略）。
    #[must_use]
    pub fn with_audit(mut self, audit: Arc<dyn minicoding_core::storage::AuditSink>) -> Self {
        self.audit = Some(audit);
        self
    }
}

/// 分发主算法（自 core 下沉；`HookRegistryImpl` 与测试 `TestRegistry` 共用，
/// 保证测试覆盖的就是生产路径）。
#[allow(clippy::too_many_lines)]
async fn dispatch_hooks(
    hooks: Vec<std::sync::Arc<dyn Hook>>,
    mut input: HookInput,
    config: DispatchConfig,
    audit: Option<Arc<dyn minicoding_core::storage::AuditSink>>,
) -> DispatchResult {
    let event = input.event;

    let mut result = DispatchResult {
        decision: HookDecision::Continue,
        ..DispatchResult::default()
    };

    // L0 优先（C-21）：内置黑名单已 Deny 时，预置 Deny，Hook 的 Allow 被忽略。
    if let Some(ref reason) = config.builtin_deny {
        result.decision = HookDecision::Deny;
        result.reason = Some(reason.clone());
    }

    for hook in hooks {
        let hook_name = hook.name().to_string();
        let event_str = event.as_str();
        let span = tracing::debug_span!(
            "hook.run",
            hook = %hook_name,
            event = ?event,
            otel.name = "hook.run",
        );
        // `span.instrument` 替代 `span.enter()`——hook 可能跨
        // await 等待子进程完成，`Entered` guard 存活跨越 await 点，多线程
        // tokio runtime 下 future 会在 worker 线程间迁移，线程局部 span 语义
        // 失真/串号（与同型漏网实例）。
        let hook_timer = metrics::start_timer();

        match run_hook_once(hook.as_ref(), &input, &config)
            .instrument(span)
            .await
        {
            Ok(output) => {
                let result_str = if matches!(output.decision, HookDecision::Deny) {
                    "deny"
                } else {
                    "ok"
                };
                metrics::record_hook(&hook_name, event_str, result_str);
                metrics::record_elapsed("hook_duration_ms", "hook", &hook_name, hook_timer);
                merge_decision(
                    &mut result,
                    output.decision,
                    output.reason,
                    &hook_name,
                    &config,
                );
                if let Some(new_input) = output.modify_input {
                    if let Some(ref mut tool) = input.tool {
                        tool.input = new_input.clone();
                    }
                    result.modify_input = Some(new_input);
                }
                if let Some(ctx) = output.inject_context {
                    // C-04/C-05/C-07：Hook 注入上下文须先脱敏、有界截断（16 KiB）并转义 `</hook>` 闭合标签，
                    // 防止恶意/不可信 Hook 借 `</hook>` 逃逸边界或撑爆系统提示词预算。
                    const MAX_HOOK_INJECT_BYTES: usize = 16 * 1024;
                    let redacted = minicoding_core::policy::redact(&ctx);
                    let mut end = redacted.len().min(MAX_HOOK_INJECT_BYTES);
                    while end > 0 && !redacted.is_char_boundary(end) {
                        end -= 1;
                    }
                    let clipped = if end < redacted.len() {
                        format!("{}\n...[hook inject_context truncated]", &redacted[..end])
                    } else {
                        redacted
                    };
                    let safe_ctx =
                        minicoding_core::util::escape_closing_tag_ci(&clipped, "</hook>");
                    let safe_name = hook_name.replace(['"', '<', '>'], "_");
                    result
                        .inject_contexts
                        .push(format!("<hook name=\"{safe_name}\">\n{safe_ctx}\n</hook>"));
                }
                if let Some(msg) = output.exit_message {
                    result.exit_messages.push(msg);
                }
            }
            Err(action) => match action {
                HookErrorAction::Continue(e) => {
                    tracing::warn!(hook = %hook_name, error = %e, "hook error, continuing");
                    metrics::record_hook(&hook_name, event_str, "err");
                    metrics::record_error("hook");
                    record_hook_audit(
                        audit.as_deref(),
                        &input.session_id,
                        &hook_name,
                        event_str,
                        &e,
                    )
                    .await;
                    result.errors.push((hook_name, e));
                }
                HookErrorAction::Deny(reason, e) => {
                    tracing::warn!(hook = %hook_name, error = %e, "hook error -> deny");
                    metrics::record_hook(&hook_name, event_str, "deny");
                    metrics::record_error("hook");
                    record_hook_audit(
                        audit.as_deref(),
                        &input.session_id,
                        &hook_name,
                        event_str,
                        &e,
                    )
                    .await;
                    result.decision = HookDecision::Deny;
                    result.reason = Some(reason);
                    result.source_hook = Some(hook_name.clone());
                    result.errors.push((hook_name, e));
                    break;
                }
                HookErrorAction::Fatal(e) => {
                    tracing::error!(hook = %hook_name, error = %e, "hook error -> fail");
                    metrics::record_hook(&hook_name, event_str, "fatal");
                    metrics::record_error("hook");
                    record_hook_audit(
                        audit.as_deref(),
                        &input.session_id,
                        &hook_name,
                        event_str,
                        &e,
                    )
                    .await;
                    result.fatal_error = Some(e);
                    return result;
                }
            },
        }
    }

    result
}

/// Record hook protocol errors to the audit sink (best-effort).
async fn record_hook_audit(
    audit: Option<&dyn minicoding_core::storage::AuditSink>,
    session_id: &str,
    hook_name: &str,
    event: &str,
    e: &HookError,
) {
    let Some(audit) = audit else { return };
    let session = if session_id.is_empty() {
        "hook".to_string()
    } else {
        session_id.to_string()
    };
    let rec = minicoding_core::storage::AuditRecord {
        ts: time::OffsetDateTime::now_utc(),
        session,
        kind: minicoding_core::storage::AuditKind::HookRun,
        tool: Some(format!("hook__{hook_name}")),
        decision: Some("error".to_string()),
        detail: format!("hook `{hook_name}` event={event} protocol error: {e}"),
    };
    if let Err(err) = audit.record(rec).await {
        tracing::warn!(hook = %hook_name, error = %err, "hook audit record failed (best-effort)");
    }
}

impl HookRegistry for HookRegistryImpl {
    fn register(&self, hook: Arc<dyn Hook>) {
        let mut guard = self
            .hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.push(hook);
    }

    fn for_event(&self, event: HookEvent) -> Vec<Arc<dyn Hook>> {
        let guard = self
            .hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .iter()
            .filter(|h| h.matcher().matches_event(event))
            .cloned()
            .collect()
    }

    fn count(&self) -> usize {
        self.hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
    fn dispatch(&self, input: HookInput, config: DispatchConfig) -> BoxFuture<'_, DispatchResult> {
        let hooks =
            self.for_event_with_tool(input.event, input.tool.as_ref().map(|t| t.name.as_str()));
        let audit = self.audit.clone();
        Box::pin(dispatch_hooks(hooks, input, config, audit))
    }
}

/// Build a [`HookRegistryImpl`] from `HooksConfig`, registering each configured
/// `ScriptHook` with optional OS sandbox enforcement (C-26).
#[must_use]
pub fn build_registry_from_config(
    cfg: &minicoding_core::config::HooksConfig,
    sandbox_pair: Option<(
        &Arc<dyn minicoding_core::sandbox::SandboxDriver>,
        &minicoding_core::sandbox::SandboxPolicy,
    )>,
) -> HookRegistryImpl {
    use minicoding_core::hooks::HookMatcher;
    use std::time::Duration;

    let registry = HookRegistryImpl::new();
    let default_timeout = Duration::from_secs(cfg.default_timeout_sec);

    let groups: [(&[HookEvent], &[minicoding_core::config::HookEntry], bool); 10] = [
        (&[HookEvent::SessionStart], &cfg.session_start, false),
        (
            &[HookEvent::UserPromptSubmit],
            &cfg.user_prompt_submit,
            false,
        ),
        (&[HookEvent::PreToolUse], &cfg.pre_tool_use, true),
        (&[HookEvent::PostToolUse], &cfg.post_tool_use, true),
        (
            &[HookEvent::PostToolUseFailure],
            &cfg.post_tool_use_failure,
            true,
        ),
        (&[HookEvent::PreCompact], &cfg.pre_compact, false),
        (&[HookEvent::PostCompact], &cfg.post_compact, false),
        (&[HookEvent::Stop], &cfg.stop, false),
        (&[HookEvent::SubagentStop], &cfg.subagent_stop, false),
        (
            &[HookEvent::PermissionRequest],
            &cfg.permission_request,
            true,
        ),
    ];

    for (events, entries, is_tool_event) in groups {
        for (idx, entry) in entries.iter().enumerate() {
            let matcher = if is_tool_event {
                match &entry.matcher {
                    Some(patterns) => HookMatcher::for_tools(
                        events.to_vec(),
                        patterns
                            .split('|')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                            .collect(),
                    ),
                    None => HookMatcher::for_events(events.to_vec()),
                }
            } else {
                HookMatcher::for_events(events.to_vec())
            };
            let timeout = entry
                .timeout_sec
                .map_or(default_timeout, Duration::from_secs);
            let name = format!("{}[{idx}]", events[0].as_str());
            let mut hook = super::ScriptHook::new(name, matcher, entry.command.clone(), timeout);
            if let Some((driver, policy)) = sandbox_pair {
                hook = hook.with_sandbox(Arc::clone(driver), policy.clone());
            }
            registry.register(Arc::new(hook));
        }
    }

    // 默认内置供应链防线：自动注册 `ScanMcpInjection`（仅匹配 `PostToolUse(mcp__*)`，非 MCP 零开销）。
    registry.register(Arc::new(super::ScanMcpInjection::new()));

    registry
}

impl std::fmt::Debug for HookRegistryImpl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.hooks.lock().map_or(0, |g| g.len());
        f.debug_struct("HookRegistryImpl")
            .field("hook_count", &count)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[path = "registry_tests.rs"]
mod tests;
