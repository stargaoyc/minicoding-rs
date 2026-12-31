//! 内置权限策略（`BuiltinPolicy`）：副作用分级、L0 不可覆盖黑名单（C-02/C-23）、
//! Plan 模式硬门（C-25）、`plan.exit` 审批确认、`memory.write` 指令检测（C-27）与预批准缓存。

use super::patch_rules::{
    alias_hits_blacklist, extract_patch_targets, in_harness_config_dir, in_vcs_metadata,
    is_protected_write_rel, patch_hits_blacklist, rel_to_canon_workdir, targets_project_doc,
};
use super::path_sandbox::resolve_under;
#[cfg(test)]
use super::shell_ast::{extract_command_text, tokenize_command};
use super::shell_ast::{
    is_harmless_command, is_safe_auto_dev_command, matches_pre_approved, shell_hits_blacklist,
};
use minicoding_core::model::{PolicyError, SideEffect};
#[cfg(test)]
use minicoding_core::policy::PreApprovedPrompt;
use minicoding_core::policy::{
    PermissionContext, PermissionMode, PermissionPolicy, PermissionPrompt, PromptOption, Risk,
    Verdict,
};
use minicoding_core::provider::BoxFuture;
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};

/// 全局递增的权限请求 ID 计数器（无额外依赖即可生成唯一 id）。
static PROMPT_ID: AtomicU64 = AtomicU64::new(0);

/// 内置权限策略：副作用分级 + 不可覆盖黑名单。
///
/// 见 `docs/rules.md` C-01/C-02/C-03/C-23 与 `docs/security.md`。
pub struct BuiltinPolicy;

impl BuiltinPolicy {
    /// 创建内置策略实例。
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Default for BuiltinPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl PermissionPolicy for BuiltinPolicy {
    fn check(
        &self,
        tool: &str,
        input: &Value,
        ctx: &PermissionContext,
    ) -> BoxFuture<'_, Result<Verdict, PolicyError>> {
        // 同步计算 owned 判定，async 块不捕获引用入参，future 可适配任意生命周期。
        let verdict = compute_verdict(tool, input, ctx);
        Box::pin(async move { Ok(verdict) })
    }
}

/// 同步决策核心：按副作用分级 + 黑名单产出 [`Verdict`]。
fn compute_verdict(tool: &str, input: &Value, ctx: &PermissionContext) -> Verdict {
    // 黑名单最高优先级（C-02）：同时校验字面路径与解链后的工作区相对路径，先于一切用户配置与 Hook。
    if is_blacklisted(tool, input) || alias_hits_blacklist(tool, input, &ctx.workdir) {
        return Verdict::Deny(format!(
            "destructive op on project doc is blacklisted: {tool}"
        ));
    }
    // Plan 模式硬门（C-25）：Plan 模式下所有 side_effect != None 工具直接 Deny。
    // `is_read_only()` 默认以 `side_effect == None` 判定，策略层保持零 tools 依赖。
    if ctx.permission_mode == PermissionMode::Plan && ctx.side_effect != SideEffect::None {
        return Verdict::Deny("plan mode: read-only".to_string());
    }
    // 预批准缓存命中（C-25）：tool 与 prompt 前缀匹配时直接 Allow，跳过 Ask 与 prompter。
    if ctx.side_effect != SideEffect::None
        && matches_pre_approved(tool, input, &ctx.allowed_prompts)
    {
        return Verdict::Allow;
    }
    // memory.write 特殊路由（C-23/C-27）：统一记忆池指令检测。
    if tool == "memory.write" {
        return check_memory_write(tool, input);
    }
    // plan.exit 特殊路由（C-25）：退出 Plan 模式切换至 Default/Auto 并缓存 allowed_prompts 属权限升级，
    // 必须走人工确认（Ask，禁止 AllowAlways），防止提示词注入在 Plan 模式下静默提权并预批准任意 shell 命令。
    if tool == "plan.exit" {
        return check_plan_exit(tool, input);
    }
    match ctx.side_effect {
        SideEffect::None => check_file_read(input, ctx),
        SideEffect::FileWrite => check_file_write(tool, input, ctx),
        // BypassPermissions 仅限隔离容器内使用：文件写入仍经 `check_file_write` 保留 C-03 越界 Deny
        // 与 C-23 受保护目标强制单次 Ask；Spawn/Command/Network 放行。
        SideEffect::Command | SideEffect::Network | SideEffect::Spawn
            if ctx.permission_mode == PermissionMode::BypassPermissions =>
        {
            Verdict::Allow
        }
        SideEffect::Spawn => Verdict::Ask(make_prompt(
            tool,
            "派生子 Agent（可写文件、执行命令，子 Agent 独立权限链）".to_string(),
            Risk::High,
            full_options(),
        )),
        SideEffect::Command => {
            if is_harmless_command(tool, input)
                || (ctx.permission_mode == PermissionMode::Auto
                    && is_safe_auto_dev_command(tool, input))
            {
                Verdict::Allow
            } else {
                Verdict::Ask(make_prompt(
                    tool,
                    command_summary(input),
                    Risk::High,
                    full_options(),
                ))
            }
        }
        SideEffect::Network => Verdict::Ask(make_prompt(
            tool,
            network_summary(input),
            Risk::High,
            full_options(),
        )),
    }
}

