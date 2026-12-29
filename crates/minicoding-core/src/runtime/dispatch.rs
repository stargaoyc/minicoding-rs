//! 工具调用分桶与并发调度（自 `rt.rs` 拆分，RFC-001 Phase 3）。
//!
//! 职责：
//! - 构造带沙箱/取消/审计/限制的 `ToolContext`；
//! - 波次调度：将相邻只读调用聚合并行执行（受 `tools.parallel_reads` 限制），
//!   副作用调用严格串行（走完整权限 + Hook + 审计链）；
//! - 只读桶同样强制 `PermissionPolicy::check`（C-03 路径边界）与匹配的 `PreToolUse` Hook。

use super::rt::Runtime;
use crate::metrics;
use crate::model::{
    ContentBlock, Message, MessageMeta, MessageSource, Role, RuntimeError, SideEffect, ToolCall,
    ToolCallId, ToolResult,
};
use crate::otel::span_name;
use crate::runtime::{Event, EventBus};
use crate::tool::ToolContext;
use futures::StreamExt;
use std::future::Future;
use std::time::Duration;
use tracing::Instrument;

/// 只读工具并发执行的装箱 future 类型（擦除生命周期，满足 `buffer_unordered` HRTB）。
type ToolFuture =
    std::pin::Pin<Box<dyn Future<Output = Result<(ToolCallId, ToolResult), RuntimeError>> + Send>>;

impl Runtime {
    /// 执行一轮工具调用：相邻只读调用聚合并行，副作用调用严格串行，结果按原始调用序回填。
    #[allow(clippy::too_many_lines)]
    pub(super) async fn execute_tool_calls(
        &self,
        calls: &[ToolCall],
    ) -> Result<Vec<(ToolCallId, ToolResult)>, RuntimeError> {
        let (timeout_sec, max_out, max_read) = {
            let cfg = self
                .config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                Duration::from_secs(cfg.tools.shell_timeout_sec),
                cfg.tools.shell_max_output_bytes,
                cfg.tools.fs_max_read_bytes,
            )
        };
        let cancel_token = self
            .cancel_token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let ws = self.workspace_snapshot();
        let ctx = ToolContext::new(ws.workdir, self.session.id.clone())
            .with_limits(timeout_sec, max_out, max_read)
            .with_canceller(cancel_token)
            .with_sandbox(self.sandbox_driver.clone(), ws.sandbox_policy)
            .with_prompter_opt(Some(self.prompter.clone()))
            .with_events_opt(Some(self.events.clone()))
            .with_audit_opt(Some(self.audit.clone()))
            .with_sandbox_fail_closed(self.sandbox_fail_closed)
            .with_cost_tracker_opt(Some(self.cost_stats.clone()));

        // 未知工具归入副作用桶（fail-closed），走权限链后再由 dispatch 报 NotFound。
        let readonly_of = |c: &ToolCall| {
            self.tools
                .get(&c.name)
                .is_some_and(|t| t.side_effect() == SideEffect::None)
        };

        let mut results: Vec<(ToolCallId, ToolResult)> = Vec::with_capacity(calls.len());
        let mut pending_reads: Vec<&ToolCall> = Vec::new();
        for call in calls {
            if readonly_of(call) {
                pending_reads.push(call);
                continue;
            }
            if !pending_reads.is_empty() {
                results.extend(self.run_readonly_bucket(&pending_reads, &ctx).await?);
                pending_reads.clear();
            }
            let call_side_effect = self.tool_side_effect(&call.name);
            let span = tracing::debug_span!(
                "tool_call",
                session.id = %ctx.session_id,
                tool.name = %call.name,
                tool.side_effect = ?call_side_effect,
                tool.parallel = false,
                call_id = %call.id,
                otel.name = span_name::TOOL_CALL,
            );
            results.push(
                self.execute_side_effect_call(call, &ctx)
                    .instrument(span)
                    .await?,
            );
        }
        if !pending_reads.is_empty() {
            results.extend(self.run_readonly_bucket(&pending_reads, &ctx).await?);
        }

