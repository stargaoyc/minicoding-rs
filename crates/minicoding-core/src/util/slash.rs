//! 斜杠命令解析（F3，TUI/CLI 共享）。
//!
//! 单一事实来源：命令名与参数形态在此定义，`minicoding-cli` 与
//! `minicoding-tui` 共用同一 [`parse`] 入口，避免前端各自漂移。
//! 纯函数、零 IO——解析与执行分离：前端拿到 [`SlashCommand`] 后按自身
//! 能力分派（不可达的能力诚实降级提示，见 TUI app.rs）。

use std::fmt;

/// 斜杠命令（解析产物）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCommand {
    /// `/help`：显示命令列表。
    Help,
    /// `/model [name]`：无参查看当前模型，带参切换模型。
    Model(Option<String>),
    /// `/status`：会话状态摘要。
    Status,
    /// `/tokens`：会话 token 计量。
    Tokens,
    /// `/clear`：清空显示（会话上下文不动）。
    Clear,
    /// `/undo [steps]`：回滚最近 `steps` 次文件改动 operation（缺省/非法值取 1）。
    Undo { steps: usize },
    /// `/plan`：切换 Plan 模式（CLI 另支持 `on|off|status` 子命令，由前端自行扩展）。
    PlanToggle,
    /// `/summary`：生成并展示会话摘要（TUI/CLI 支持，走 `Runtime::summarize_session`）。
    Summary,
    /// `/compact [focus]`：手动触发正交 V2 结构化压缩，可选指定保留重点。
    Compact(Option<String>),
    /// `/context`：展示 System / Tools / History / Watermark 空间占用透视。
    Context,
    /// `/steer <message>`：轮中实时纠偏，向正在执行的 turn 注入补充用户指令。
    Steer(String),
    /// `/rewind [steps]`：经独立 Shadow Git 检查点回溯代码与对话（默认 1 步）。
    Rewind { steps: usize },
    /// `/redo-rewind`：撤销最近一次 `/rewind`，恢复回溯前状态。
    RedoRewind,
    /// `/cost`：展示本会话累计 token、Prompt Cache 命中率与实时估算美元成本。
    Cost,
    /// 未识别的斜杠命令，携带命令名（`"/"` 单独输入时为空串）。
    Unknown(String),
}

impl fmt::Display for SlashCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Help => f.write_str("/help"),
            Self::Model(arg) => match arg {
                Some(name) => write!(f, "/model {name}"),
                None => f.write_str("/model"),
            },
            Self::Status => f.write_str("/status"),
            Self::Tokens => f.write_str("/tokens"),
            Self::Clear => f.write_str("/clear"),
            Self::Undo { steps } => write!(f, "/undo {steps}"),
            Self::PlanToggle => f.write_str("/plan"),
            Self::Summary => f.write_str("/summary"),
            Self::Compact(Some(focus)) => write!(f, "/compact {focus}"),
            Self::Compact(None) => f.write_str("/compact"),
            Self::Context => f.write_str("/context"),
            Self::Steer(msg) => write!(f, "/steer {msg}"),
            Self::Rewind { steps } => write!(f, "/rewind {steps}"),
            Self::RedoRewind => f.write_str("/redo-rewind"),
            Self::Cost => f.write_str("/cost"),
            Self::Unknown(name) => write!(f, "/{name}"),
        }
    }
}

