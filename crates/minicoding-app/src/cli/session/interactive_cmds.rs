//! CLI 交互 REPL 命令处理器（自 `interactive.rs` 拆分，控制单文件体积）：
//! - `/plan`、`/mode`、`/undo`、`/status`、`/tokens`、`/help`；
//! - `!<cmd>`：在当前工作目录直通执行本地 shell 命令（零 LLM token 消耗）；
//! - `/handoff [topic]`：生成结构化交接快照落盘至 `.minicoding/handoff/<topic>.md`（防符号链接，C-03）。

use super::{DIM, GREEN, RED, YELLOW};
use minicoding_core::policy::PermissionMode;
use minicoding_core::runtime::Runtime;
use minicoding_core::util::{slash, terminal};

/// 处理 `/plan` 命令（`on|off|status`）。
pub(super) async fn handle_plan_command(rt: &Runtime, sub: Option<&str>) {
    let controller = rt.plan_controller();
    let snap = controller.snapshot().await;
    match sub {
        None | Some("on") => {
            if snap.mode == PermissionMode::Plan {
                anstream::eprintln!("{DIM}已在 Plan 模式{DIM:#}");
                return;
            }
            controller.set_mode(PermissionMode::Plan).await;
            anstream::eprintln!("{YELLOW}已切换到 Plan 模式：副作用工具被硬门拒绝{YELLOW:#}");
        }
        Some("off") => {
            if snap.mode == PermissionMode::Default {
                anstream::eprintln!("{DIM}已处于 Default 模式{DIM:#}");
                return;
            }
            controller.set_mode(PermissionMode::Default).await;
            anstream::eprintln!("{GREEN}已切换到 Default 模式{GREEN:#}");
        }
        Some("status") => {
            anstream::eprintln!("{DIM}当前权限模式：{:?}{DIM:#}", snap.mode);
        }
        Some(other) => {
            anstream::eprintln!(
                "{RED}未知子命令: /plan {other}（用法：/plan [on|off|status]）{RED:#}"
            );
        }
    }
}

/// 处理 `/mode [auto|default|plan]`：一键在三主档间切换，平衡安全与审批效率。
pub(super) async fn handle_mode_command(rt: &Runtime, sub: Option<&str>) {
    let controller = rt.plan_controller();
    let current = controller.snapshot().await.mode;
    match sub.map(str::to_ascii_lowercase).as_deref() {
        None | Some("status") => {
            anstream::eprintln!(
                "{DIM}当前权限模式：{current:?}（可选：/mode auto | /mode default | /mode plan）{DIM:#}"
            );
        }
        Some("auto") => {
            controller.set_mode(PermissionMode::Auto).await;
            anstream::eprintln!(
                "{GREEN}已切换到 Auto 模式：工作区编辑与安全本地测试自动放行（L0 黑名单、受保护文件与 OS 沙箱持续生效）{GREEN:#}"
            );
        }
        Some("default") => {
            controller.set_mode(PermissionMode::Default).await;
            anstream::eprintln!(
                "{GREEN}已切换到 Default 模式：所有写入与命令均需逐次审批{GREEN:#}"
            );
        }
        Some("plan") => {
            controller.set_mode(PermissionMode::Plan).await;
            anstream::eprintln!("{YELLOW}已切换到 Plan 模式：严格只读规划{YELLOW:#}");
        }
        Some(other) => {
            anstream::eprintln!("{RED}未知权限模式: {other}（可选：auto | default | plan）{RED:#}");
        }
    }
}

/// 处理 `/undo` 命令（统一走 `Runtime::undo_workspace`，含 C-28 审计）。
pub(super) async fn handle_undo_command(rt: &Runtime, steps: usize) {
    match rt.undo_workspace(steps).await {
        Ok(report) => {
            anstream::eprintln!("{GREEN}{}{GREEN:#}", slash::format_undo_report(&report));
            for path in &report.restored_files {
                anstream::eprintln!("{DIM}  恢复：{path}{DIM:#}");
            }
            for (path, reason) in &report.failed_files {
                anstream::eprintln!("{RED}  冲突：{path}（{reason}）{RED:#}");
            }
        }
        Err(e) => {
            anstream::eprintln!("{RED}/undo 失败：{e}{RED:#}");
        }
    }
}

/// 打印 REPL 帮助（复用 `minicoding_core::util::slash::help_lines` 单一事实来源）。
pub(super) fn print_help() {
    for line in slash::help_lines() {
        anstream::eprintln!("{DIM}{line}{DIM:#}");
    }
}

/// `/status`：会话状态摘要（复用 `minicoding_core::util::terminal::format_session_status`）。
pub(super) async fn handle_status_command(rt: &Runtime, session_tokens: usize, turn_count: usize) {
    let snap = rt.plan_controller().snapshot().await;
    let model = rt.model();
    let workdir = rt.workspace_snapshot().workdir;
    let cost = rt.cost_stats();
    let summary = terminal::format_session_status(
        &model,
        workdir.as_str(),
        snap.mode,
        &format!("{:?}", rt.turn_phase()),
        cost.total_cost_usd,
        cost.cache_hit_ratio_pct(),
        &rt.session().id,
    );
    anstream::eprintln!("{DIM}{summary}{DIM:#}");
    print_tokens(rt, session_tokens, turn_count);
}

