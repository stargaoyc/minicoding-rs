//! `Runtime` 单轮对话主循环与悬空工具调用回填子模块（RFC-0010 Wave 2，自 `rt.rs` 拆分）。

use super::repeat_guard;
use super::rt::TurnPhaseGuard;
use crate::metrics;
use crate::model::{
    ContentBlock, Message, Role, RuntimeError, StopReason, ToolResult, TurnOutcome, UserInput,
};
use crate::provider::BoxFuture;
use crate::runtime::{Event, Runtime, TurnPhase};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tracing::Instrument;

impl Runtime {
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
        let turn_start = std::time::Instant::now();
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

            // turn 边界白名单配置热更新
            self.reload_safe_config().await;

            // 全量接线：SessionStart（每会话恰一次）
            if !self
                .session_start_done
                .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let _ = self
                    .run_lifecycle_hook(
                        crate::hooks::HookEvent::SessionStart,
                        serde_json::Value::Null,
                    )
                    .await;
            }

            // 全量接线：UserPromptSubmit（携带 prompt 文本；支持 HookDecision::Deny 阻断本次提交）
            let submit_hook = self
                .run_lifecycle_hook(
                    crate::hooks::HookEvent::UserPromptSubmit,
                    serde_json::json!({ "prompt": user_input.text }),
                )
                .await;
            if submit_hook.decision == crate::hooks::HookDecision::Deny {
                let reason = submit_hook
                    .reason
                    .unwrap_or_else(|| "UserPromptSubmit hook rejected prompt".to_string());
                let notice = format!("[UserPromptSubmit Hook 拦截：{reason}]");
                tracing::info!(reason = %reason, "turn blocked by UserPromptSubmit hook");
                self.append_terminal_notice(&notice).await;
                let event = Event::TurnEnd {
                    stop_reason: StopReason::Stopped,
                };
                self.persist_event(&event).await;
                self.events.emit(event);
                drop(turn_guard);
                self.pending_hook_contexts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
                return Ok(TurnOutcome::Finished(Message::assistant_text(notice)));
            }

            // 0. 新回合推进对话时间线：先清空已失效的对话 Redo 栈，记录本回合对话锚点，并重置懒 Shadow Git 检查点标志；
            //    不再在首轮 LLM 请求前同步执行 `git add -A + write-tree`，推迟至首个获 `Allow` 的
            //    变更类工具执行前单次捕获，让纯问答与只读探索回合零 TTFT 阻塞。
            self.redo_messages_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
            self.redo_conv_only_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
            self.redo_order
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
            self.redo_order
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
            let start_msg_count = self.ctx.message_count();
            {
                const MAX_TURN_MSG_ANCHORS: usize = 64;
                let mut anchors = self
                    .turn_msg_anchors
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                anchors.push(start_msg_count);
                if anchors.len() > MAX_TURN_MSG_ANCHORS {
                    let overflow = anchors.len() - MAX_TURN_MSG_ANCHORS;
                    anchors.drain(..overflow);
                }
            }
            self.turn_checkpoint_captured
                .store(false, std::sync::atomic::Ordering::SeqCst);
            self.turn_start_msg_count
                .store(start_msg_count, std::sync::atomic::Ordering::SeqCst);

            // 1. 构造用户消息并入库（含附件时移入阻塞线程池，避免同步文件读取阻塞 Tokio worker）
            let ws_dir_for_input = self.workspace_snapshot().workdir;
            let user_msg = if user_input.attachments.is_empty() {
                super::harness::build_user_message_from_input(user_input, &ws_dir_for_input)
            } else {
                let wd_owned = ws_dir_for_input.clone();
                tokio::task::spawn_blocking(move || {
                    super::harness::build_user_message_from_input(user_input, &wd_owned)
                })
                .await
                .map_err(|e| RuntimeError::Config(format!("attachment loader join failed: {e}")))?
            };
            self.persist_message_and_emit(user_msg).await?;

            // 配置快照：锁内短读后克隆
            let config_snapshot = {
                let cfg = self
                    .config
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cfg.clone()
            };
            let max_iters = config_snapshot.context.max_tool_iters;
            let turn_timeout = Duration::from_secs(config_snapshot.context.turn_timeout_sec);

            let turn_fut = async move {
                const MAX_STOP_HOOK_CONTINUES: u32 = 3;
                let mut call_signatures: Vec<String> = Vec::new();
                let mut fingerprint_streaks: HashMap<String, u32> = HashMap::new();
                let mut reminded_levels: HashMap<String, u32> = HashMap::new();
                let mut verify_attempts: u32 = 0;
                let mut stop_hook_continues: u32 = 0;

                for iter in 0..max_iters {
                    self.current_turn
                        .store(iter, std::sync::atomic::Ordering::Relaxed);
                    // 会话级美元花费预算硬护栏
                    if let Some(max_usd) = config_snapshot.context.max_budget_usd {
                        let spent = self.cost_stats().total_cost_usd;
                        if spent >= max_usd {
                            let notice = format!(
                                "[预算护栏触发：本会话累计估算费用 ${spent:.4} 已达到上限 ${max_usd:.4}，已停止继续推理]"
                            );
                            tracing::warn!(
                                spent,
                                max_usd,
                                "session max_budget_usd reached; stopping turn"
                            );
                            self.append_terminal_notice(&notice).await;
                            let event = Event::TurnEnd {
                                stop_reason: StopReason::Stopped,
                            };
                            self.persist_event(&event).await;
                            self.events.emit(event);
                            return Ok(TurnOutcome::Finished(Message::assistant_text(notice)));
                        }
                    }
                    // 2. 构建请求（system + tools + 压缩后的历史）；若自动触发了 L2/L3 压缩则即时落盘快照保存分割线锚点
                    let compacted_before = self.ctx.compacted_through_message_id();
                    let mut req = match self
                        .ctx
                        .build_chat_request(&self.tools, &config_snapshot)
                        .await
                    {
                        Ok(r) => r,
                        Err(e) => {
                            metrics::record_error("context");
                            return Err(e);
                        }
                    };
                    if self.ctx.compacted_through_message_id() != compacted_before {
                        self.persist_snapshot_now().await;
                    }

                    // 3. 流式调用 LLM（保留本步排空的 hook 上下文，避免紧急压缩丢失）
                    let mut step_hook_contexts =
                        Self::drain_pending_hook_contexts(&self.pending_hook_contexts);
                    Self::append_hook_contexts_to_system(&step_hook_contexts, &mut req.system);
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
                                    return Ok(TurnOutcome::Failed(ce));
                                }
                                if self.ctx.compacted_through_message_id() != compacted_before {
                                    self.persist_snapshot_now().await;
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
                                req.messages = super::repair::repair_request_messages(req.messages);
                            }
                            Err(e) => {
                                metrics::record_error("llm");
                                return Ok(TurnOutcome::Failed(e.into()));
                            }
                        }
                    };

                    // 4. 落盘 assistant 消息与 token 估算校准
                    self.persist_message_and_emit(assistant_msg.clone()).await?;
                    if let Some(u) = llm_usage {
                        self.ctx.calibrate(u.input_tokens);
                    }

                    // 5. 无工具调用 → 检查轮中纠偏队列与 Verification Gate，通过后终止。
                    if assistant_msg.tool_calls.is_empty() {
                        if self.drain_steering_messages().await? > 0 {
                            continue;
                        }
                        let verify_allowed = {
                            let is_plan = self.plan_state.read().await.mode
                                == crate::policy::PermissionMode::Plan;
                            let is_readonly = matches!(
                                self.workspace_snapshot().sandbox_policy,
                                crate::sandbox::SandboxPolicy::ReadOnly
                            );
                            !is_plan && !is_readonly
                        };
                        if verify_allowed
                            && let Some(ref verify_cmd) = config_snapshot.verify.command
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
                        // Stop Hook：仅在非 Filtered/Interrupted 的正常回合结束路径触发；返回 Deny 时要求模型继续修复（最多 3 次防死循环）。
                        let allow_stop_hook = !matches!(
                            llm_stop_reason,
                            Some(StopReason::Filtered { .. } | StopReason::Interrupted)
                        );
                        if allow_stop_hook && stop_hook_continues < MAX_STOP_HOOK_CONTINUES {
                            let stop_res = self
                                .run_lifecycle_hook(
                                    crate::hooks::HookEvent::Stop,
                                    serde_json::json!({
                                        "assistant_text": assistant_msg.text(),
                                        "attempt": stop_hook_continues,
                                    }),
                                )
                                .await;
                            if stop_res.decision == crate::hooks::HookDecision::Deny {
                                stop_hook_continues += 1;
                                let reason = stop_res.reason.unwrap_or_else(|| {
                                    "Stop hook requested continuation before concluding".to_string()
                                });
                                tracing::info!(
                                    attempt = stop_hook_continues,
                                    reason = %reason,
                                    "Stop hook rejected turn completion; continuing loop"
                                );
                                let fb_msg = Message::user_text(format!(
                                    "[Stop Hook 要求继续执行（第 {stop_hook_continues}/{MAX_STOP_HOOK_CONTINUES} 次）]\n{reason}"
                                ));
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

                    // 5.1 重复检测：中间级触发软提醒，末级阈值触发硬停止。
                    let thresholds = &config_snapshot.tools.repeat_guard_thresholds;
                    let hard_stop_count = thresholds.last().copied().unwrap_or(3);
                    let sig = repeat_guard::tool_calls_signature(&assistant_msg.tool_calls);

                    let mut current_fingerprints: HashSet<String> = HashSet::new();
                    for c in &assistant_msg.tool_calls {
                        current_fingerprints.insert(repeat_guard::tool_fingerprint(c));
                    }
                    {
                        for fp in &current_fingerprints {
                            *fingerprint_streaks.entry(fp.clone()).or_insert(0) += 1;
                        }
                        fingerprint_streaks.retain(|fp, _| current_fingerprints.contains(fp));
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

                    call_signatures.push(sig);
                    if repeat_guard::is_repeating(&call_signatures, hard_stop_count) {
                        tracing::warn!("turn terminated: repeated tool calls detected");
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

                    // 6. 执行工具调用前：记录 step 边界开始。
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
                        self.append_terminal_notice("[沙箱拒绝硬熔断：已强制终止本轮]")
                            .await;
                        let event = Event::TurnEnd {
                            stop_reason: StopReason::Stopped,
                        };
                        self.persist_event(&event).await;
                        self.events.emit(event);
                        return Ok(TurnOutcome::Finished(Message::assistant_text(
                            "[沙箱拒绝硬熔断：连续多次被内核级拒绝，已强制终止本轮]".to_string(),
                        )));
                    }

                    // 7.2 消费工具批次执行期间到达的 Mid-Turn Steering 纠偏指令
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
            match &result {
                Ok(TurnOutcome::Failed(err)) | Err(err) => {
                    // 回合因 LLM 限流/鉴权/网络/预算失败时向前端落盘并推送清晰可见的终态错误提示，
                    // 彻底消除 Web/SSE 客户端静默停止、用户无从知晓失败原因的体验黑洞。
                    self.append_terminal_notice(&format_turn_failure_notice(err))
                        .await;
                    let event = Event::TurnEnd {
                        stop_reason: StopReason::Stopped,
                    };
                    self.persist_event(&event).await;
                    self.events.emit(event);
                }
                _ => {}
            }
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
            drop(turn_guard);
            *self
                .cancel_token
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                self.root_cancel_token.child_token();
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
    /// # Errors
    /// 同 [`Runtime::run_turn`] 的运行时错误。
    pub fn run_turn_owned(
        self: Arc<Self>,
        user_input: UserInput,
    ) -> BoxFuture<'static, Result<TurnOutcome, RuntimeError>> {
        Box::pin(async move { self.run_turn(user_input).await })
    }

    /// 为活跃上下文中"有 `tool_calls` 但缺 `tool_result`"的最后一条 assistant 消息补合成错误结果。
    ///
    /// 直接读取内存 `self.ctx.snapshot()` 而非全表 `self.storage.load()`：
    /// 避免在长会话取消/超时/报错路径触发 O(N) 磁盘 I/O 与 JSON 反序列化，并防止
    /// `ConversationOnly` 回溯后误将已回溯掉的未来 `tool_calls` 补写回活跃上下文。
    async fn backfill_missing_tool_results(&self) {
        let snap = self.ctx.snapshot().await;
        let msgs = &snap.messages;
        let Some(asst) = msgs
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant && !m.tool_calls.is_empty())
        else {
            return;
        };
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
            if let Err(e) = self.persist_message_and_emit(msg).await {
                tracing::warn!(error = %e, call_id = %call.id, "synthetic tool_result backfill persist failed");
            }
        }
    }
}

