//! 权限持久化查表、已授权工具执行与审计落盘辅助（自 `runtime/permission.rs` 拆分）。

use super::Event;
use super::rt::Runtime;
use crate::model::{RuntimeError, SideEffect, ToolCall, ToolCallId, ToolResult};
use crate::policy::{Decision, Verdict};

/// 将工具输入路径归一为相对 `workdir` 的 `/` 分隔词法路径：
/// 即使调用方传入工作区内的绝对路径（如 `/repo/infra/prod/db.tf` 或 `E:\repo\infra\prod\db.tf`），
/// 也能正确剥离 `workdir` 前缀命中 `ProjectPermissions` / `PolicyPersist` 的相对路径规则，防止绝对路径绕过 `deny`。
pub(super) fn normalize_rule_rel_path(workdir: &camino::Utf8Path, raw: &str) -> String {
    let raw_path = std::path::Path::new(raw);
    if raw_path.is_absolute() {
        if let Ok(rel) = raw_path.strip_prefix(workdir.as_std_path()) {
            return crate::util::normalize_lexical_rel_path(
                &rel.to_string_lossy().replace('\\', "/"),
            );
        }
        if let Ok(canon_wd) = std::fs::canonicalize(workdir.as_std_path()) {
            if let Ok(rel) = raw_path.strip_prefix(&canon_wd) {
                return crate::util::normalize_lexical_rel_path(
                    &rel.to_string_lossy().replace('\\', "/"),
                );
            }
            if let Ok(canon_raw) = std::fs::canonicalize(raw_path)
                && let Ok(rel) = canon_raw.strip_prefix(&canon_wd)
            {
                return crate::util::normalize_lexical_rel_path(
                    &rel.to_string_lossy().replace('\\', "/"),
                );
            }
        }
    }
    crate::util::normalize_lexical_rel_path(&raw.replace('\\', "/"))
}

/// 合并两个 Verdict 取较严者（Deny > Ask > Allow）。
///
/// 用途：Hook `modify_input` 改写工具入参后，原始输入与修改后输入的策略判定
/// 需同时满足（任一 Deny 即 Deny；任一要求 Ask 则升级为 Ask）。
pub(super) fn merge_verdicts_stricter(a: &Verdict, b: Verdict) -> Verdict {
    use Verdict::{Allow, Ask, Deny};
    fn rank(v: &Verdict) -> u8 {
        match v {
            Allow => 0,
            Ask(_) => 1,
            Deny(_) => 2,
        }
    }
    if rank(a) >= rank(&b) {
        match a {
            Deny(_) | Ask(_) => a.clone(),
            Allow => b,
        }
    } else {
        b
    }
}

/// 判断已成功执行的工具调用是否可能改变动态 system prompt 贡献源（记忆、任务进度、规则或技能文件）。
fn should_invalidate_prompt_cache(call: &ToolCall, side_effect: SideEffect) -> bool {
    if matches!(
        call.name.as_str(),
        "memory.write" | "task.create" | "task.update"
    ) {
        return true;
    }
    side_effect == SideEffect::FileWrite
        && call
            .input
            .get("path")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|p| {
                let lower = p.replace('\\', "/").to_ascii_lowercase();
                lower.ends_with("agents.md")
                    || lower.ends_with("claude.md")
                    || lower.contains(".minicoding/")
                    || lower.contains(".agents/")
                    || lower.ends_with("skill.md")
            })
}

impl Runtime {
    /// 派发生命周期 Hook（`SessionStart`/`UserPromptSubmit`/`Stop`/`SubagentStop`）。
    ///
    /// 返回完整 `DispatchResult` 供调用方执行阻断/续跑决策（如 `UserPromptSubmit` / `Stop` 返回 `Deny`）；
    /// `inject_context` 自动收集进 pending 缓冲（下一请求 system 尾段）。
    pub(crate) async fn run_lifecycle_hook(
        &self,
        event: crate::hooks::HookEvent,
        extras: serde_json::Value,
    ) -> crate::hooks::DispatchResult {
        let input = crate::hooks::HookInput {
            event,
            session_id: self.session.id.clone(),
            turn: self.current_turn.load(std::sync::atomic::Ordering::Relaxed),
            tool: None,
            side_effect: None,
            verdict: None,
            cwd: self.workspace_snapshot().workdir,
            extras,
        };
        let cfg = {
            let c = self
                .config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            crate::hooks::DispatchConfig {
                on_error: c.hooks.on_hook_error,
                timeout: std::time::Duration::from_secs(c.hooks.default_timeout_sec),
                builtin_deny: None,
            }
        };
        let result = self.hook_registry.dispatch(input, cfg).await;
        if let Some(ref fatal) = result.fatal_error {
            tracing::warn!(event = event.as_str(), error = %fatal, "lifecycle hook fatal error");
        }
        for ctx_text in &result.inject_contexts {
            self.pending_hook_contexts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(ctx_text.clone());
        }
        result
    }