/// `memory.write` 权限路由（C-23/C-27）。
///
/// - `target: "long_term"` → `Ask`（C-23：手写长期记忆写入需用户确认）；
/// - `target: "auto"` → 默认 `Allow`（隐式自动学习），但内容含指令性模式时
///   降级 `Ask`（C-27：Auto memory 不可作为越权通道）。
fn check_memory_write(tool: &str, input: &Value) -> Verdict {
    let target = input.get("target").and_then(|v| v.as_str());
    let content = input.get("content").and_then(|v| v.as_str()).unwrap_or("");
    match target {
        Some("long_term") => {
            let preview: String = content.chars().take(120).collect();
            Verdict::Ask(make_prompt(
                tool,
                format!(
                    "写入高置信度长期记忆条目（SQLite 统一记忆池，{} 字节）：{preview}",
                    content.len()
                ),
                Risk::Medium,
                project_doc_options(),
            ))
        }
        None | Some("auto") => {
            if minicoding_core::util::contains_directive(content) {
                Verdict::Ask(make_prompt(
                    tool,
                    "写入记忆：内容含指令性模式，需人工确认（C-27）".to_string(),
                    Risk::Medium,
                    project_doc_options(),
                ))
            } else {
                Verdict::Allow
            }
        }
        Some(_) => Verdict::Ask(make_prompt(
            tool,
            "写入记忆（未知 target）".to_string(),
            Risk::Medium,
            full_options(),
        )),
    }
}

/// `plan.exit` 权限路由（C-25）：强制人工确认退出 Plan 模式与完整预批准命令列表（禁止 `AllowAlways`）。
fn check_plan_exit(tool: &str, input: &Value) -> Verdict {
    const MAX_DISPLAYED_PROMPTS: usize = 16;
    let clean = |s: &str| s.replace(char::is_control, " ");
    let field = |k: &str, d: &str| clean(input.get(k).and_then(Value::as_str).unwrap_or(d));
    let plan_path = field("plan_path", "(未指定)");
    let target_mode = field("target_mode", "default");
    let entries: Vec<String> = input
        .get("allowed_prompts")
        .and_then(Value::as_array)
        .map_or_default(|arr| {
            arr.iter()
                .filter_map(|i| {
                    let t = clean(i.get("tool")?.as_str()?);
                    let p = clean(i.get("prompt")?.as_str()?);
                    Some(format!("{t}:{p}"))
                })
                .collect()
        });
    let summary = if entries.is_empty() {
        format!("退出 Plan 模式 → `{target_mode}`（计划文件：{plan_path}）")
    } else {
        let shown: Vec<&str> = entries
            .iter()
            .take(MAX_DISPLAYED_PROMPTS)
            .map(String::as_str)
            .collect();
        let extra = entries.len().saturating_sub(MAX_DISPLAYED_PROMPTS);
        let tail = if extra > 0 {
            format!("，另有 {extra} 项未展示")
        } else {
            String::new()
        };
        format!(
            "退出 Plan 模式 → `{target_mode}`（计划文件：{plan_path}，预批准：{}{tail}）",
            shown.join(", ")
        )
    };
    Verdict::Ask(make_prompt(
        tool,
        summary,
        Risk::Medium,
        project_doc_options(),
    ))
}

/// 判定是否命中内置黑名单（C-02/C-23）。
///
/// 对项目约束文件的破坏性删除操作硬 `Deny`，配置无法覆盖。
fn is_blacklisted(tool: &str, input: &Value) -> bool {
    match tool {
        // C-23：项目约束文件与 `.minicoding/` Harness 配置目录——fs.delete 硬 Deny；
        // fs.write 走受限 Ask（不可 AllowAlways，不因 AcceptEdits 自动放行）。
        "fs.delete" => extract_path(input).is_some_and(|p| {
            targets_project_doc(p) || in_vcs_metadata(p) || in_harness_config_dir(p)
        }),
        // VCS 元数据写入硬 Deny（含 multiedit 与 git.apply）
        "fs.write" | "fs.edit" | "fs.multiedit" => extract_path(input).is_some_and(in_vcs_metadata),
        "git.apply" => patch_hits_blacklist(input),
        "shell.run" | "shell.background" => shell_hits_blacklist(input),
        _ => false,
    }
}

