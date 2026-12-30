//! `Runtime` 流式推理、自动验证门与瞬态上下文注入子模块。

use crate::metrics;
use crate::model::{Message, RuntimeError, StopReason, UserInput};
use crate::otel::span_name;
use crate::provider::{ChatRequest, Delta};
use crate::runtime::accumulator::DeltaAccumulator;
use crate::runtime::{Event, Runtime};
use futures::StreamExt;
use std::time::Duration;
use tracing::Instrument;

impl Runtime {
    /// 排空当前缓冲的 `<hook_context>` / `<repeat_warning>` 列表。
    pub(super) fn drain_pending_hook_contexts(
        pending: &std::sync::Mutex<Vec<String>>,
    ) -> Vec<String> {
        pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect()
    }

    /// 将 `<hook_context>` / `<repeat_warning>` 追加到 `system` 的瞬态尾段，
    /// 保持稳定前缀字节不变以保护 Prompt Cache 命中率。
    pub(super) fn append_hook_contexts_to_system(contexts: &[String], system: &mut String) {
        use std::fmt::Write as _;
        if contexts.is_empty() {
            return;
        }
        if !system.contains(crate::prompt::EPHEMERAL_SYSTEM_DELIMITER) {
            system.push_str(crate::prompt::EPHEMERAL_SYSTEM_DELIMITER);
        }
        for c in contexts {
            // C-05：大小写不敏感转义内部 `</hook_context>` 闭合标签，防止不可信 Hook 输出逃逸数据边界。
            let safe_c = crate::util::escape_closing_tag_ci(c, "</hook_context>");
            let _ = writeln!(system, "<hook_context>\n{safe_c}\n</hook_context>");
        }
    }

    /// 排空并持久化轮中纠偏队列中的全部用户输入，返回实际注入条数。
    pub(super) async fn drain_steering_messages(&self) -> Result<usize, RuntimeError> {
        let pending: Vec<UserInput> = self
            .steering_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect();
        if pending.is_empty() {
            return Ok(0);
        }
        let ws_dir = self.workspace_snapshot().workdir;
        let mut injected = 0usize;
        for input in pending {
            if input.text.trim().is_empty() && input.attachments.is_empty() {
                continue;
            }
            // 与主入口 `run_turn` 保持一致：支持多模态附件与 `context_hint`，含附件时卸载到阻塞池防卡 Tokio worker。
            let msg = if input.attachments.is_empty() {
                super::harness::build_user_message_from_input(input, &ws_dir)
            } else {
                let wd_owned = ws_dir.clone();
                tokio::task::spawn_blocking(move || {
                    super::harness::build_user_message_from_input(input, &wd_owned)
                })
                .await
                .map_err(|e| {
                    RuntimeError::Config(format!("steering attachment loader join failed: {e}"))
                })?
            };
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

    /// 完成前自动验证门（Verification Gate）：
    /// 先经 Shell AST L0 黑名单拦截危险命令，再经 `shell.run`（复用 OS 沙箱 + `SAFE_ENV_WHITELIST`）
    /// 执行校验命令；通过返回 `None`，失败返回 `<verification_failed>` 反馈供模型自修。
    pub(super) async fn run_verification_gate(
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
            Ok(res) => {
                let output = match res.content {
                    crate::model::ToolContent::Text(t) => t,
                    crate::model::ToolContent::Json(v) => v.to_string(),
                    _ => "(non-text verification output)".to_string(),
                };
                let trimmed = output.trim_start();
                let failed = res.is_error
                    || trimmed.starts_with("[exit code:")
                    || trimmed.starts_with("[terminated by signal]");
                if !failed {
                    tracing::info!(attempt, command = %verify_cmd, "verification gate passed");
                    return None;
                }
                tracing::warn!(attempt, max_retries, command = %verify_cmd, "verification gate failed; feeding back to agent");
                let safe_output =
                    crate::util::escape_closing_tag_ci(&output, "</verification_failed>");
                let safe_cmd = crate::util::sanitize_xml_attr(verify_cmd);
                Some(format!(
                    "<verification_failed attempt=\"{attempt}/{max_retries}\" command=\"{safe_cmd}\">\n\
                     自动验证未通过，请根据下方输出修复问题后重新完成任务：\n\n{safe_output}\n\
                     </verification_failed>"
                ))
            }
            Err(e) => {
                let redacted_err = crate::policy::redact(&e.to_string());
                tracing::warn!(attempt, error = %redacted_err, command = %verify_cmd, "verification gate execution error");
                let safe_err =
                    crate::util::escape_closing_tag_ci(&redacted_err, "</verification_failed>");
                let safe_cmd = crate::util::sanitize_xml_attr(verify_cmd);
                Some(format!(
                    "<verification_failed attempt=\"{attempt}/{max_retries}\" command=\"{safe_cmd}\">\n\
                     自动验证执行失败: {safe_err}\n\
                     </verification_failed>"
                ))
            }
        }
    }

    /// 持久化并广播终态提示消息（失败仅告警不阻断中断路径；统一走单事务 Outbox 路径）。
    pub(super) async fn append_terminal_notice(&self, text: &str) {
        let msg = Message::assistant_text(text.to_string());
        if let Err(e) = self.persist_message_and_emit(msg).await {
            tracing::warn!(error = %e, "terminal notice persist failed");
        }
    }

    /// 流式调用 LLM 并聚合为 assistant 消息。
    #[allow(clippy::too_many_lines)]
    pub(super) async fn stream_llm(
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

        tracing::info!(
            llm.provider = %provider_id,
            llm.model = %model_name,
            llm.message_count = req.messages.len(),
            phase = "request",
            "llm_call started"
        );

        async move {
            let mut stream = self.provider.chat_stream(req).await?;
            let mut acc = DeltaAccumulator::new();
            self.events.emit(Event::TurnStreamingStarted);

            let mut text_chars = 0usize;
            let mut reasoning_chars = 0usize;
            let mut tool_calls = 0usize;
            while let Some(delta) = stream.next().await {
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
                            if let Some(ref u) = usage {
                                let mut stats = self
                                    .cost_stats
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                stats.record_usage(&model_name, u);
                                metrics::record_llm_tokens(
                                    &model_name,
                                    "input",
                                    u.input_tokens as u64,
                                );
                                metrics::record_llm_tokens(
                                    &model_name,
                                    "output",
                                    u.output_tokens as u64,
                                );
                            }
                            return Ok((acc.finalize(), Some(StopReason::Stopped), usage));
                        }
                        return Err(e);
                    }
                };
                match &delta {
                    Delta::Text(s) => {
                        text_chars += s.chars().count();
                        self.events
                            .emit(Event::Token(std::sync::Arc::from(s.as_str())));
                    }
                    Delta::Reasoning(s) => {
                        reasoning_chars += s.chars().count();
                        self.events
                            .emit(Event::ReasoningDelta(std::sync::Arc::from(s.as_str())));
                    }
                    Delta::ToolCall(_) => tool_calls += 1,
                    _ => {}
                }
                acc.push(delta);
            }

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
            metrics::record_elapsed("llm_call_duration_ms", "model", &model_name, timer);
            let stop_reason = acc.stop_reason().cloned();
            let usage = acc.usage().cloned();
            Ok((acc.finalize(), stop_reason, usage))
        }
        .instrument(span)
        .await
    }
}