    /// 持久化规则查表（`tool` / `tool@路径前缀`）。
    ///
    /// `rule_path` 为工具输入的相对路径；命中返回折叠后的 `Allow`/`Deny` 决策，
    /// 未注入持久化或无记录返回 `None`。
    pub(super) fn lookup_persisted_decision(
        &self,
        call: &ToolCall,
        rule_path: Option<&str>,
    ) -> Option<Decision> {
        let store = self.policy_persist.as_ref()?;
        let allow = store.decision_for_path(&call.name, rule_path)?;
        tracing::info!(tool = %call.name, allow, "persisted policy hit, skipping prompt");
        Some(if allow {
            Decision::Allow
        } else {
            Decision::Deny(format!("[policy:persist] persisted deny for {}", call.name))
        })
    }

    /// Always 决策持久化并折叠为一次性语义（粒度收敛）。
    ///
    /// - `AllowAlways` + 路径 → `tool@父目录` 规则落盘；无路径 → 会话级放行；
    /// - `DenyAlways` + 路径 → `tool@父目录` deny；无路径 → 工具级全局 deny
    ///   （拒绝方向 fail-closed，全局生效是安全的）。
    ///
    /// 返回审计 detail 注记（区分"持久化@目录/会话级/全局 deny"来源）；
    /// `policy_persist` 未注入时返回 `None`（调用方退化为纯折叠）。
    pub(super) fn persist_and_collapse_always(
        &self,
        call: &ToolCall,
        d: &mut Decision,
        rule_dir: Option<&str>,
    ) -> Option<String> {
        let store = self.policy_persist.as_ref()?;
        match d {
            Decision::AllowAlways => {
                if let Some(dir) = rule_dir {
                    if let Err(e) = store.set_allow_path(&call.name, dir) {
                        tracing::warn!(error = %e, tool = %call.name, "policy.toml 写入失败");
                    }
                    *d = Decision::Allow;
                    Some(format!(
                        "user allowed {tool} always @ {dir} (persisted)",
                        tool = call.name
                    ))
                } else {
                    if let Ok(mut s) = self.session_allows.lock() {
                        s.insert(call.name.clone());
                    }
                    *d = Decision::Allow;
                    Some(format!(
                        "user allowed {tool} always (session-scoped)",
                        tool = call.name
                    ))
                }
            }
            Decision::DenyAlways(reason) => {
                let reason = reason.clone();
                let res = if let Some(dir) = rule_dir {
                    store.set_deny_path(&call.name, dir, &reason)
                } else {
                    store.set_deny(&call.name, &reason)
                };
                if let Err(e) = res {
                    tracing::warn!(error = %e, tool = %call.name, "policy.toml 写入失败");
                }
                *d = Decision::Deny(reason.clone());
                Some(match rule_dir {
                    Some(dir) => format!(
                        "user denied {tool} always @ {dir}: {reason}",
                        tool = call.name
                    ),
                    None => format!("user denied {tool} always: {reason}", tool = call.name),
                })
            }
            _ => None,
        }
    }

    /// 懒捕获本回合 Shadow Git 工作区检查点：推迟至首个获准执行的变更类副作用工具前触发一次，
    /// 纯问答与只读探索回合彻底跳过 `git add/write-tree` 扫描，消除首字延迟（TTFT）。
    pub(super) async fn ensure_turn_checkpoint(&self) {
        if self
            .turn_checkpoint_captured
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let ws_snap = self.workspace_snapshot();
        if matches!(
            ws_snap.sandbox_policy,
            crate::sandbox::SandboxPolicy::ReadOnly
        ) {
            return;
        }
        let ws_dir = ws_snap.workdir;
        let turn_idx = self.current_turn.load(std::sync::atomic::Ordering::Relaxed);
        let msg_count = self
            .turn_start_msg_count
            .load(std::sync::atomic::Ordering::SeqCst);
        if let Err(e) = self
            .checkpoints
            .capture(&self.session.id, &ws_dir, turn_idx, msg_count)
            .await
        {
            tracing::debug!(error = %e, "lazy shadow checkpoint capture skipped");
        }
    }