/// 将运行期失败转换为用户可直接采取行动的中文终态提示。
fn format_turn_failure_notice(err: &RuntimeError) -> String {
    match err {
        RuntimeError::Llm(crate::model::LlmError::RateLimited {
            retry_after_ms: Some(ms),
        }) => format!(
            "[执行中断：模型接口触发限流（HTTP 429），服务端建议等待约 {}s 后重试，或切换备用模型]",
            ms.div_ceil(1000)
        ),
        RuntimeError::Llm(crate::model::LlmError::RateLimited {
            retry_after_ms: None,
        }) => "[执行中断：模型接口触发限流（HTTP 429），已自动重试仍受限，请稍候片刻再试或切换备用模型]".to_string(),
        RuntimeError::Llm(crate::model::LlmError::AuthInvalid(_)) => {
            "[执行失败：API Key 无效或无权限（HTTP 401/403），请检查凭证配置]".to_string()
        }
        RuntimeError::Llm(crate::model::LlmError::Timeout(d)) => format!(
            "[执行超时：模型接口在 {}s 内未响应，请检查网络或重试]",
            d.as_secs()
        ),
        RuntimeError::BudgetExceeded { used, budget } => format!(
            "[执行中断：上下文 token（{used}/{budget}）超出窗口上限且压缩触发熔断，建议新建会话或手动执行 /compact]"
        ),
        other => format!("[执行失败：{other}]"),
    }
}
