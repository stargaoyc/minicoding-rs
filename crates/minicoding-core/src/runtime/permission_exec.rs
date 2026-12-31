//! 权限持久化查表、已授权工具执行与审计落盘辅助（自 `runtime/permission.rs` 拆分）。

use super::Event;
use super::rt::Runtime;
use crate::hooks::{DispatchConfig, HookEvent, HookInput, VerdictSerde};
use crate::model::{RuntimeError, SideEffect, ToolCall, ToolCallId, ToolResult};
use crate::policy::{Decision, Verdict};
use std::time::Duration;

/// 将工具输入路径归一为相对 `workdir` 的 `/` 分隔真实相对路径：
/// - 优先经 `policy::resolve_under` 规范化并解开仓内符号链接（含绝对路径与父目录链接），
///   防止 `src/link.tf -> ../infra/prod/db.tf` 绕过 `ProjectPermissions` / `PolicyPersist` 的 `deny` 规则；
/// - 仅在 `workdir` 尚不存在或路径越界等无法解链的场景回退纯词法归一化。
pub(super) fn normalize_rule_rel_path(workdir: &camino::Utf8Path, raw: &str) -> String {
    let wd_buf = workdir.to_path_buf();
    if let Ok(resolved) = crate::policy::resolve_under(&wd_buf, raw)
        && let Ok(canon_wd) = std::fs::canonicalize(workdir.as_std_path())
        && let Ok(rel) = resolved.as_std_path().strip_prefix(&canon_wd)
    {
        return crate::util::normalize_lexical_rel_path(&rel.to_string_lossy().replace('\\', "/"));
    }
    let raw_path = std::path::Path::new(raw);
    if raw_path.is_absolute()
        && let Ok(rel) = raw_path.strip_prefix(workdir.as_std_path())
    {
        return crate::util::normalize_lexical_rel_path(&rel.to_string_lossy().replace('\\', "/"));
    }
    crate::util::normalize_lexical_rel_path(&raw.replace('\\', "/"))
}