/// Enforce C-03 workdir containment on read-only file tools that accept a `path` argument.
fn check_file_read(input: &Value, ctx: &PermissionContext) -> Verdict {
    let Some(path) = extract_path(input) else {
        return Verdict::Allow;
    };
    match resolve_under(&ctx.workdir, path) {
        Err(super::path_sandbox::PathSandboxError::Escaped { .. }) => {
            Verdict::Deny(format!("path not allowed (read): {path}"))
        }
        Ok(_) | Err(super::path_sandbox::PathSandboxError::NotFound { .. }) => Verdict::Allow,
    }
}

/// 文件写入类工具的权限判定（同时对字面路径与解链后真实相对路径执行 C-23 / Host-Side Handoff 检查）。
fn check_file_write(tool: &str, input: &Value, ctx: &PermissionContext) -> Verdict {
    let canon_wd = std::fs::canonicalize(ctx.workdir.as_std_path()).ok();
    if tool == "git.apply"
        && let Some(patch) = input.get("patch").and_then(|v| v.as_str())
    {
        let mut touches_protected = false;
        for target in extract_patch_targets(patch) {
            if is_protected_write_rel(&target) {
                touches_protected = true;
            }
            let resolved = match resolve_under(&ctx.workdir, &target) {
                Ok(p) => p,
                Err(e) => return Verdict::Deny(format!("patch target not allowed: {e}")),
            };
            if let Some(rel) = rel_to_canon_workdir(canon_wd.as_deref(), &resolved)
                && is_protected_write_rel(&rel)
            {
                touches_protected = true;
            }
        }
        if touches_protected {
            return Verdict::Ask(make_prompt(
                tool,
                "应用补丁（含项目约束或执行配置文件）".to_string(),
                Risk::Medium,
                project_doc_options(),
            ));
        }
    }

    let Some(path) = extract_path(input) else {
        return Verdict::Ask(make_prompt(
            tool,
            "写入文件".to_string(),
            Risk::Medium,
            full_options(),
        ));
    };

    if is_protected_write_rel(path) {
        return Verdict::Ask(make_prompt(
            tool,
            format!("写入受保护约束/执行配置文件 {path}"),
            Risk::Medium,
            project_doc_options(),
        ));
    }

    // C-03：写入路径必须落在 workdir 之内，并对解链后真实相对路径复查受保护目标（C-23）。
    match resolve_under(&ctx.workdir, path) {
        Ok(resolved) => {
            if let Some(rel) = rel_to_canon_workdir(canon_wd.as_deref(), &resolved)
                && is_protected_write_rel(&rel)
            {
                return Verdict::Ask(make_prompt(
                    tool,
                    format!("写入受保护约束/执行配置文件 {path} (真实目标: {rel})"),
                    Risk::Medium,
                    project_doc_options(),
                ));
            }
            if matches!(
                ctx.permission_mode,
                PermissionMode::Auto | PermissionMode::BypassPermissions
            ) && tool != "fs.delete"
            {
                return Verdict::Allow;
            }
            if matches!(ctx.permission_mode, PermissionMode::BypassPermissions) {
                return Verdict::Allow;
            }
            Verdict::Ask(make_prompt(
                tool,
                format!("写入文件 {path}"),
                Risk::Medium,
                full_options(),
            ))
        }
        Err(e) => Verdict::Deny(format!("path not allowed: {e}")),
    }
}

fn extract_path(input: &Value) -> Option<&str> {
    input.get("path")?.as_str()
}

fn command_summary(input: &Value) -> String {
    match input
        .get("command")
        .or_else(|| input.get("cmd"))
        .and_then(Value::as_str)
    {
        Some(c) => format!("执行命令 {c}"),
        None => "执行命令".to_string(),
    }
}

fn network_summary(input: &Value) -> String {
    match input.get("url").and_then(Value::as_str) {
        Some(u) => format!("访问网络 {u}"),
        None => "访问网络".to_string(),
    }
}

fn full_options() -> Vec<PromptOption> {
    vec![
        PromptOption::AllowOnce,
        PromptOption::AllowAlways,
        PromptOption::DenyOnce,
        PromptOption::DenyAlways,
    ]
}

fn project_doc_options() -> Vec<PromptOption> {
    vec![
        PromptOption::AllowOnce,
        PromptOption::DenyOnce,
        PromptOption::DenyAlways,
    ]
}

fn next_prompt_id() -> String {
    format!("prompt-{}", PROMPT_ID.fetch_add(1, Ordering::Relaxed))
}

fn make_prompt(
    tool: &str,
    summary: String,
    risk: Risk,
    options: Vec<PromptOption>,
) -> PermissionPrompt {
    PermissionPrompt {
        id: next_prompt_id(),
        tool: tool.to_string(),
        summary,
        risk,
        options,
        preview: None,
    }
}

#[cfg(test)]
#[path = "builtin_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "builtin_shell_tests.rs"]
mod shell_tests;

#[cfg(test)]
#[path = "builtin_shell_adv_tests.rs"]
mod shell_adv_tests;