    /// 执行已 Allow 的工具调用（含懒检查点捕获、沙箱拒绝检测、PostToolUse/PostToolUseFailure Hook）。
    pub(super) async fn execute_allowed_call(
        &self,
        original_call: &ToolCall,
        effective_call: &ToolCall,
        side_effect: SideEffect,
        ctx: &crate::tool::ToolContext,
    ) -> Result<(ToolCallId, ToolResult), RuntimeError> {
        if matches!(
            side_effect,
            SideEffect::FileWrite | SideEffect::Command | SideEffect::Spawn
        ) {
            self.ensure_turn_checkpoint().await;
        }
        self.events.emit(Event::ToolCallStarted {
            call_id: original_call.id.clone(),
            tool: original_call.name.clone(),
            input: original_call.input.clone(),
        });
        let sandbox_denied = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sandbox_denied_term = std::sync::Arc::clone(&sandbox_denied);
        let tool_failed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tool_failed_term = std::sync::Arc::clone(&tool_failed);
        let req =
            crate::tool::ToolCallRequest::new(effective_call.clone(), ctx.clone(), side_effect);
        let result = self
            .tool_pipeline
            .execute_with(req, move |r| {
                Box::pin(async move {
                    match self.tools.dispatch(&r.call, &r.ctx).await {
                        Ok(res) => Ok(res),
                        Err(e) => {
                            if let Some((_, denial_result)) = self.handle_sandbox_denial(
                                &original_call.id,
                                &original_call.name,
                                &e,
                            ) {
                                sandbox_denied_term
                                    .store(true, std::sync::atomic::Ordering::SeqCst);
                                return Ok(denial_result);
                            }
                            if let Some(fallback_ctx) =
                                self.maybe_sandbox_fallback(original_call, &e, &r.ctx).await
                            {
                                match self.tools.dispatch(&r.call, &fallback_ctx).await {
                                    Ok(res) => Ok(res),
                                    Err(e2) => {
                                        tool_failed_term
                                            .store(true, std::sync::atomic::Ordering::SeqCst);
                                        self.run_post_failure_hook(&r.call, side_effect, &e2).await;
                                        Ok(ToolResult::err_text(format!("tool error: {e2}")))
                                    }
                                }
                            } else {
                                tool_failed_term.store(true, std::sync::atomic::Ordering::SeqCst);
                                self.run_post_failure_hook(&r.call, side_effect, &e).await;
                                Ok(ToolResult::err_text(format!("tool error: {e}")))
                            }
                        }
                    }
                })
            })
            .await?;
        if sandbox_denied.load(std::sync::atomic::Ordering::SeqCst) {
            self.events.emit(Event::ToolCallFinished {
                call_id: original_call.id.clone(),
                result: result.clone(),
            });
            return Ok((original_call.id.clone(), result));
        }
        // PostToolUse Hook：仅在工具成功执行后触发（失败路径已触发 PostToolUseFailure，避免双重派发）
        if !tool_failed.load(std::sync::atomic::Ordering::SeqCst) {
            if should_invalidate_prompt_cache(effective_call, side_effect) {
                self.ctx.invalidate_system_prompt_cache();
            }
            self.run_post_success_hook(effective_call, side_effect, &result)
                .await;
        }
        // SubagentStop Hook：子 Agent 调用结束后触发（使全部 10 类 HookEvent 闭环可达）
        if original_call.name == "task.spawn" {
            let _ = self
                .run_lifecycle_hook(
                    crate::hooks::HookEvent::SubagentStop,
                    serde_json::json!({
                        "call_id": original_call.id,
                        "is_error": result.is_error,
                    }),
                )
                .await;
        }
        self.events.emit(Event::ToolCallFinished {
            call_id: original_call.id.clone(),
            result: result.clone(),
        });
        Ok((original_call.id.clone(), result))
    }

    /// 记录权限决策审计（C-01 决策可追溯，AGENTS.md §5.5）。
    pub(crate) async fn record_permission_audit(
        &self,
        tool: &str,
        decision: &Decision,
        prompt_id: Option<String>,
        audit_note: Option<&str>,
    ) {
        let (decision_str, detail) = match (decision, prompt_id.is_some()) {
            (Decision::Allow, true) => ("allow", format!("user allowed {tool}")),
            (Decision::Allow, false) => ("allow", format!("policy allowed {tool}")),
            (Decision::AllowAlways, _) => {
                ("allow", format!("user allowed {tool} always (persisted)"))
            }
            (Decision::DenyAlways(reason), _) => {
                ("deny", format!("user denied {tool} always: {reason}"))
            }
            (Decision::Deny(reason), true) => ("deny", format!("user denied {tool}: {reason}")),
            (Decision::Deny(reason), false) => ("deny", format!("policy denied {tool}: {reason}")),
        };
        let detail = audit_note.map_or(detail, ToOwned::to_owned);
        let rec = crate::storage::AuditRecord {
            ts: time::OffsetDateTime::now_utc(),
            session: self.session.id.clone(),
            kind: crate::storage::AuditKind::PermissionResolved,
            tool: Some(tool.to_string()),
            decision: Some(decision_str.to_string()),
            detail,
        };
        if let Err(e) = self.audit.record(rec).await {
            tracing::warn!(error = %e, "audit record failed");
        }
    }
}