/// `/tokens`：会话级 token 计量输出（复用 `minicoding_core::util::terminal::format_tokens_summary`）。
pub(super) fn print_tokens(rt: &Runtime, session_tokens: usize, turn_count: usize) {
    let ctx = rt.context();
    let msg = terminal::format_tokens_summary(
        ctx.message_count(),
        ctx.token_count(),
        (turn_count > 0).then_some(session_tokens),
        (turn_count > 0).then_some(turn_count),
    );
    anstream::eprintln!("{DIM}{msg}{DIM:#}");
}

/// `!<命令>`：在当前会话工作目录直接运行用户本地 shell 命令（零 LLM token 消耗）。
pub(super) async fn handle_bang_command(rt: &Runtime, raw_cmd: &str) {
    let cmd_str = raw_cmd.trim();
    if cmd_str.is_empty() {
        anstream::eprintln!("{DIM}用法: !<命令>（例：!git status 或 !cargo check）{DIM:#}");
        return;
    }
    let workdir = rt.workspace_snapshot().workdir;
    let mut cmd = if cfg!(windows) {
        let mut c = tokio::process::Command::new("cmd");
        c.args(["/C", cmd_str]);
        c
    } else {
        let mut c = tokio::process::Command::new("sh");
        c.args(["-c", cmd_str]);
        c
    };
    cmd.current_dir(workdir.as_std_path());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            anstream::eprintln!("{RED}执行本地命令失败: {e}{RED:#}");
            return;
        }
    };
    tokio::select! {
        res = child.wait() => {
            match res {
                Ok(status) if status.success() => {}
                Ok(status) => {
                    anstream::eprintln!(
                        "{YELLOW}[!cmd 退出码: {}]{YELLOW:#}",
                        status.code().unwrap_or(-1)
                    );
                }
                Err(e) => {
                    anstream::eprintln!("{RED}等待本地命令失败: {e}{RED:#}");
                }
            }
        }
        _ = tokio::signal::ctrl_c() => {
            let _ = child.start_kill();
            anstream::eprintln!("{DIM}（已中断本地命令）{DIM:#}");
        }
    }
}

/// 规范化 `/handoff [topic]` 文件名 slug（仅保留 ASCII 字母/数字/`_`/`-`，最长 48 字符，防路径穿越）。
fn sanitize_handoff_slug(raw: &str) -> String {
    let slug: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "latest".to_string()
    } else {
        trimmed.chars().take(48).collect()
    }
}

/// `/handoff [topic]`：生成结构化交接文档并写入 `<workdir>/.minicoding/handoff/<topic>.md`（供新会话或子代理无缝接续，抗长会话上下文腐化）。
pub(super) async fn handle_handoff_command(rt: &Runtime, raw_topic: &str) {
    let slug = sanitize_handoff_slug(raw_topic);
    let workdir = rt.workspace_snapshot().workdir;
    let minicoding_dir = workdir.join(".minicoding");
    let handoff_dir = minicoding_dir.join("handoff");
    let target = handoff_dir.join(format!("{slug}.md"));

    // C-03：拒绝 `.minicoding`、`handoff` 目录或目标文件为符号链接。
    for check_path in [&minicoding_dir, &handoff_dir, &target] {
        if std::fs::symlink_metadata(check_path.as_std_path())
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            anstream::eprintln!("{RED}/handoff 拒绝写入符号链接路径: {check_path}{RED:#}");
            return;
        }
    }

    let summary = match rt.summarize_session().await {
        Ok(Some(s)) => s,
        Ok(None) => "(当前会话尚无消息可摘要)".to_string(),
        Err(e) => {
            anstream::eprintln!("{YELLOW}摘要生成失败，仍写入基础交接元信息: {e}{YELLOW:#}");
            "(摘要生成失败)".to_string()
        }
    };
    let b = rt.context_breakdown().await;
    let cost = rt.cost_stats();
    let ts = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let safe_summary = minicoding_core::policy::redact(&summary);
    let body = format!(
        "# Session Handoff ({slug})\n\n\
         - Session: `{}`\n\
         - Model: `{}`\n\
         - Updated: `{ts}`\n\
         - Context: {} / {} tokens ({} msgs) · Cost: ${:.4}\n\n\
         ## Structured Summary\n\n\
         {safe_summary}\n",
        rt.session().id,
        rt.model(),
        b.used_tokens(),
        b.context_window,
        b.message_count,
        cost.total_cost_usd,
    );

    if let Err(e) = std::fs::create_dir_all(handoff_dir.as_std_path()) {
        anstream::eprintln!("{RED}/handoff 创建目录失败: {e}{RED:#}");
        return;
    }
    if let Err(e) = minicoding_core::util::write_private(target.as_std_path(), body.as_bytes()) {
        anstream::eprintln!("{RED}/handoff 写入失败: {e}{RED:#}");
        return;
    }
    anstream::eprintln!("{GREEN}交接快照已写入: {target}{GREEN:#}");
    anstream::eprintln!(
        "{DIM}提示：后续新会话可通过 `@.minicoding/handoff/{slug}.md` 接续，子代理也会自动只读加载此交接上下文。{DIM:#}"
    );
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn sanitize_handoff_slug_prevents_traversal_and_defaults_to_latest() {
        assert_eq!(sanitize_handoff_slug(""), "latest");
        assert_eq!(sanitize_handoff_slug("   ///  "), "latest");
        assert_eq!(sanitize_handoff_slug("../Auth Fix!"), "auth-fix");
        assert_eq!(sanitize_handoff_slug("PR_42-review"), "pr_42-review");
        assert!(sanitize_handoff_slug(&"a".repeat(100)).len() <= 48);
    }
}