/// 解析一行用户输入为斜杠命令。
///
/// - 返回 `None`：非斜杠输入（trim 后不以 `/` 开头），应作为普通消息发送；
/// - 前导/尾随空白容忍（先 trim，与 CLI REPL 行为一致）；
/// - 命令名区分大小写；多余参数忽略；
/// - `/undo` 的 steps 解析失败或缺省时取 1，解析值下限钳到 1（0 无语义）；
/// - `"/"` 或仅空白的斜杠输入返回 [`SlashCommand::Unknown`]（空命令名），
///   由前端给出反馈而非当作消息发送。
#[must_use]
pub fn parse(input: &str) -> Option<SlashCommand> {
    let trimmed = input.trim();
    let rest = trimmed.strip_prefix('/')?;
    let mut parts = rest.split_whitespace();
    match parts.next() {
        None => Some(SlashCommand::Unknown(String::new())),
        Some("help") => Some(SlashCommand::Help),
        Some("model") => Some(SlashCommand::Model(parts.next().map(str::to_owned))),
        Some("status") => Some(SlashCommand::Status),
        Some("tokens") => Some(SlashCommand::Tokens),
        Some("clear") => Some(SlashCommand::Clear),
        Some("undo") => {
            // 缺省/非法均取 1：宽容语义优于报错（与 REPL 快速回滚的使用直觉一致）
            let steps = parts
                .next()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(1)
                .max(1);
            Some(SlashCommand::Undo { steps })
        }
        Some("plan") => Some(SlashCommand::PlanToggle),
        Some("summary") => Some(SlashCommand::Summary),
        Some("compact") => {
            let focus = rest
                .strip_prefix("compact")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            Some(SlashCommand::Compact(focus))
        }
        Some("context") => Some(SlashCommand::Context),
        Some("steer") => {
            let msg = rest.strip_prefix("steer").map_or("", str::trim).to_owned();
            Some(SlashCommand::Steer(msg))
        }
        Some("rewind") => {
            let steps = parts
                .next()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(1)
                .max(1);
            Some(SlashCommand::Rewind { steps })
        }
        Some("redo-rewind") => Some(SlashCommand::RedoRewind),
        Some("cost") => Some(SlashCommand::Cost),
        Some(name) => Some(SlashCommand::Unknown(name.to_owned())),
    }
}

/// 终端前端（CLI REPL 与 TUI）共享的斜杠命令帮助行清单（单一事实来源）。
#[must_use]
pub fn help_lines() -> Vec<String> {
    vec![
        "可用命令：".to_string(),
        "  /help              显示此帮助".to_string(),
        "  /clear             清空显示（会话上下文保留）".to_string(),
        "  /tokens            本会话 token 计量".to_string(),
        "  /cost              累计 token、Prompt Cache 命中率与美元花费".to_string(),
        "  /context           上下文各部分 token 占用与高低水位透视".to_string(),
        "  /compact [focus]   主动触发正交 V2 结构化上下文压缩".to_string(),
        "  /steer <msg>       轮中纠偏（Web/TUI 实时注入运行中 turn；CLI 直接作为本轮补充指令发送）"
            .to_string(),
        "  /status            会话状态摘要".to_string(),
        "  /model [name]      查看/切换模型（缩小窗口自动预压缩）".to_string(),
        "  /mode [auto|default|plan]  切换权限模式（Auto 推荐：自动编辑+安全测试，保留黑名单与沙箱）"
            .to_string(),
        "  /plan [on|off|status] 切换或查询 Plan 模式".to_string(),
        "  /undo [steps]      经独立 Shadow Git 检查点撤销工作区文件改动"
            .to_string(),
        "  /rewind [steps]    经 Shadow Git 检查点回溯代码与对话".to_string(),
        "  /redo-rewind       撤销最近一次 /rewind".to_string(),
        "  /rename <标题>     重命名并锁定当前会话标题（防止自动摘要覆盖）".to_string(),
        "  /handoff [主题]    生成结构化交接快照写入 .minicoding/handoff/（供新会话/子代理无缝接续）"
            .to_string(),
        "  !<命令>            在当前工作目录直接运行本地 shell 命令（零 LLM token 消耗）".to_string(),
        "  /summary           生成会话摘要".to_string(),
        "其他输入作为提问发送给助手。Ctrl-C 中断/退出，Ctrl-D 退出。".to_string(),
    ]
}

/// 统一格式化 `/compact` 压缩结果摘要（CLI REPL 与 TUI 共用）。
#[must_use]
pub fn format_compact_summary(s: &crate::context::CompactionSummary) -> String {
    format!(
        "上下文压缩完成: {} -> {} tokens (masked={}, summarized={}, truncated={})",
        s.tokens_before, s.tokens_after, s.masked_count, s.summarized_count, s.truncated_count
    )
}

