//! 权限决策 + Hook 管道（自 rt.rs 抽出，见 `design.md` §9、`hooks.md` §4）。
//!
//! 副作用工具的完整因果链：策略判定（C-02 黑名单最高优先级）→ `PreToolUse` Hook →
//! 改写输入重查取严（C-21）→ 决策解析（Ask→PermissionRequest Hook→prompter）
//! → 审计落盘（C-01）→ 执行/拒绝。Hook 可阻断/改写/升级，但不可覆盖内置黑名单
//! Deny（C-21：合并 verdict 取严 + `builtin_deny` 透传 dispatch 双重保障）。

use super::Event;
use super::rt::Runtime;
use crate::hooks::{DispatchConfig, HookDecision, HookEvent, HookInput, VerdictSerde};
use crate::metrics;
use crate::model::{RuntimeError, SideEffect, ToolCall, ToolCallId, ToolResult};
use crate::otel::span_name;
use crate::policy::{Decision, PermissionContext, Verdict};
use std::time::Duration;
use tracing::Instrument;

/// 将工具输入路径归一为相对 `workdir` 的 `/` 分隔词法路径：
/// 即使调用方传入工作区内的绝对路径（如 `/repo/infra/prod/db.tf` 或 `E:\repo\infra\prod\db.tf`），
/// 也能正确剥离 `workdir` 前缀命中 `ProjectPermissions` / `PolicyPersist` 的相对路径规则，防止绝对路径绕过 `deny`。
fn normalize_rule_rel_path(workdir: &camino::Utf8Path, raw: &str) -> String {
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

/// 为拒绝原因附加轻量层级归因前缀（如 `[policy:L0]` / `[hook:<name>]` / `[project_rules]` / `[user_denied]`），
/// 已携带 `[...]` 归因标签时幂等透传，避免重复嵌套。
fn tag_denial_source(source: &str, reason: String) -> String {
    if reason.starts_with('[') {
        reason
    } else {
        format!("[{source}] {reason}")
    }
}

/// 合并两个 Verdict 取较严者（Deny > Ask > Allow）。
///
/// 用途：Hook `modify_input` 改写工具入参后，原始输入与修改后输入的策略判定
/// 需同时满足（任一 Deny 即 Deny；任一要求 Ask 则升级为 Ask）。
fn merge_verdicts_stricter(a: &Verdict, b: Verdict) -> Verdict {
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

impl Runtime {
    /// 发送被拒绝调用的生命周期事件对（Started + Finished），保证事件流消费者视图一致。
    fn emit_denied_lifecycle(
        &self,
        call_id: &ToolCallId,
        tool: &str,
        input: &serde_json::Value,
        result: &ToolResult,
    ) {
        self.events.emit(Event::ToolCallStarted {
            call_id: call_id.clone(),
            tool: tool.to_string(),
            input: input.clone(),
        });
        self.events.emit(Event::ToolCallFinished {
            call_id: call_id.clone(),
            result: result.clone(),
        });
    }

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

    /// 执行一个副作用工具调用（权限链完整入口，C-01）。
    ///
    /// 流程：
    /// 1. 策略判定（`policy.check`，C-02 内置黑名单优先级最高不可覆盖）
    /// 2. 构建 Hook 分发配置
    /// 3. `PreToolUse` Hook（可阻断/改写/直出决策）
    /// 4. Hook 改写输入时对**修改后**输入重跑策略检查并与原 verdict 取严（C-21）
    /// 5. 解析最终决策（Verdict / Hook 直出 / Ask→PermissionRequest Hook→prompter）
    /// 6. 落审计（所有副作用权限决策均落盘）
    /// 7. 执行成功 → `PostToolUse` Hook；执行失败 → `PostToolUseFailure` Hook
    ///
    /// `Deny`（策略/Hook/用户）返回 `Ok` 带 `is_error=true` 的结果；仅 `dispatch`
    /// 失败返回 `Err`（与原 `?` 传播语义一致）。
    #[allow(clippy::too_many_lines)]
    pub(crate) async fn execute_side_effect_call(
        &self,
        call: &ToolCall,
        ctx: &crate::tool::ToolContext,
    ) -> Result<(ToolCallId, ToolResult), RuntimeError> {
        let side_effect = self
            .tools
            .get(&call.name)
            .map_or(SideEffect::None, |t| t.side_effect());

        // `permission` span（design.md §15.1）：包裹权限决策流程（策略判定 →
        // Hook → prompter 交互 → 审计落盘）。字段不含 input 原文（C-04）。
        // `permission.verdict` 在决策确定后通过 `Span::current().record()` 填充。
        //
        // 用 `.instrument()` 而非 `span.enter()`——
        // `Entered` guard 跨 await 持有会在线程局部 span 上失真（prompter 等待
        // 用户决策可达数百秒），且使 future 非 `Send`。instrument 把 span 绑定
        // 到整个 future，语义与线程无关。
        let span = tracing::info_span!(
            "permission",
            session.id = %self.session.id,
            tool.name = %call.name,
            tool.side_effect = ?side_effect,
            permission.verdict = tracing::field::Empty,
            otel.name = span_name::PERMISSION_CHECK,
        );
        self.execute_side_effect_call_inner(call, ctx, side_effect)
            .instrument(span)
            .await
    }

    /// [`Self::execute_side_effect_call`] 的主体（span 经 instrument 注入）。
    #[allow(clippy::too_many_lines)]
    async fn execute_side_effect_call_inner(
        &self,
        call: &ToolCall,
        ctx: &crate::tool::ToolContext,
        side_effect: SideEffect,
    ) -> Result<(ToolCallId, ToolResult), RuntimeError> {
        tracing::info!(
            tool.name = %call.name,
            call_id = %call.id,
            phase = "start",
            "tool_call started (side effect)"
        );

        let plan_snap = self.plan_state.read().await.clone();
        let perm_ctx = PermissionContext {
            session: self.session.id.clone(),
            workdir: self.workspace_snapshot().workdir,
            side_effect,
            turn: self.current_turn.load(std::sync::atomic::Ordering::Relaxed),
            // （reserved）：近期决策历史。运行期消息不回写 `session.messages`
            // （storage 为事实源），真实决策需从 AuditSink 回读——接入前恒为空，
            // 不再填充伪造的 Allow 序列。
            history: Vec::new(),
            permission_mode: plan_snap.mode,
            allowed_prompts: plan_snap.allowed_prompts,
        };

        // 1. 策略判定（C-02：内置黑名单在此优先级最高，不可覆盖）
        let verdict = match self.policy.check(&call.name, &call.input, &perm_ctx).await {
            Ok(v) => v,
            Err(e) => {
                let result = ToolResult::err_text(format!("permission error: {e}"));
                self.emit_denied_lifecycle(&call.id, &call.name, &call.input, &result);
                self.record_permission_audit(
                    &call.name,
                    &Decision::Deny(e.to_string()),
                    None,
                    None,
                )
                .await;
                tracing::warn!(tool = %call.name, error = %e, "policy check failed");
                return Ok((call.id.clone(), result));
            }
        };

        // 2. 构建 Hook 分发配置（Hook 改写输入后此处会基于合并 verdict 重建）
        let dispatch_cfg = self.build_dispatch_config(&verdict);

        // 3. PreToolUse Hook（policy.check 之后、工具执行前）
        let mut effective_call = call.clone();
        let (pre_decision, deferred_reason) = self
            .run_pre_tool_use_hook(
                call,
                side_effect,
                &verdict,
                &dispatch_cfg,
                &mut effective_call,
            )
            .await?;

        // 3.1 C-01/C-21：Hook `modify_input` 修改了输入时，对**修改后**的输入重跑
        //     策略检查并与原 verdict 取严（Deny > Ask > Allow）——用户批准的是原始
        //     输入，Hook 改写后的输入必须重新过黑名单/路径策略，否则批准 A 执行 B。
        let input_modified = effective_call.input != call.input;
        let mut verdict = if input_modified {
            match self
                .policy
                .check(&call.name, &effective_call.input, &perm_ctx)
                .await
            {
                Ok(rechecked) => merge_verdicts_stricter(&verdict, rechecked),
                Err(e) => {
                    let result = ToolResult::err_text(format!("permission error: {e}"));
                    self.emit_denied_lifecycle(&call.id, &call.name, &call.input, &result);
                    self.record_permission_audit(
                        &call.name,
                        &Decision::Deny(e.to_string()),
                        None,
                        None,
                    )
                    .await;
                    tracing::warn!(tool = %call.name, error = %e, "policy recheck on modified input failed");
                    return Ok((call.id.clone(), result));
                }
            }
        } else {
            verdict
        };
        // PreToolUse 返回 HookDecision::Defer 时，将非硬拒绝的 Allow 强制挂起升级为 Ask 交由人工审批（RFC-0009）。
        if let Some(reason) = deferred_reason
            && matches!(verdict, Verdict::Allow)
        {
            verdict = Verdict::Ask(crate::policy::PermissionPrompt {
                id: format!("defer-{}", ulid::Ulid::new()),
                tool: call.name.clone(),
                summary: format!("PreToolUse Hook 请求人工确认: {reason}"),
                risk: crate::policy::Risk::Medium,
                options: vec![
                    crate::policy::PromptOption::AllowOnce,
                    crate::policy::PromptOption::DenyOnce,
                ],
                preview: None,
            });
        }
        // 合并后 verdict 可能升级为 Deny：重建 dispatch_cfg/is_hard_deny（硬拒绝语义），
        // 保证 C-21（builtin Deny 不被 Hook Allow 覆盖）对改写后输入同样成立
        let dispatch_cfg = if input_modified {
            self.build_dispatch_config(&verdict)
        } else {
            dispatch_cfg
        };
        let is_hard_deny = matches!(verdict, Verdict::Deny(_));

        // PreToolUse 直出决策与合并 verdict 冲突时取严（Hook Allow 不能越过重查 Deny）
        let pre_decision = match (&pre_decision, &verdict) {
            (Some(Decision::Allow), Verdict::Deny(reason)) => Some(Decision::Deny(format!(
                "输入被 Hook 修改后未通过策略复查: {reason}"
            ))),
            _ => pre_decision,
        };

        // 4. 解析为最终决策（PreToolUse 直出 / Verdict Allow|Deny / Ask→PermissionRequest Hook→prompter）。
        //    Ask 场景传 effective_call——弹窗展示的是实际将执行的（可能被 Hook 改写的）输入。
        let (decision, prompt_id, audit_note) = if let Some(d) = pre_decision {
            (d, None, None)
        } else {
            self.resolve_decision(
                &verdict,
                if input_modified {
                    &effective_call
                } else {
                    call
                },
                side_effect,
                &dispatch_cfg,
                is_hard_deny,
            )
            .await?
        };

        // 5. 落审计（所有副作用权限决策均落盘，AGENTS.md §5.5；
        //    C-04：detail 不含工具输入原文，避免凭证外泄）
        self.record_permission_audit(&call.name, &decision, prompt_id, audit_note.as_deref())
            .await;

        // Metrics: 记录权限决策
        let verdict_str = match &decision {
            Decision::Allow | Decision::AllowAlways => "allow",
            Decision::Deny(_) | Decision::DenyAlways(_) => "deny",
        };
        metrics::record_permission(verdict_str);

        // Span 属性：动态记录最终 verdict（决策在 span 创建后才确定）
        tracing::Span::current().record("permission.verdict", verdict_str);

        // 6. 按决策执行或拒绝
        let side_effect_str = match side_effect {
            SideEffect::None => "none",
            SideEffect::FileWrite => "file_write",
            SideEffect::Command => "command",
            SideEffect::Network => "network",
            SideEffect::Spawn => "spawn",
        };
        let tool_timer = metrics::start_timer();
        // AllowAlways/DenyAlways 已在 resolve_decision 持久化并折叠为
        // Allow/Deny——此处仅防御性兜底。
        let result = match decision {
            Decision::AllowAlways | Decision::DenyAlways(_) => {
                unreachable!("AllowAlways/DenyAlways must be collapsed in resolve_decision")
            }
            Decision::Deny(msg) => {
                // 拒绝路径同样发 ToolCallStarted/Finished，并附带结构化教学式纠偏建议（RFC-0009）。
                let guidance = match call.name.as_str() {
                    "shell.run" | "shell.background" => {
                        "\n[hint: For read-only exploration prefer `fs.list`, `fs.glob`, `fs.grep`, `fs.read`, or `repo.map` without invoking a shell; otherwise narrow the command or ask the user to approve.]"
                    }
                    "fs.write" | "fs.edit" | "fs.multiedit" | "fs.delete" => {
                        "\n[hint: Ensure the target path is relative inside the workspace and not a protected VCS/config file, or request explicit user confirmation.]"
                    }
                    _ => "",
                };
                let result = ToolResult::err_text(format!("permission denied: {msg}{guidance}"));
                self.emit_denied_lifecycle(&call.id, &call.name, &call.input, &result);
                Ok((call.id.clone(), result))
            }
            Decision::Allow => {
                self.execute_allowed_call(call, &effective_call, side_effect, ctx)
                    .await
            }
        };
        // Metrics: 记录副作用工具调用
        let result_str = match &result {
            Ok((_, r)) if r.is_error => "err",
            Ok(_) => "ok",
            Err(_) => "err",
        };
        // 详细日志：副作用工具执行结果（含权限决策）
        match &result {
            Ok((_, r)) => {
                tracing::info!(
                    tool.name = %call.name,
                    call_id = %call.id,
                    tool.elapsed_ms = u64::try_from(tool_timer.elapsed().as_millis()).unwrap_or(u64::MAX),
                    tool.is_error = r.is_error,
                    tool.output_bytes = r.metadata.bytes,
                    permission.verdict = verdict_str,
                    phase = "finish",
                    "tool_call finished (side effect)"
                );
            }
            Err(e) => {
                tracing::warn!(
                    tool.name = %call.name,
                    call_id = %call.id,
                    tool.elapsed_ms = u64::try_from(tool_timer.elapsed().as_millis()).unwrap_or(u64::MAX),
                    error = %e,
                    permission.verdict = verdict_str,
                    phase = "finish",
                    "tool_call failed"
                );
            }
        }
        metrics::record_tool_call(&call.name, side_effect_str, result_str);
        metrics::record_elapsed("tool_call_duration_ms", "tool", &call.name, tool_timer);
        if result.is_err() {
            metrics::record_error("tool");
        }
        result
    }

    /// 构建 Hook 分发配置（来自 `HooksConfig` + 当前 `Verdict`）。
    ///
    /// C-21：policy 返回 `Deny` 时视为内置黑名单 Deny（当前 `BuiltinPolicy` 仅产出
    /// L0 Deny：项目文档保护 C-02、路径越界 C-03），Hook 的 Allow 被忽略。
    fn build_dispatch_config(&self, verdict: &Verdict) -> DispatchConfig {
        // 短临界区读取两个 Copy 字段（guard 不跨 await，`&self` 同步 fn 亦可用）
        let (on_error, default_timeout_sec) = {
            let cfg = self
                .config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (cfg.hooks.on_hook_error, cfg.hooks.default_timeout_sec)
        };
        let builtin_deny = match verdict {
            Verdict::Deny(msg) => Some(msg.clone()),
            _ => None,
        };
        DispatchConfig {
            on_error,
            timeout: Duration::from_secs(default_timeout_sec),
            builtin_deny,
        }
    }

    /// 运行 `PreToolUse` Hook（policy.check 之后、工具执行前）。
    ///
    /// 返回 `Some(Decision)` 表示 Hook 直接给出决策（Deny 或 Allow 升级）；
    /// 返回 `None` 表示 Hook 未决策（`Continue`/`Ask`/`Allow` on `builtin_deny`），由
    /// 调用方继续走 `resolve_decision` 解析。
    ///
    /// `effective_call` 在 Hook 返回 `modify_input` 时被就地更新（仍经
    /// `sandbox_path` 校验，由工具 dispatch 时执行）。
    async fn run_pre_tool_use_hook(
        &self,
        call: &ToolCall,
        side_effect: SideEffect,
        verdict: &Verdict,
        dispatch_cfg: &DispatchConfig,
        effective_call: &mut ToolCall,
    ) -> Result<(Option<Decision>, Option<String>), RuntimeError> {
        // 命名澄清：当前 BuiltinPolicy 的 `Verdict::Deny`
        // 恰好只产 L0 黑名单拒绝，故"策略 Deny ⇒ 硬拒绝、Hook Allow 不可翻案"
        // 成立。但这是对策略行为的**约定**而非类型保证——Plan 门/路径越界 Deny
        // 也会被并入此通道（方向更严，无害）。若未来引入可被 Hook 覆盖的软
        // Deny，需先给 `Verdict` 增加显式变体区分硬/软，再改此判定。
        let is_hard_deny = matches!(verdict, Verdict::Deny(_));
        let hook_input = self
            .build_hook_input(HookEvent::PreToolUse, call, side_effect, Some(verdict))
            .await;
        let result = self
            .hook_registry
            .dispatch(hook_input, dispatch_cfg.clone())
            .await;
        if let Some(fatal) = result.fatal_error {
            return Err(RuntimeError::Hook(fatal.to_string()));
        }
        // C-21：builtin_deny 时 Hook 的 Allow 被忽略（dispatch 已处理）
        let mut deferred_reason: Option<String> = None;
        let pre_decision = match result.decision {
            HookDecision::Deny => {
                let reason = result
                    .reason
                    .unwrap_or_else(|| "blocked by hook".to_string());
                let tagged = if is_hard_deny && result.source_hook.is_none() {
                    tag_denial_source("policy:L0", reason)
                } else {
                    let src = result
                        .source_hook
                        .as_deref()
                        .map_or_else(|| "hook".to_string(), |name| format!("hook:{name}"));
                    tag_denial_source(&src, reason)
                };
                Some(Decision::Deny(tagged))
            }
            HookDecision::Allow if !is_hard_deny => {
                // Hook 升级 Ask→Allow（不降级已有 Allow）
                Some(Decision::Allow)
            }
            HookDecision::Defer if !is_hard_deny => {
                deferred_reason =
                    Some(result.reason.unwrap_or_else(|| {
                        "deferred to human review by PreToolUse hook".to_string()
                    }));
                None
            }
            _ => None, // Continue/Ask/Allow(builtin_deny) 不直接给决策
        };
        // 应用 modify_input（仍经 sandbox_path 校验，由工具 dispatch 时执行）
        if let Some(new_input) = result.modify_input {
            effective_call.input = new_input;
        }
        // exit_messages 记日志（供观测）
        for msg in &result.exit_messages {
            tracing::info!(tool = %call.name, hook_msg = %msg, "PreToolUse hook exit message");
        }
        // inject_context 接线：缓冲至下一请求 system 段
        //（不能在此 append——会切断 `tool_use`/`tool_result` 配对）
        for ctx_text in &result.inject_contexts {
            self.pending_hook_contexts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(ctx_text.clone());
        }
        Ok((pre_decision, deferred_reason))
    }

    /// 解析为最终决策（PreToolUse 未直出决策时）。
    ///
    /// - `Allow` / `Deny` → 直出
    /// - `Ask` → 先跑 `PermissionRequest` Hook（可能短路）；未短路则走 `prompter`
    ///
    /// 返回 `(Decision, Option<prompt_id>, Option<audit_note>)`：`prompt_id` 为
    /// `Some` 表示经用户交互；`audit_note` 为 `Some` 时覆盖审计 detail（Always
    /// 决策折叠后仍能区分"持久化@目录"/"会话级"来源）。
    #[allow(clippy::too_many_lines)]
    async fn resolve_decision(
        &self,
        verdict: &Verdict,
        call: &ToolCall,
        side_effect: SideEffect,
        dispatch_cfg: &DispatchConfig,
        is_hard_deny: bool,
    ) -> Result<(Decision, Option<String>, Option<String>), RuntimeError> {
        match verdict {
            Verdict::Allow => Ok((Decision::Allow, None, None)),
            Verdict::Deny(msg) => Ok((
                Decision::Deny(tag_denial_source("policy:L0", msg.clone())),
                None,
                None,
            )),
            Verdict::Ask(prompt) => {
                // PermissionRequest Hook runs before persisted/session caches and interactive prompt.
                let hook_input = self
                    .build_hook_input(
                        HookEvent::PermissionRequest,
                        call,
                        side_effect,
                        Some(verdict),
                    )
                    .await;
                let result = self
                    .hook_registry
                    .dispatch(hook_input, dispatch_cfg.clone())
                    .await;
                if let Some(fatal) = result.fatal_error {
                    return Err(RuntimeError::Hook(fatal.to_string()));
                }
                match result.decision {
                    HookDecision::Allow if !is_hard_deny => Ok((
                        Decision::Allow,
                        None,
                        Some(format!("hook auto-approved {tool}", tool = call.name)),
                    )),
                    HookDecision::Deny => {
                        let reason = result
                            .reason
                            .unwrap_or_else(|| "blocked by hook".to_string());
                        let src = result
                            .source_hook
                            .as_deref()
                            .map_or_else(|| "hook".to_string(), |name| format!("hook:{name}"));
                        Ok((
                            Decision::Deny(tag_denial_source(&src, reason)),
                            None,
                            Some(format!("hook denied {tool}", tool = call.name)),
                        ))
                    }
                    _ => {
                        let ws_dir_for_rules = self.workspace_snapshot().workdir;
                        let rule_path = call
                            .input
                            .get("path")
                            .and_then(|v| v.as_str())
                            .map(|raw| normalize_rule_rel_path(&ws_dir_for_rules, raw));
                        // Session and persisted Always rules only apply when the prompt offers AllowAlways.
                        let always_allowed = prompt
                            .options
                            .contains(&crate::policy::PromptOption::AllowAlways);
                        // 项目级声明式权限规则（<workdir>/.minicoding/permissions.toml）：
                        // deny 优先且始终生效；allow 仅在非受限 prompt（always_allowed）时生效，
                        // shell allow 经 Shell AST 防拼接校验，绝不绕过 L0 黑名单或 C-23 写保护。
                        if let Some(proj_rules) =
                            crate::policy::ProjectPermissions::load_from_workdir(&ws_dir_for_rules)
                            && let Some(decision) =
                                proj_rules.evaluate(call, rule_path.as_deref(), always_allowed)
                        {
                            let note = match &decision {
                                Decision::Allow => Some(format!(
                                    "project permission rule (.minicoding/permissions.toml) allowed {tool}",
                                    tool = call.name
                                )),
                                Decision::Deny(_) => Some(format!(
                                    "project permission rule (.minicoding/permissions.toml) denied {tool}",
                                    tool = call.name
                                )),
                                _ => None,
                            };
                            return Ok((decision, None, note));
                        }
                        if always_allowed {
                            if self
                                .session_allows
                                .lock()
                                .is_ok_and(|s| s.contains(&call.name))
                            {
                                tracing::info!(
                                    tool = %call.name,
                                    "session-scoped allow hit, skipping prompt"
                                );
                                return Ok((
                                    Decision::Allow,
                                    None,
                                    Some(format!(
                                        "user allowed {tool} always (session-scoped cache hit)",
                                        tool = call.name
                                    )),
                                ));
                            }
                            if let Some(decision) =
                                self.lookup_persisted_decision(call, rule_path.as_deref())
                            {
                                let note = match &decision {
                                    Decision::Allow => Some(format!(
                                        "persisted rule hit: user allowed {tool} (path-scoped)",
                                        tool = call.name
                                    )),
                                    Decision::Deny(_) => Some(format!(
                                        "persisted rule hit: user denied {tool} (path-scoped)",
                                        tool = call.name
                                    )),
                                    _ => None,
                                };
                                return Ok((decision, None, note));
                            }
                        }
                        let mut prompt_with_preview = prompt.clone();
                        if prompt_with_preview.preview.is_none() {
                            let ws_dir = self.workspace_snapshot().workdir;
                            let preview_tool = call.name.clone();
                            let preview_input = call.input.clone();
                            prompt_with_preview.preview = tokio::task::spawn_blocking(move || {
                                super::harness::build_permission_diff_preview(
                                    &preview_tool,
                                    &preview_input,
                                    &ws_dir,
                                )
                            })
                            .await
                            .ok()
                            .flatten();
                        }
                        let prompt_id = prompt_with_preview.id.clone();
                        self.events.emit(Event::PermissionRequested {
                            id: prompt_with_preview.id.clone(),
                            tool: prompt_with_preview.tool.clone(),
                            summary: prompt_with_preview.summary.clone(),
                            risk: prompt_with_preview.risk,
                            options: prompt_with_preview.options.clone(),
                        });
                        let cancel = self.cancel_token();
                        let mut d = tokio::select! {
                            () = cancel.cancelled() => Decision::Deny("turn cancelled".to_string()),
                            decision = self.prompter.prompt(prompt_with_preview) => decision,
                        };
                        // Collapse any unoffered AllowAlways/DenyAlways decision to one-shot semantics.
                        let allow_always_offered = prompt
                            .options
                            .contains(&crate::policy::PromptOption::AllowAlways);
                        let deny_always_offered = prompt
                            .options
                            .contains(&crate::policy::PromptOption::DenyAlways);
                        if !allow_always_offered && let Decision::AllowAlways = &d {
                            tracing::warn!(
                                tool = %call.name,
                                "AllowAlways received but not offered; collapsed to one-shot"
                            );
                            d = Decision::Allow;
                            // 直接进入事件广播与返回（跳过持久化分支）
                            let event = Event::PermissionResolved {
                                id: prompt_id.clone(),
                                decision: d.clone(),
                            };
                            self.persist_event(&event).await;
                            self.events.emit(event);
                            return Ok((
                                d,
                                Some(prompt_id),
                                Some(format!(
                                    "{tool}: always not offered by policy; \
                                     frontend always decision collapsed to one-shot",
                                    tool = call.name
                                )),
                            ));
                        }
                        if !deny_always_offered && let Decision::DenyAlways(reason) = &d {
                            tracing::warn!(
                                tool = %call.name,
                                "DenyAlways received but not offered; collapsed to one-shot"
                            );
                            d = Decision::Deny(reason.clone());
                            let event = Event::PermissionResolved {
                                id: prompt_id.clone(),
                                decision: d.clone(),
                            };
                            self.persist_event(&event).await;
                            self.events.emit(event);
                            return Ok((
                                d,
                                Some(prompt_id),
                                Some(format!(
                                    "{tool}: always not offered by policy; \
                                     frontend always decision collapsed to one-shot",
                                    tool = call.name
                                )),
                            ));
                        }
                        // Always 决策持久化后折叠为一次性语义执行。
                        //  粒度收敛：带路径工具按**父目录**
                        // 持久化（`tool@目录`，与 decision_for_path 查询对齐）；
                        // 无路径工具只做会话级放行——杜绝"一次按键=跨会话/跨项目
                        // 全局永久放行"。
                        let rule_dir = rule_path.as_ref().and_then(|p| {
                            camino::Utf8Path::new(p.as_str())
                                .parent()
                                .filter(|dir| !dir.as_str().is_empty())
                                .map(std::string::ToString::to_string)
                        });
                        let mut audit_note: Option<String> = None;
                        match &d {
                            Decision::AllowAlways | Decision::DenyAlways(_) => {
                                audit_note = self.persist_and_collapse_always(
                                    call,
                                    &mut d,
                                    rule_dir.as_deref(),
                                );
                            }
                            _ => {}
                        }
                        if audit_note.is_none() {
                            // 无持久化注入：Always 折叠但不落盘（与旧行为一致）
                            d = match d {
                                Decision::AllowAlways => Decision::Allow,
                                Decision::DenyAlways(r) => Decision::Deny(r),
                                other => other,
                            };
                        }
                        let event = Event::PermissionResolved {
                            id: prompt_id.clone(),
                            decision: d.clone(),
                        };
                        self.persist_event(&event).await;
                        self.events.emit(event);
                        let attributed = match d {
                            Decision::Deny(reason) => {
                                Decision::Deny(tag_denial_source("user_denied", reason))
                            }
                            other => other,
                        };
                        Ok((attributed, Some(prompt_id), audit_note))
                    }
                }
            }
        }
    }

    /// 构造 `HookInput`（工具相关事件通用）。
    fn build_hook_input(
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
            "error": error.to_string(),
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