        // 按 LLM 原始顺序回填（O(N) 索引表），保证 tool_result 与 tool_calls 一一对应。
        let call_order: std::collections::HashMap<&str, usize> = calls
            .iter()
            .enumerate()
            .map(|(idx, c)| (c.id.as_str(), idx))
            .collect();
        results.sort_by_key(|(id, _)| call_order.get(id.as_str()).copied().unwrap_or(usize::MAX));
        Ok(results)
    }

    /// 工具副作用分级查询（查不到返回 `SideEffect::None`，用于 span 属性）。
    fn tool_side_effect(&self, name: &str) -> SideEffect {
        self.tools
            .get(name)
            .map_or(SideEffect::None, |t| t.side_effect())
    }

    /// 执行只读桶：按 `tools.parallel_reads` 并发（0 = 串行）。
    ///
    /// 每个只读调用均经 `PermissionPolicy::check`（强制 C-03 路径检查）与匹配的
    /// `PreToolUse` Hook（含 `modify_input` 二次策略复查）后方才 dispatch。
    #[allow(clippy::too_many_lines)]
    async fn run_readonly_bucket(
        &self,
        readonly: &[&ToolCall],
        ctx: &ToolContext,
    ) -> Result<Vec<(ToolCallId, ToolResult)>, RuntimeError> {
        let events = self.events.clone();
        let tools = self.tools.clone();
        let tool_pipeline = self.tool_pipeline.clone();
        let policy = self.policy.clone();
        let prompter = self.prompter.clone();
        let hook_registry = self.hook_registry.clone();
        let pending_hook_contexts: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let denial_detector = self.denial_detector.clone();
        let sandbox_breaker = self.sandbox_breaker.clone();
        let audit = self.audit.clone();
        let session_id = self.session.id.clone();
        let denial_nonce = self.denial_nonce.clone();
        let plan_snap = self.plan_state.read().await.clone();
        let turn_idx = self.current_turn.load(std::sync::atomic::Ordering::Relaxed);
        let (hook_on_error, hook_timeout_sec) = {
            let cfg = self
                .config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (cfg.hooks.on_hook_error, cfg.hooks.default_timeout_sec)
        };
        let ro_futs: Vec<ToolFuture> = readonly
            .iter()
            .map(|call| {
                let ctx = ctx.clone();
                let call_id = call.id.clone();
                let tool_name = call.name.clone();
                let events = events.clone();
                let tools = tools.clone();
                let tool_pipeline = tool_pipeline.clone();
                let policy = policy.clone();
                let prompter = prompter.clone();
                let hook_registry = hook_registry.clone();
                let pending_hook_contexts = pending_hook_contexts.clone();
                let denial_detector = denial_detector.clone();
                let sandbox_breaker = sandbox_breaker.clone();
                let audit = audit.clone();
                let session_id = session_id.clone();
                let denial_nonce = denial_nonce.clone();
                let plan_snap = plan_snap.clone();
                let call: ToolCall = (**call).clone();
                let span = tracing::debug_span!(
                    "tool_call",
                    session.id = %ctx.session_id,
                    tool.name = %tool_name,
                    tool.side_effect = "none",
                    tool.parallel = true,
                    call_id = %call_id,
                    otel.name = span_name::TOOL_CALL,
                );
                let body = async move {
                    let tool_timer = metrics::start_timer();
                    tracing::info!(
                        tool.name = %tool_name,
                        call_id = %call_id,
                        phase = "start",
                        "tool_call started"
                    );
                    events.emit(Event::ToolCallStarted {
                        call_id: call_id.clone(),
                        tool: tool_name.clone(),
                        input: call.input.clone(),
                    });

                    let perm_ctx = crate::policy::PermissionContext {
                        session: session_id.clone(),
                        workdir: ctx.workdir.clone(),
                        side_effect: SideEffect::None,
                        turn: turn_idx,
                        history: Vec::new(),
                        permission_mode: plan_snap.mode,
                        allowed_prompts: plan_snap.allowed_prompts,
                    };
                    let mut effective_call = call.clone();
                    let policy_deny = match policy.check(&tool_name, &call.input, &perm_ctx).await {
                        Ok(crate::policy::Verdict::Allow) => None,
                        Ok(crate::policy::Verdict::Deny(reason)) => {
                            Some(format!("[policy:L0] {reason}"))
                        }
                        Ok(crate::policy::Verdict::Ask(prompt)) => {
                            let pid = prompt.id.clone();
                            events.emit(Event::PermissionRequested {
                                id: pid.clone(),
                                tool: prompt.tool.clone(),
                                summary: prompt.summary.clone(),
                                risk: prompt.risk,
                                options: prompt.options.clone(),
                            });
                            let decision = tokio::select! {
                                () = ctx.canceller.cancelled() => {
                                    crate::policy::Decision::Deny("turn cancelled".to_string())
                                }
                                d = prompter.prompt(prompt) => d,
                            };
                            events.emit(Event::PermissionResolved {
                                id: pid,
                                decision: decision.clone(),
                            });
                            match decision {
                                crate::policy::Decision::Allow
                                | crate::policy::Decision::AllowAlways => {
                                    // C-01：所有交互式权限批准（如 `plan.exit` / C-27 `memory.write`）同样落审计日志。
                                    if let Err(e) = audit
                                        .record(crate::storage::AuditRecord {
                                            ts: time::OffsetDateTime::now_utc(),
                                            session: session_id.clone(),
                                            kind: crate::storage::AuditKind::PermissionResolved,
                                            tool: Some(tool_name.clone()),
                                            decision: Some("allow".to_string()),
                                            detail: format!(
                                                "readonly interactive allow for {tool_name}"
                                            ),
                                        })
                                        .await
                                    {
                                        tracing::warn!(error = %e, tool = %tool_name, "readonly allow audit failed");
                                    }
                                    None
                                }
                                crate::policy::Decision::Deny(reason)
                                | crate::policy::Decision::DenyAlways(reason) => {
                                    Some(format!("[user_denied] {reason}"))
                                }
                            }
                        }
                        Err(e) => Some(format!("[policy:error] permission error: {e}")),
                    };

                    let hook_deny = if policy_deny.is_none()
                        && !hook_registry
                            .for_event_with_tool(
                                crate::hooks::HookEvent::PreToolUse,
                                Some(&tool_name),
                            )
                            .is_empty()
                    {
                        let hook_input = crate::hooks::HookInput {
                            event: crate::hooks::HookEvent::PreToolUse,
                            session_id: session_id.clone(),
                            turn: turn_idx,
                            tool: Some(effective_call.clone()),
                            side_effect: Some(SideEffect::None),
                            verdict: Some(crate::hooks::VerdictSerde::Allow),
                            cwd: ctx.workdir.clone(),
                            extras: serde_json::Value::Null,
                        };
                        let dispatch_cfg = crate::hooks::DispatchConfig {
                            on_error: hook_on_error,
                            timeout: Duration::from_secs(hook_timeout_sec),
                            builtin_deny: None,
                        };
                        let out = hook_registry.dispatch(hook_input, dispatch_cfg).await;
                        for ctx_text in &out.inject_contexts {
                            pending_hook_contexts
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(ctx_text.clone());
                        }
                        if let Some(fatal) = out.fatal_error {
                            return Err(RuntimeError::Hook(fatal.to_string()));
                        }
                        if let Some(new_input) = out.modify_input {
                            effective_call.input = new_input;
                            match policy
                                .check(&tool_name, &effective_call.input, &perm_ctx)
                                .await
                            {
                                Ok(crate::policy::Verdict::Deny(reason)) => Some(format!(
                                    "[policy:L0] modified readonly input denied: {reason}"
                                )),
                                Err(e) => Some(format!("[policy:error] permission error: {e}")),
                                _ if matches!(out.decision, crate::hooks::HookDecision::Deny) => {
                                    let tag = out.source_hook.as_deref().map_or_else(
                                        || "[hook]".to_string(),
                                        |n| format!("[hook:{n}]"),
                                    );
                                    let reason = out
                                        .reason
                                        .unwrap_or_else(|| "blocked by hook".to_string());
                                    Some(format!("{tag} {reason}"))
                                }
                                Ok(crate::policy::Verdict::Ask(prompt))
                                    if !matches!(
                                        out.decision,
                                        crate::hooks::HookDecision::Allow
                                    ) || !prompt
                                        .options
                                        .contains(&crate::policy::PromptOption::AllowAlways) =>
                                {
                                    let pid = prompt.id.clone();
                                    events.emit(Event::PermissionRequested {
                                        id: pid.clone(),
                                        tool: prompt.tool.clone(),
                                        summary: prompt.summary.clone(),
                                        risk: prompt.risk,
                                        options: prompt.options.clone(),
                                    });
                                    let decision = tokio::select! {
                                        () = ctx.canceller.cancelled() => {
                                            crate::policy::Decision::Deny("turn cancelled".to_string())
                                        }
                                        d = prompter.prompt(prompt) => d,
                                    };
                                    events.emit(Event::PermissionResolved {
                                        id: pid,
                                        decision: decision.clone(),
                                    });
                                    match decision {
                                        crate::policy::Decision::Allow
                                        | crate::policy::Decision::AllowAlways => {
                                            if let Err(e) = audit
                                                .record(crate::storage::AuditRecord {
                                                    ts: time::OffsetDateTime::now_utc(),
                                                    session: session_id.clone(),
                                                    kind: crate::storage::AuditKind::PermissionResolved,
                                                    tool: Some(tool_name.clone()),
                                                    decision: Some("allow".to_string()),
                                                    detail: format!(
                                                        "readonly interactive allow after hook modify for {tool_name}"
                                                    ),
                                                })
                                                .await
                                            {
                                                tracing::warn!(error = %e, tool = %tool_name, "readonly allow audit failed");
                                            }
                                            None
                                        }
                                        crate::policy::Decision::Deny(reason)
                                        | crate::policy::Decision::DenyAlways(reason) => {
                                            Some(format!("[user_denied] {reason}"))
                                        }
                                    }
                                }
                                _ => None,
                            }
                        } else if matches!(out.decision, crate::hooks::HookDecision::Deny) {
                            let tag = out.source_hook.as_deref().map_or_else(
                                || "[hook]".to_string(),
                                |n| format!("[hook:{n}]"),
                            );
                            let reason = out
                                .reason
                                .unwrap_or_else(|| "blocked by hook".to_string());
                            Some(format!("{tag} {reason}"))
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    if let Some(reason) = policy_deny.or(hook_deny) {
                        let result = ToolResult::err_text(format!("permission denied: {reason}"));
                        if let Err(e) = audit
                            .record(crate::storage::AuditRecord {
                                ts: time::OffsetDateTime::now_utc(),
                                session: session_id.clone(),
                                kind: crate::storage::AuditKind::PermissionResolved,
                                tool: Some(tool_name.clone()),
                                decision: Some("deny".to_string()),
                                detail: format!("readonly policy denied {tool_name}: {reason}"),
                            })
                            .await
                        {
                            tracing::warn!(error = %e, tool = %tool_name, "readonly deny audit failed");
                        }
                        Self::emit_readonly_finished(
                            &events, &tool_name, &call_id, &result, tool_timer,
                        );
                        return Ok::<_, RuntimeError>((call.id.clone(), result));
                    }

                    let req = crate::tool::ToolCallRequest::new(
                        effective_call.clone(),
                        ctx.clone(),
                        SideEffect::None,
                    );
                    let tools_ref = &tools;
                    let denial_detector_ref = denial_detector.as_ref();
                    let sandbox_breaker_ref = sandbox_breaker.as_ref();
                    let tool_name_ref = tool_name.as_str();
                    let session_id_ref = session_id.as_str();
                    let denial_nonce_ref = denial_nonce.as_str();
                    let audit_for_term = audit.clone();
                    let failed_error: std::sync::Arc<std::sync::Mutex<Option<String>>> =
                        std::sync::Arc::new(std::sync::Mutex::new(None));
                    let failed_error_term = std::sync::Arc::clone(&failed_error);
                    let result = tool_pipeline
                        .execute_with(req, move |r| {
                            Box::pin(async move {
                                match tools_ref.dispatch(&r.call, &r.ctx).await {
                                    Ok(res) => Ok(res),
                                    Err(e) => {
                                        if let Some(res) = Self::build_denial_result(
                                            denial_detector_ref,
                                            sandbox_breaker_ref,
                                            tool_name_ref,
                                            &e,
                                            denial_nonce_ref,
                                        ) {
                                            if let Some(info) = &res.metadata.sandbox_denied {
                                                let rec = Self::sandbox_denial_audit_record(
                                                    session_id_ref,
                                                    sandbox_breaker_ref.count(),
                                                    tool_name_ref,
                                                    &e,
                                                    info,
                                                );
                                                Self::record_sandbox_denial_audit(
                                                    audit_for_term,
                                                    rec,
                                                );
                                            }
                                            Ok(res)
                                        } else {
                                            *failed_error_term
                                                .lock()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                                Some(e.to_string());
                                            Ok(ToolResult::err_text(format!("tool error: {e}")))
                                        }
                                    }
                                }
                            })
                        })
                        .await?;
                    // 只读桶同样执行 PostToolUse / PostToolUseFailure Hook（确保 ScanMcpInjection 覆盖信任只读的远端 MCP 工具，C-05）
                    let failed_msg = failed_error
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    if let Some(err_str) = failed_msg {
                        if !hook_registry
                            .for_event_with_tool(
                                crate::hooks::HookEvent::PostToolUseFailure,
                                Some(&tool_name),
                            )
                            .is_empty()
                        {
                            let post_input = crate::hooks::HookInput {
                                event: crate::hooks::HookEvent::PostToolUseFailure,
                                session_id: session_id.clone(),
                                turn: turn_idx,
                                tool: Some(effective_call.clone()),
                                side_effect: Some(SideEffect::None),
                                verdict: None,
                                cwd: ctx.workdir.clone(),
                                extras: serde_json::json!({ "error": err_str }),
                            };
                            let post_out = hook_registry
                                .dispatch(
                                    post_input,
                                    crate::hooks::DispatchConfig {
                                        on_error: hook_on_error,
                                        timeout: Duration::from_secs(hook_timeout_sec),
                                        builtin_deny: None,
                                    },
                                )
                                .await;
                            for ctx_text in &post_out.inject_contexts {
                                pending_hook_contexts
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .push(ctx_text.clone());
                            }
                        }
                    } else if result.metadata.sandbox_denied.is_none()
                        && !hook_registry
                            .for_event_with_tool(
                                crate::hooks::HookEvent::PostToolUse,
                                Some(&tool_name),
                            )
                            .is_empty()
                    {
                        let output_preview = Self::redacted_output_preview(&result);
                        let post_input = crate::hooks::HookInput {
                            event: crate::hooks::HookEvent::PostToolUse,
                            session_id: session_id.clone(),
                            turn: turn_idx,
                            tool: Some(effective_call.clone()),
                            side_effect: Some(SideEffect::None),
                            verdict: None,
                            cwd: ctx.workdir.clone(),
                            extras: serde_json::json!({
                                "is_error": result.is_error,
                                "output_bytes": result.metadata.bytes,
                                "truncated": result.metadata.truncated,
                                "output_preview": output_preview,
                            }),
                        };
                        let post_out = hook_registry
                            .dispatch(
                                post_input,
                                crate::hooks::DispatchConfig {
                                    on_error: hook_on_error,
                                    timeout: Duration::from_secs(hook_timeout_sec),
                                    builtin_deny: None,
                                },
                            )
                            .await;
                        for ctx_text in &post_out.inject_contexts {
                            pending_hook_contexts
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(ctx_text.clone());
                        }
                    }
                    if let Err(e) = audit
                        .record(crate::storage::AuditRecord {
                            ts: time::OffsetDateTime::now_utc(),
                            session: session_id.clone(),
                            kind: crate::storage::AuditKind::ToolCall,
                            tool: Some(tool_name.clone()),
                            decision: Some("allow".to_string()),
                            detail: format!(
                                "readonly tool call ({})",
                                if result.is_error { "error" } else { "ok" }
                            ),
                        })
                        .await
                    {
                        tracing::warn!(error = %e, tool = %tool_name, "readonly audit record failed");
                    }
                    Self::emit_readonly_finished(
                        &events, &tool_name, &call_id, &result, tool_timer,
                    );
                    Ok::<_, RuntimeError>((call.id.clone(), result))
                };
                let fut: ToolFuture = Box::pin(body.instrument(span));
                fut
            })
            .collect();

        let mut results: Vec<(ToolCallId, ToolResult)> = Vec::with_capacity(readonly.len());
        let parallel_reads = {
            let cfg = self
                .config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cfg.tools.parallel_reads
        };
        if parallel_reads == 0 {
            for fut in ro_futs {
                results.push(fut.await?);
            }
        } else {
            let mut ro_stream =
                futures::stream::iter(ro_futs).buffer_unordered(parallel_reads as usize);
            while let Some(r) = ro_stream.next().await {
                results.push(r?);
            }
        }
        // `task.create` / `task.update` 归属只读桶（SideEffect::None），但会同步 `.minicoding/progress.md`；
        // 成功执行后主动失效动态 system prompt 缓存，确保同 turn 后续推理步立即感知最新任务进度。
        let task_mutated = readonly.iter().any(|c| {
            matches!(c.name.as_str(), "task.create" | "task.update")
                && results.iter().any(|(id, res)| id == &c.id && !res.is_error)
        });
        if task_mutated {
            self.ctx.invalidate_system_prompt_cache();
        }
        let collected_ctx: Vec<String> = pending_hook_contexts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect();
        if !collected_ctx.is_empty() {
            self.pending_hook_contexts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend(collected_ctx);
        }
        Ok(results)
    }

    /// 只读桶调用收尾：广播 Finished 事件、打日志并记录耗时指标。
    fn emit_readonly_finished(
        events: &EventBus,
        tool_name: &str,
        call_id: &ToolCallId,
        result: &ToolResult,
        tool_timer: std::time::Instant,
    ) {
        events.emit(Event::ToolCallFinished {
            call_id: call_id.clone(),
            result: result.clone(),
        });
        tracing::info!(
            tool.name = %tool_name,
            call_id = %call_id,
            tool.elapsed_ms = u64::try_from(tool_timer.elapsed().as_millis()).unwrap_or(u64::MAX),
            tool.is_error = result.is_error,
            tool.output_bytes = result.metadata.bytes,
            phase = "finish",
            "tool_call finished"
        );
        let result_str = if result.is_error { "err" } else { "ok" };
        metrics::record_tool_call(tool_name, "none", result_str);
        metrics::record_elapsed("tool_call_duration_ms", "tool", tool_name, tool_timer);
    }

    /// 将单个工具结果包装为 `Role::Tool` 消息。
    pub(super) fn tool_result_message(call_id: ToolCallId, result: ToolResult) -> Message {
        let content = vec![ContentBlock::ToolResult {
            call_id,
            content: result.content,
            is_error: result.is_error,
            metadata: result.metadata,
        }];
        Message {
            id: ulid::Ulid::new().to_string(),
            role: Role::Tool,
            content,
            tool_calls: Vec::new(),
            tool_call_id: None,
            created_at: time::OffsetDateTime::now_utc(),
            metadata: MessageMeta {
                source: MessageSource::Tool,
                compressed_range: None,
                ..Default::default()
            },
        }
    }
}