/// 统一格式化 `/context` 上下文空间占用透视（CLI REPL 与 TUI 共用）。
#[must_use]
pub fn format_context_breakdown(b: &crate::context::ContextBreakdown) -> String {
    format!(
        "上下文占用: used={} / window={} (high={} / low={} / free={}) | system={} tools={} history={} ({} msgs)",
        b.used_tokens(),
        b.context_window,
        b.high_watermark,
        b.low_watermark,
        b.free_until_compact(),
        b.system_tokens,
        b.tools_tokens,
        b.history_tokens,
        b.message_count
    )
}

/// 统一格式化 `/cost` 实时成本与缓存命中率（CLI REPL 与 TUI 共用）。
#[must_use]
pub fn format_cost_stats(s: &crate::provider::SessionCostStats) -> String {
    format!(
        "会话成本: ${:.4} | calls={} in={} out={} cache_read={} (Cache 命中率 {:.1}%)",
        s.total_cost_usd,
        s.llm_calls,
        s.input_tokens,
        s.output_tokens,
        s.cache_read_tokens,
        s.cache_hit_ratio_pct()
    )
}

/// 统一格式化 `/rewind` 检查点回溯报告（CLI REPL 与 TUI 共用）。
#[must_use]
pub fn format_rewind_report(rep: &crate::journal::RewindReport) -> String {
    format!(
        "已回溯至检查点 {} (tree={}, 保留 {} 条消息；可用 /redo-rewind 恢复)",
        rep.checkpoint_id,
        &rep.tree_sha[..rep.tree_sha.len().min(8)],
        rep.restored_message_count
    )
}

/// 统一格式化 `/redo-rewind` 恢复报告（CLI REPL 与 TUI 共用）。
#[must_use]
pub fn format_redo_rewind_report(rep: &crate::journal::RewindReport) -> String {
    format!(
        "已撤销回溯并恢复检查点 {} (tree={}, {} 条消息)",
        rep.checkpoint_id,
        &rep.tree_sha[..rep.tree_sha.len().min(8)],
        rep.restored_message_count
    )
}