/// 合并两个 Verdict 取较严者（Deny > 受限 Ask > 非受限 Ask > Allow）。
///
/// 用途：Hook `modify_input` 改写工具入参后，原始输入与修改后输入的策略判定
/// 需同时满足：
/// - 任一 `Deny` 即 `Deny`；
/// - 两者均为 `Ask` 时以复查结果 `b`（实际将执行的改写后输入）为基准保留准确摘要与预览，
///   同时合并更高风险等级，且只要任一方不含 `AllowAlways`（C-23 受限单次审批）即剥离 `AllowAlways`，
///   防止 Hook 借 `modify_input` 将普通写入改写为受保护路径却保留旧的 `AllowAlways` 或误导性弹窗摘要。
pub(super) fn merge_verdicts_stricter(a: &Verdict, b: Verdict) -> Verdict {
    use crate::policy::{PromptOption, Risk};
    use Verdict::{Allow, Ask, Deny};
    const fn risk_rank(r: Risk) -> u8 {
        match r {
            Risk::Low => 0,
            Risk::Medium => 1,
            Risk::High => 2,
        }
    }
    match (a, b) {
        (Deny(_), _) | (Ask(_), Allow) => a.clone(),
        (_, deny @ Deny(_)) => deny,
        (Allow, other) => other,
        (Ask(pa), Ask(mut pb)) => {
            if risk_rank(pa.risk) > risk_rank(pb.risk) {
                pb.risk = pa.risk;
            }
            if !pa.options.contains(&PromptOption::AllowAlways) {
                pb.options.retain(|o| *o != PromptOption::AllowAlways);
            }
            Ask(pb)
        }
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

    /// 持久化规则查表（`tool` / `tool@路径前缀`，通过 `spawn_blocking` 避免在 Tokio worker 执行磁盘 IO）。
    ///
    /// `rule_path` 为工具输入的相对路径；命中返回折叠后的 `Allow`/`Deny` 决策，
    /// 未注入持久化或无记录返回 `None`。
    pub(super) async fn lookup_persisted_decision(
        &self,
        call: &ToolCall,
        rule_path: Option<&str>,
    ) -> Option<Decision> {
        let store = self.policy_persist.clone()?;
        let tool_name = call.name.clone();
        let path_owned = rule_path.map(str::to_owned);
        let allow = tokio::task::spawn_blocking(move || {
            store.decision_for_path(&tool_name, path_owned.as_deref())
        })
        .await
        .ok()
        .flatten()?;
        tracing::info!(tool = %call.name, allow, "persisted policy hit, skipping prompt");
        Some(if allow {
            Decision::Allow
        } else {
            Decision::Deny(format!("[policy:persist] persisted deny for {}", call.name))
        })
    }

    /// Always 决策持久化并折叠为一次性语义（粒度收敛，磁盘落盘卸载至 `spawn_blocking`）。
    ///
    /// - `AllowAlways` + 路径 → `tool@父目录` 规则落盘；无路径 → 会话级放行；
    /// - `DenyAlways` + 路径 → `tool@父目录` deny；无路径 → 工具级全局 deny
    ///   （拒绝方向 fail-closed，全局生效是安全的）。
    ///
    /// 返回审计 detail 注记（区分"持久化@目录/会话级/全局 deny"来源）；
    /// `policy_persist` 未注入时返回 `None`（调用方退化为纯折叠）。
    pub(super) async fn persist_and_collapse_always(
        &self,
        call: &ToolCall,
        d: &mut Decision,
        rule_dir: Option<&str>,
    ) -> Option<String> {
        let store = self.policy_persist.clone()?;
        match d {
            Decision::AllowAlways => {
                if let Some(dir) = rule_dir {
                    let tool_name = call.name.clone();
                    let dir_owned = dir.to_string();
                    let write_res = tokio::task::spawn_blocking(move || {
                        store.set_allow_path(&tool_name, &dir_owned)
                    })
                    .await;
                    match write_res {
                        Ok(Err(e)) => {
                            tracing::warn!(error = %e, tool = %call.name, "policy.toml 写入失败");
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, tool = %call.name, "policy.toml 写入任务异常");
                        }
                        Ok(Ok(())) => {}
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
                let tool_name = call.name.clone();
                let dir_owned = rule_dir.map(str::to_owned);
                let reason_owned = reason.clone();
                let write_res = tokio::task::spawn_blocking(move || {
                    if let Some(dir) = dir_owned.as_deref() {
                        store.set_deny_path(&tool_name, dir, &reason_owned)
                    } else {
                        store.set_deny(&tool_name, &reason_owned)
                    }
                })
                .await;
                match write_res {
                    Ok(Err(e)) => {
                        tracing::warn!(error = %e, tool = %call.name, "policy.toml 写入失败");
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, tool = %call.name, "policy.toml 写入任务异常");
                    }
                    Ok(Ok(())) => {}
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

    /// 构造 `HookInput`（工具相关事件通用）。
    pub(super) fn build_hook_input(
        &self,
        event: HookEvent,
        call: &ToolCall,
        side_effect: SideEffect,
        verdict: Option<&Verdict>,
    ) -> std::future::Ready<HookInput> {
        let verdict_serde = verdict.map(|v| match v {
            Verdict::Allow => VerdictSerde::Allow,
            Verdict::Deny(msg) => VerdictSerde::Deny {
                reason: msg.clone(),
            },
            Verdict::Ask(prompt) => VerdictSerde::Ask {
                tool: prompt.tool.clone(),
                summary: prompt.summary.clone(),
            },
        });
        std::future::ready(HookInput {
            event,
            session_id: self.session.id.clone(),
            turn: self.current_turn.load(std::sync::atomic::Ordering::Relaxed),
            tool: Some(call.clone()),
            side_effect: Some(side_effect),
            verdict: verdict_serde,
            cwd: self.workspace_snapshot().workdir,
            extras: serde_json::Value::Null,
        })
    }

    /// 构造经 C-04 脱敏的工具输出预览（最多 4096 字符，供 `PostToolUse` Hook 如 `ScanMcpInjection` 复用）。
    pub(super) fn redacted_output_preview(result: &ToolResult) -> String {
        match &result.content {
            crate::model::ToolContent::Text(t) => {
                crate::policy::redact(&t.chars().take(4096).collect::<String>())
            }
            crate::model::ToolContent::Json(v) => {
                crate::policy::redact(&v.to_string().chars().take(4096).collect::<String>())
            }
            crate::model::ToolContent::Image { .. } => String::new(),
            crate::model::ToolContent::Mixed(parts) => {
                let joined = parts
                    .iter()
                    .filter_map(|p| match p {
                        crate::model::ToolContent::Text(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                crate::policy::redact(&joined.chars().take(4096).collect::<String>())
            }
        }
    }

    /// 运行 `PostToolUse` Hook（工具执行成功后）。
    pub(super) async fn run_post_success_hook(
        &self,
        call: &ToolCall,
        side_effect: SideEffect,
        result: &ToolResult,
    ) {
        if self
            .hook_registry
            .for_event_with_tool(HookEvent::PostToolUse, Some(&call.name))
            .is_empty()
        {
            return;
        }
        let (on_error, default_timeout_sec) = {
            let cfg = self
                .config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (cfg.hooks.on_hook_error, cfg.hooks.default_timeout_sec)
        };
        let dispatch_cfg = DispatchConfig {
            on_error,
            timeout: Duration::from_secs(default_timeout_sec),
            builtin_deny: None,
        };
        let mut hook_input = self
            .build_hook_input(HookEvent::PostToolUse, call, side_effect, None)
            .await;
        let output_preview = Self::redacted_output_preview(result);
        hook_input.extras = serde_json::json!({
            "is_error": result.is_error,
            "output_bytes": result.metadata.bytes,
            "truncated": result.metadata.truncated,
            "output_preview": output_preview,
        });
        let out = self.hook_registry.dispatch(hook_input, dispatch_cfg).await;
        self.consume_post_hook_result(HookEvent::PostToolUse, call, out);
    }

    /// 运行 `PostToolUseFailure` Hook（工具执行失败后）。
    pub(super) async fn run_post_failure_hook(
        &self,
        call: &ToolCall,
        side_effect: SideEffect,
        error: &crate::model::ToolError,
    ) {
        if self
            .hook_registry
            .for_event_with_tool(HookEvent::PostToolUseFailure, Some(&call.name))
            .is_empty()
        {
            return;
        }
        let (on_error, default_timeout_sec) = {
            let cfg = self
                .config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (cfg.hooks.on_hook_error, cfg.hooks.default_timeout_sec)
        };
        let dispatch_cfg = DispatchConfig {
            on_error,
            timeout: Duration::from_secs(default_timeout_sec),
            builtin_deny: None,
        };
        let mut hook_input = self
            .build_hook_input(HookEvent::PostToolUseFailure, call, side_effect, None)
            .await;
        hook_input.extras = serde_json::json!({
            "error": crate::policy::redact(&error.to_string()),
        });
        let out = self.hook_registry.dispatch(hook_input, dispatch_cfg).await;
        self.consume_post_hook_result(HookEvent::PostToolUseFailure, call, out);
    }

    /// 消费 `PostToolUse` / `PostToolUseFailure` Hook 输出：记录错误/消息并缓冲注入上下文。
    fn consume_post_hook_result(
        &self,
        event: HookEvent,
        call: &ToolCall,
        result: crate::hooks::DispatchResult,
    ) {
        if let Some(fatal) = result.fatal_error {
            tracing::error!(?event, hook_error = %fatal, "post tool hook fatal error");
        }
        for msg in &result.exit_messages {
            tracing::info!(?event, tool = %call.name, hook_msg = %msg, "post tool hook exit message");
        }
        for ctx_text in &result.inject_contexts {
            self.pending_hook_contexts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(ctx_text.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{PermissionPrompt, PromptOption, Risk};

    fn make_prompt(summary: &str, risk: Risk, allow_always: bool) -> PermissionPrompt {
        let mut options = vec![PromptOption::AllowOnce, PromptOption::DenyOnce];
        if allow_always {
            options.push(PromptOption::AllowAlways);
        }
        PermissionPrompt {
            id: "p1".to_string(),
            tool: "fs.write".to_string(),
            summary: summary.to_string(),
            risk,
            options,
            preview: None,
        }
    }

    #[test]
    fn merge_verdicts_stricter_upgrades_unrestricted_ask_to_restricted_and_uses_rechecked_summary()
    {
        let orig = Verdict::Ask(make_prompt("写入 src/a.rs", Risk::Low, true));
        let rechecked = Verdict::Ask(make_prompt(
            "写入受保护约束/执行配置文件 .cargo/config.toml",
            Risk::High,
            false,
        ));
        let merged = merge_verdicts_stricter(&orig, rechecked);
        let Verdict::Ask(prompt) = merged else {
            panic!("expected Ask");
        };
        assert!(!prompt.options.contains(&PromptOption::AllowAlways));
        assert_eq!(prompt.risk, Risk::High);
        assert!(prompt.summary.contains(".cargo/config.toml"));
    }

    #[test]
    fn merge_verdicts_stricter_preserves_original_restriction_even_when_rechecked_is_unrestricted()
    {
        let orig = Verdict::Ask(make_prompt("写入 AGENTS.md", Risk::High, false));
        let rechecked = Verdict::Ask(make_prompt("写入 src/b.rs", Risk::Low, true));
        let merged = merge_verdicts_stricter(&orig, rechecked);
        let Verdict::Ask(prompt) = merged else {
            panic!("expected Ask");
        };
        assert!(!prompt.options.contains(&PromptOption::AllowAlways));
        assert_eq!(prompt.risk, Risk::High);
        assert!(prompt.summary.contains("src/b.rs"));
    }

    #[cfg(unix)]
    #[test]
    fn normalize_rule_rel_path_resolves_relative_and_absolute_symlinks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let prod_dir = tmp.path().join("infra/prod");
        let src_dir = tmp.path().join("src");
        std::fs::create_dir_all(&prod_dir).expect("mkdir prod");
        std::fs::create_dir_all(&src_dir).expect("mkdir src");
        let target = prod_dir.join("db.tf");
        std::fs::write(&target, "resource {}").expect("write db.tf");
        let link = src_dir.join("db_link.tf");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");

        let wd = camino::Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf8");
        assert_eq!(
            normalize_rule_rel_path(&wd, "src/db_link.tf"),
            "infra/prod/db.tf"
        );
        let abs_link = camino::Utf8PathBuf::from_path_buf(link).expect("utf8");
        assert_eq!(
            normalize_rule_rel_path(&wd, abs_link.as_str()),
            "infra/prod/db.tf"
        );
    }
}