/// 统一格式化 `/undo` 回滚报告（CLI REPL 与 TUI 共用）。
#[must_use]
pub fn format_undo_report(report: &crate::journal::UndoReport) -> String {
    use std::fmt::Write as _;
    let mut msg = format!(
        "已回滚 {} 条 operation（{} 文件恢复，{} 文件冲突）",
        report.undone_entries,
        report.restored_files.len(),
        report.failed_files.len()
    );
    if !report.failed_files.is_empty() {
        let _ = write!(
            msg,
            "；冲突未覆盖（C-28）：{}",
            report
                .failed_files
                .iter()
                .map(|(p, e)| format!("{p} ({e})"))
                .collect::<Vec<_>>()
                .join("; ")
        );
    }
    msg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_slash_input_returns_none() {
        assert_eq!(parse(""), None);
        assert_eq!(parse("hello"), None);
        assert_eq!(parse("  hello world "), None);
        // 斜杠在中间不算命令
        assert_eq!(parse("a/b"), None);
    }

    #[test]
    fn simple_commands_without_args() {
        assert_eq!(parse("/help"), Some(SlashCommand::Help));
        assert_eq!(parse("/status"), Some(SlashCommand::Status));
        assert_eq!(parse("/tokens"), Some(SlashCommand::Tokens));
        assert_eq!(parse("/clear"), Some(SlashCommand::Clear));
        assert_eq!(parse("/plan"), Some(SlashCommand::PlanToggle));
    }

    #[test]
    fn leading_and_trailing_whitespace_tolerated() {
        assert_eq!(parse("  /help"), Some(SlashCommand::Help));
        assert_eq!(parse("/help  "), Some(SlashCommand::Help));
        assert_eq!(parse("\t/status\n"), Some(SlashCommand::Status));
    }

    #[test]
    fn model_with_and_without_arg() {
        assert_eq!(parse("/model"), Some(SlashCommand::Model(None)));
        assert_eq!(
            parse("/model gpt-4o"),
            Some(SlashCommand::Model(Some("gpt-4o".to_string())))
        );
        // 多余参数忽略（取第一个 token，与 CLI 行为一致）
        assert_eq!(
            parse("/model claude extra"),
            Some(SlashCommand::Model(Some("claude".to_string())))
        );
    }

    #[test]
    fn undo_steps_default_one_and_clamped() {
        assert_eq!(parse("/undo"), Some(SlashCommand::Undo { steps: 1 }));
        assert_eq!(parse("/undo 3"), Some(SlashCommand::Undo { steps: 3 }));
        // 非法数字宽容回退 1
        assert_eq!(parse("/undo abc"), Some(SlashCommand::Undo { steps: 1 }));
        // 0 无语义，钳到 1
        assert_eq!(parse("/undo 0"), Some(SlashCommand::Undo { steps: 1 }));
        // usize 溢出同样回退 1
        assert_eq!(
            parse("/undo 99999999999999999999999"),
            Some(SlashCommand::Undo { steps: 1 })
        );
    }

    #[test]
    fn unknown_command_carries_name() {
        assert_eq!(
            parse("/foobar"),
            Some(SlashCommand::Unknown("foobar".to_string()))
        );
        // 带参数的未知命令只保留命令名
        assert_eq!(
            parse("/foo bar baz"),
            Some(SlashCommand::Unknown("foo".to_string()))
        );
    }

    #[test]
    fn bare_slash_is_unknown_empty() {
        assert_eq!(parse("/"), Some(SlashCommand::Unknown(String::new())));
        assert_eq!(parse("  /   "), Some(SlashCommand::Unknown(String::new())));
    }

    #[test]
    fn case_sensitive_names() {
        // 与既有 CLI 行为一致：命令名区分大小写
        assert_eq!(
            parse("/Help"),
            Some(SlashCommand::Unknown("Help".to_string()))
        );
    }

    #[test]
    fn extra_args_on_flag_commands_ignored() {
        assert_eq!(parse("/help me now"), Some(SlashCommand::Help));
        assert_eq!(parse("/clear all"), Some(SlashCommand::Clear));
        assert_eq!(parse("/plan on"), Some(SlashCommand::PlanToggle));
    }

    #[test]
    fn display_roundtrip_shape() {
        assert_eq!(SlashCommand::Help.to_string(), "/help");
        assert_eq!(
            SlashCommand::Model(Some("m".to_string())).to_string(),
            "/model m"
        );
        assert_eq!(SlashCommand::Model(None).to_string(), "/model");
        assert_eq!(SlashCommand::Undo { steps: 2 }.to_string(), "/undo 2");
        assert_eq!(SlashCommand::Unknown("x".to_string()).to_string(), "/x");
        assert_eq!(SlashCommand::Compact(None).to_string(), "/compact");
        assert_eq!(
            SlashCommand::Compact(Some("keep api".to_string())).to_string(),
            "/compact keep api"
        );
        assert_eq!(SlashCommand::Context.to_string(), "/context");
        assert_eq!(
            SlashCommand::Steer("fix types".to_string()).to_string(),
            "/steer fix types"
        );
    }

    #[test]
    fn compact_context_and_steer_commands_parse() {
        assert_eq!(parse("/compact"), Some(SlashCommand::Compact(None)));
        assert_eq!(
            parse("/compact preserve failing tests"),
            Some(SlashCommand::Compact(Some(
                "preserve failing tests".to_string()
            )))
        );
        assert_eq!(parse("/context"), Some(SlashCommand::Context));
        assert_eq!(
            parse("/steer focus on parser only"),
            Some(SlashCommand::Steer("focus on parser only".to_string()))
        );
    }
}
