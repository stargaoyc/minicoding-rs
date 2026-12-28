//! 交互 REPL 会话模式（`--session`）。
//!
//! 基于 `rustyline` 的行编辑循环：`read_line` → `run_turn` → 渲染 → 循环。
//!
//! - 斜杠命令：`/quit`/`/exit` 退出、`/help` 帮助、`/plan` 切换 Plan 模式
//!   、`/undo` 回滚最近一次文件改动 operation（`file-undo`
//!   feature）；空行跳过。
//! - Ctrl-C：在提示符处连续两次退出；在 turn 运行时取消当前回合（graceful stop，
//!   C-13：已落盘消息不丢失）。
//! - Ctrl-D（EOF）：退出。
//!
//! 终端模式说明：readline 期间终端处于 raw 模式，Ctrl-C 作为字节 0x03 被
//! rustyline 捕获为 `Interrupted`（不产生 SIGINT）；turn 运行期间终端回到
//! cooked 模式，Ctrl-C 产生 SIGINT 由 `tokio::signal::ctrl_c` 捕获并调用
//! `rt.cancel()`。两条路径互不干扰。
//!
//! 事件渲染订阅 `EventBus`：token 实时写 stdout（复用单次模式逻辑），工具调用 /
//! 权限请求 / 失败摘要写 stderr，保持 stdout 干净以承载 LLM 回复。

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anstyle::{AnsiColor, Color, Style};
use minicoding_core::model::{ToolContent, TurnOutcome, UserInput};
use minicoding_core::policy::PermissionMode;
use minicoding_core::runtime::{Event, Runtime};
use minicoding_core::util::slash::{self, SlashCommand};
use minicoding_core::util::terminal;
use rustyline::completion::{Completer, Pair};
use rustyline::error::ReadlineError;
use rustyline::history::DefaultHistory;
use rustyline::{
    Cmd, ConditionalEventHandler, Context as RlContext, Editor, Event as RlEvent, EventContext,
    EventHandler, Helper, KeyCode as RlKeyCode, KeyEvent as RlKeyEvent, Modifiers as RlModifiers,
    RepeatCount,
};
use tokio::sync::broadcast::error::RecvError;

/// `Shift+Tab` 快捷键处理器：置位模式切换标志并立即退出当前 `readline` 以切档并刷新动态提示符。
struct ShiftTabModeToggle {
    flag: Arc<AtomicBool>,
}

impl ConditionalEventHandler for ShiftTabModeToggle {
    fn handle(
        &self,
        _evt: &RlEvent,
        _n: RepeatCount,
        _positive: bool,
        _ctx: &EventContext,
    ) -> Option<Cmd> {
        self.flag.store(true, Ordering::SeqCst);
        Some(Cmd::Interrupt)
    }
}

/// 渲染任务等待 `TurnEnd` 的超时。
///
/// `run_turn` 在 `Finished`/`Interrupted`/`Failed`/超时路径均 emit `TurnEnd`
/// （已补发 Failed/Err 路径）；保留 500ms 超时兜底防御未来回归
/// 与事件订阅 Lagged 场景（注记）。
const RENDER_FLUSH_TIMEOUT: Duration = Duration::from_millis(500);

/// 工具结果预览的最大字符数。
const PREVIEW_MAX: usize = 80;

/// dim 文本样式（工具调用 / 状态行）。
const DIM: Style = Style::new().dimmed();
/// 红色样式（失败）。
const RED: Style = Style::new().fg_color(Some(Color::Ansi(AnsiColor::Red)));
/// 绿色样式（成功）。
const GREEN: Style = Style::new().fg_color(Some(Color::Ansi(AnsiColor::Green)));
/// 黄色样式（Plan 模式 / 提醒）。
const YELLOW: Style = Style::new().fg_color(Some(Color::Ansi(AnsiColor::Yellow)));

/// 启动时打印模式说明与操作提示。
fn print_welcome_banner(mode: PermissionMode) {
    let mode_tag = match mode {
        PermissionMode::Plan => "plan（只读规划）",
        PermissionMode::Auto => "auto（工作区自动编辑+安全测试）",
        PermissionMode::Default => "default（逐次审批；可用 `/mode auto` 减少弹窗）",
        PermissionMode::BypassPermissions => "bypass（容器全自动）",
    };
    anstream::eprintln!(
        "{DIM}minicoding 交互会话 · 模式: {mode_tag} · Shift+Tab 切 Plan/Auto · `\\` 或 ``` 多行 · `@文件` 补全 · `/help` 帮助{DIM:#}"
    );
}

/// 计算上下文占用百分比（安全除零并钳位至 `0..=100`）。
fn context_usage_pct(b: &minicoding_core::context::ContextBreakdown) -> usize {
    b.used_tokens()
        .saturating_mul(100)
        .checked_div(b.context_window)
        .map_or(0, |v| v.min(100))
}

/// 构造动态 REPL 提示符（含当前模式与上下文水位百分比）。
async fn build_dynamic_prompt(rt: &Runtime) -> String {
    let snap = rt.plan_controller().snapshot().await;
    let mode_short = match snap.mode {
        PermissionMode::Plan => "plan",
        PermissionMode::Auto => "auto",
        PermissionMode::Default => "default",
        PermissionMode::BypassPermissions => "bypass",
    };
    let b = rt.context_breakdown().await;
    let pct = context_usage_pct(&b);
    format!("minicoding [{mode_short} {pct}%]> ")
}

/// 规范化多行输入：将末尾续行符 `\` + 换行还原为普通换行，保留真实多行内容。
fn normalize_multiline_input(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n");
    let mut out = String::with_capacity(normalized.len());
    for (idx, line) in normalized.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if let Some(stripped) = line.strip_suffix('\\') {
            out.push_str(stripped);
        } else {
            out.push_str(line);
        }
    }
    out
}

/// 判断输入是否尚不完整（支持末尾 `\` 续行与未闭合的三反引号 ```` ``` ```` 代码块，方便粘贴报错栈与多行代码）。
fn is_incomplete_multiline(input: &str) -> bool {
    let trimmed_end = input.trim_end_matches('\r');
    if trimmed_end.ends_with('\\') && !trimmed_end.ends_with("\\\\") {
        return true;
    }
    let fence_count = input
        .lines()
        .filter(|l| l.trim_start().starts_with("```"))
        .count();
    fence_count % 2 == 1
}

/// 运行交互 REPL 会话。
///
/// 返回退出码：0 正常退出，1 初始化 / IO 致命错误。
pub async fn run_interactive_session(rt: &Runtime) -> i32 {
    run_interactive_inner(rt).await
}

#[allow(clippy::too_many_lines)] // REPL 循环线性展开，拆分降低可读性
async fn run_interactive_inner(rt: &Runtime) -> i32 {
    let shift_tab_toggle = Arc::new(AtomicBool::new(false));
    let mut rl = match Editor::<AtFileHelper, DefaultHistory>::new() {
        Ok(mut rl) => {
            rl.set_helper(Some(AtFileHelper {
                workdir: rt.workspace_snapshot().workdir,
            }));
            rl.bind_sequence(
                RlKeyEvent(RlKeyCode::BackTab, RlModifiers::NONE),
                EventHandler::Conditional(Box::new(ShiftTabModeToggle {
                    flag: Arc::clone(&shift_tab_toggle),
                })),
            );
            rl
        }
        Err(e) => {
            eprintln!("初始化行编辑器失败: {e}");
            return 1;
        }
    };

    // 复用共享有界 0600 历史工具加载持久化输入历史（与 TUI 共享 `terminal` 模块）。
    let history_path = minicoding_core::paths::minicoding_home()
        .map(|h| h.join("cli-history.txt"))
        .ok();
    let mut persisted_history: Vec<String> = history_path.as_ref().map_or_else(Vec::new, |p| {
        terminal::load_input_history(p, terminal::INPUT_HISTORY_LIMIT)
    });
    for entry in &persisted_history {
        let _ = rl.add_history_entry(entry);
    }

    // 启动时展示当前模式与快捷指引（帮助新用户了解 Plan / Auto / Default 三档区别）。
    let snap = rt.plan_controller().snapshot().await;
    if snap.mode == PermissionMode::Plan {
        anstream::eprintln!(
            "{YELLOW}Plan 模式已激活：副作用工具被硬门拒绝，调 plan.exit 后进入执行阶段{YELLOW:#}"
        );
    }
    print_welcome_banner(snap.mode);

    // 会话累计 token：run_one_turn 返回 assistant metadata.tokens
    let mut session_tokens: usize = 0;
    let mut turn_count: usize = 0;
    let mut consecutive_ctrlc: u8 = 0;

    loop {
        if let Some(helper) = rl.helper_mut() {
            helper.workdir = rt.workspace_snapshot().workdir;
        }
        let prompt_str = build_dynamic_prompt(rt).await;
        let line = match rl.readline(&prompt_str) {
            Ok(line) => line,
            Err(ReadlineError::Eof) => break,
            Err(ReadlineError::Interrupted) => {
                if shift_tab_toggle.swap(false, Ordering::SeqCst) {
                    let current = rt.plan_controller().snapshot().await.mode;
                    let next = if current == PermissionMode::Plan {
                        PermissionMode::Auto
                    } else {
                        PermissionMode::Plan
                    };
                    rt.plan_controller().set_mode(next).await;
                    match next {
                        PermissionMode::Auto => anstream::eprintln!(
                            "{GREEN}[Shift+Tab] 已切换至 Auto 模式（工作区内编辑与安全测试自动放行）{GREEN:#}"
                        ),
                        PermissionMode::Plan => anstream::eprintln!(
                            "{YELLOW}[Shift+Tab] 已切换至 Plan 模式（只读规划硬门）{YELLOW:#}"
                        ),
                        _ => {}
                    }
                    continue;
                }
                // 提示符处 Ctrl-C：连续两次退出，否则继续
                consecutive_ctrlc = consecutive_ctrlc.saturating_add(1);
                if consecutive_ctrlc >= 2 {
                    anstream::eprintln!("{DIM}（再次 Ctrl-C，退出）{DIM:#}");
                    break;
                }
                anstream::eprintln!("{DIM}（Ctrl-C 取消当前输入；再按一次退出）{DIM:#}");
                continue;
            }
            Err(e) => {
                eprintln!("读取输入失败: {e}");
                break;
            }
        };

        consecutive_ctrlc = 0;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // 斜杠命令分派（F3：解析下沉 `core::util::slash` 共享，
        // TUI/CLI 单一事实来源）。`/quit`、`/exit`（退出语义）与 `/plan`
        // 的 `on|off|status` 子命令不在共享 parser 语义内，保留 CLI 原生处理。
        if let Some(cmd) = trimmed.strip_prefix('/') {
            let name = cmd.split_whitespace().next().unwrap_or("");
            if matches!(name, "quit" | "exit") {
                break;
            }
            if name == "plan" {
                handle_plan_command(rt, cmd.split_whitespace().nth(1)).await;
                continue;
            }
            if name == "mode" {
                handle_mode_command(rt, cmd.split_whitespace().nth(1)).await;
                continue;
            }
            if name == "auto" {
                handle_mode_command(rt, Some("auto")).await;
                continue;
            }
            if name == "rename" {
                let raw_title = cmd.strip_prefix("rename").map_or("", str::trim);
                if raw_title.is_empty() {
                    anstream::eprintln!("{DIM}用法: /rename <新会话标题>{DIM:#}");
                } else {
                    match rt.set_session_title(raw_title).await {
                        Ok(title) => {
                            anstream::eprintln!("{GREEN}会话已重命名并锁定：{title}{GREEN:#}");
                        }
                        Err(e) => anstream::eprintln!("{RED}/rename 失败: {e}{RED:#}"),
                    }
                }
                continue;
            }
            match slash::parse(trimmed) {
                Some(SlashCommand::Help) => print_help(),
                Some(SlashCommand::Model(Some(m))) => {
                    rt.set_model_and_compact(&m).await;
                    anstream::eprintln!("{GREEN}模型已切换（会话级）：{m}{GREEN:#}");
                }
                Some(SlashCommand::Model(None)) => {
                    anstream::eprintln!("{DIM}当前模型：{}{DIM:#}", rt.model());
                }
                Some(SlashCommand::Status) => {
                    handle_status_command(rt, session_tokens, turn_count).await;
                }
                Some(SlashCommand::Tokens) => print_tokens(rt, session_tokens, turn_count),
                Some(SlashCommand::Clear) => {
                    // 软清屏：仅清终端显示，会话上下文保留（清上下文需
                    // ContextManager 截断 API，暂未提供）
                    anstream::eprint!("\x1b[2J\x1b[H");
                    anstream::eprintln!("{DIM}已清屏（会话上下文保留）{DIM:#}");
                }
                Some(SlashCommand::Undo { steps }) => handle_undo_command(rt, steps).await,
                // 行为保持：裸 "/" 此前静默跳过
                Some(SlashCommand::Unknown(name)) if name.is_empty() => {}
                Some(SlashCommand::Unknown(name)) => {
                    anstream::eprintln!("{RED}未知命令: /{name}（help 查看可用命令）{RED:#}");
                }
                // `/plan` 已在上方原生处理，parser 的 PlanToggle 分支不可达；
                // 显式展开以应对 parser 未来扩展
                Some(SlashCommand::PlanToggle) => handle_plan_command(rt, None).await,
                // /summary 生成并展示会话摘要（跨会话恢复的写入侧）
                Some(SlashCommand::Summary) => match rt.summarize_session().await {
                    Ok(Some(summary)) => {
                        anstream::eprintln!("{GREEN}会话摘要已生成并落盘：{GREEN:#}");
                        anstream::eprintln!("{DIM}{summary}{DIM:#}");
                    }
                    Ok(None) => {
                        anstream::eprintln!("{DIM}会话无消息或摘要未注入，无摘要可生成{DIM:#}");
                    }
                    Err(e) => anstream::eprintln!("{RED}会话摘要生成失败: {e}{RED:#}"),
                },
                Some(SlashCommand::Compact(focus)) => match rt.compact_context(focus).await {
                    Ok(summary) => {
                        anstream::eprintln!(
                            "{GREEN}{}{GREEN:#}",
                            slash::format_compact_summary(&summary)
                        );
                    }
                    Err(e) => anstream::eprintln!("{RED}/compact 失败: {e}{RED:#}"),
                },
                Some(SlashCommand::Context) => {
                    let b = rt.context_breakdown().await;
                    anstream::eprintln!("{DIM}{}{DIM:#}", slash::format_context_breakdown(&b));
                }
                Some(SlashCommand::Steer(msg)) => {
                    if msg.is_empty() {
                        anstream::eprintln!(
                            "{DIM}用法: /steer <补充纠偏指令>（Web/TUI 支持运行中实时注入；CLI 直接作为本轮补充指令发送）{DIM:#}"
                        );
                    } else {
                        anstream::eprintln!(
                            "{DIM}[提示] CLI REPL 仅在回合间隙接收输入，已直接作为本轮补充指令发送（实时轮中纠偏请使用 Web/TUI）{DIM:#}"
                        );
                        let expanded = expand_at_refs(&msg, &rt.workdir().await);
                        let used = run_one_turn(rt, expanded).await;
                        session_tokens += used;
                        turn_count += 1;
                    }
                }
                Some(SlashCommand::Rewind { steps }) => {
                    match rt
                        .rewind_checkpoint(steps, minicoding_core::journal::RewindMode::Both)
                        .await
                    {
                        Ok(rep) => {
                            anstream::eprintln!(
                                "{GREEN}{}{GREEN:#}",
                                slash::format_rewind_report(&rep)
                            );
                        }
                        Err(e) => anstream::eprintln!("{RED}/rewind 失败: {e}{RED:#}"),
                    }
                }
                Some(SlashCommand::RedoRewind) => match rt.redo_rewind_checkpoint().await {
                    Ok(rep) => {
                        anstream::eprintln!(
                            "{GREEN}{}{GREEN:#}",
                            slash::format_redo_rewind_report(&rep)
                        );
                    }
                    Err(e) => anstream::eprintln!("{RED}/redo-rewind 失败: {e}{RED:#}"),
                },
                Some(SlashCommand::Cost) => {
                    let s = rt.cost_stats();
                    anstream::eprintln!("{DIM}{}{DIM:#}", slash::format_cost_stats(&s));
                }
                None => {}
            }
            continue;
        }

        let _ = rl.add_history_entry(&line);
        if let Some(ref hist_path) = history_path
            && persisted_history.last().is_none_or(|prev| prev != &line)
        {
            persisted_history.push(line.clone());
            if persisted_history.len() > terminal::INPUT_HISTORY_LIMIT {
                let overflow = persisted_history.len() - terminal::INPUT_HISTORY_LIMIT;
                persisted_history.drain(..overflow);
            }
            let _ = terminal::save_input_history(
                hist_path,
                &persisted_history,
                terminal::INPUT_HISTORY_LIMIT,
            );
        }
        // 规范化多行输入并展开 @文件引用注入：正文保留原 token，文件内容以 <file_ref> 边界附于尾部
        let normalized_line = normalize_multiline_input(&line);
        let expanded = expand_at_refs(&normalized_line, &rt.workdir().await);
        let used = run_one_turn(rt, expanded).await;
        session_tokens += used;
        turn_count += 1;
    }

    // 会话退出前生成摘要——`SessionSummarizer`
    // 在 Runtime 构造时已注入，但此前无任何调用方，index.json.summary 恒为
    // None（特性"建成未通车"）。best-effort：失败不影响正常退出。
    // 返回 `Ok(Some(summary))` 供 `/summary` 命令展示；退出路径忽略内容。
    if let Err(e) = rt.summarize_session().await {
        tracing::warn!(error = %e, "session summary generation failed (best-effort)");
    }

    anstream::eprintln!("{DIM}再见{DIM:#}");
    0
}

/// 处理 `/plan` 命令。
///
/// - `/plan` 或 `/plan on`：切换到 Plan 模式（只读强制）；
/// - `/plan off`：切换回 Default 模式；
/// - `/plan status`：查询当前模式。
///
/// 切换走 `PlanModeController::set_mode`（与 `plan.exit` 工具的 `exit_plan` 不同：
/// `set_mode` 不校验当前模式，CLI 显式切换；不重置 `allowed_prompts` 缓存）。
async fn handle_plan_command(rt: &Runtime, sub: Option<&str>) {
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

/// 处理 `/mode [auto|default|plan]`：允许用户一键在三主档间切换，平衡安全与审批效率。
async fn handle_mode_command(rt: &Runtime, sub: Option<&str>) {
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

/// 处理 `/undo` 命令（统一走 `Runtime::undo_workspace`，自动涵盖内存账本与 Shadow Git 回退 + C-28 审计）。
async fn handle_undo_command(rt: &Runtime, steps: usize) {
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
fn print_help() {
    for line in slash::help_lines() {
        anstream::eprintln!("{DIM}{line}{DIM:#}");
    }
}

/// 运行单轮对话，附带事件渲染与 Ctrl-C 取消。
async fn run_one_turn(rt: &Runtime, line: String) -> usize {
    // 返回值：本 turn 消耗 token（assistant metadata.tokens）
    let mut rx = rt.events().subscribe();

    // 渲染任务：消费事件流直到 `TurnEnd` 或通道关闭。
    // stdout 经 StreamingMarkdownRenderer 渲染标题/加粗/代码块语法着色；stderr 写工具/权限摘要。
    let render_task = tokio::spawn(async move {
        let mut md = super::markdown::StreamingMarkdownRenderer::new();
        let mut in_reasoning = false;
        loop {
            match rx.recv().await {
                Ok(Event::Token(text)) => {
                    let stdout = std::io::stdout();
                    let mut lock = stdout.lock();
                    if in_reasoning {
                        let _ = writeln!(lock);
                        in_reasoning = false;
                    }
                    md.push(&text, &mut lock);
                }
                // reasoning 增量以暗色渲染，并在切换回正文 Token 时自动换行分隔。
                Ok(Event::ReasoningDelta(text)) => {
                    let stdout = std::io::stdout();
                    let mut lock = stdout.lock();
                    md.flush(&mut lock);
                    in_reasoning = true;
                    let _ = write!(lock, "{DIM}{text}{DIM:#}");
                    let _ = lock.flush();
                }
                Ok(Event::ToolCallStarted { tool, .. }) => {
                    let stdout = std::io::stdout();
                    let mut lock = stdout.lock();
                    md.flush(&mut lock);
                    drop(lock);
                    anstream::eprintln!();
                    anstream::eprintln!("{DIM}[工具调用: {tool}]{DIM:#}");
                }
                Ok(Event::ToolCallFinished { result, .. }) => {
                    let preview = summarize_content(&result.content);
                    if result.is_error {
                        anstream::eprintln!("{RED}[失败: {preview}]{RED:#}");
                    } else {
                        anstream::eprintln!("{GREEN}[完成: {preview}]{GREEN:#}");
                    }
                }
                Ok(Event::PermissionRequested { summary, .. }) => {
                    anstream::eprintln!("{DIM}[权限请求] {summary}{DIM:#}");
                }
                Ok(Event::PermissionModeChanged { from, to }) => {
                    anstream::eprintln!("{YELLOW}[权限模式切换] {from:?} → {to:?}{YELLOW:#}");
                }
                Ok(Event::LlmRetrying {
                    attempt,
                    max_retries,
                    delay_ms,
                    reason,
                }) => {
                    let secs = delay_ms.div_ceil(1000).max(1);
                    anstream::eprintln!(
                        "\n{YELLOW}[限流/重试] {secs}s 后进行第 {attempt}/{max_retries} 次自动重试（{reason}）{YELLOW:#}"
                    );
                }
                Ok(Event::TurnEnd { .. }) | Err(RecvError::Closed) => {
                    let stdout = std::io::stdout();
                    let mut lock = stdout.lock();
                    md.flush(&mut lock);
                    break;
                }
                Ok(_) | Err(RecvError::Lagged(_)) => {}
            }
        }
    });

    // Ctrl-C 处理：turn 运行时（cooked 模式）SIGINT → 取消当前回合。
    // C-13：已落盘消息不丢失，run_turn 返回 Interrupted。
    let cancel_token = rt.cancel_token();
    let ctrl_c_task = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            cancel_token.cancel();
        }
    });

    let user_input = UserInput::from_text(line);
    let result = rt.run_turn(user_input).await;

    ctrl_c_task.abort();

    // 等待渲染任务刷完：正常路径由 TurnEnd 退出；Failed 路径不 emit TurnEnd，靠超时兜底。
    let _ = tokio::time::timeout(RENDER_FLUSH_TIMEOUT, render_task).await;

    render_turn_outcome(rt, result).await
}

/// 渲染单轮结束后的紧凑状态摘要（tokens / 上下文占用 / Prompt Cache 命中率 / 累计费用）。
async fn render_turn_outcome(
    rt: &Runtime,
    result: Result<TurnOutcome, minicoding_core::model::RuntimeError>,
) -> usize {
    match result {
        Ok(TurnOutcome::Finished(msg) | TurnOutcome::Interrupted(msg)) => {
            if !msg.text().is_empty() {
                println!();
            }
            let used = msg.metadata.tokens.unwrap_or(0);
            let cost = rt.cost_stats();
            let b = rt.context_breakdown().await;
            let ctx_pct = context_usage_pct(&b);
            if used > 0 || cost.llm_calls > 0 {
                anstream::eprintln!(
                    "{DIM}tokens(+{used}) · ctx {ctx_pct}% · cache {:.0}% · ${:.4}{DIM:#}",
                    cost.cache_hit_ratio_pct(),
                    cost.total_cost_usd
                );
            }
            used
        }
        Ok(TurnOutcome::Failed(e)) => {
            println!();
            anstream::eprintln!("{RED}错误: {e}{RED:#}");
            0
        }
        Err(e) => {
            println!();
            anstream::eprintln!("{RED}运行时错误: {e}{RED:#}");
            0
        }
    }
}

/// 将 `ToolContent` 压缩为单行预览（折叠换行、截断过长内容）。
fn summarize_content(content: &ToolContent) -> String {
    let raw = match content {
        ToolContent::Text(s) => s.clone(),
        ToolContent::Json(v) => v.to_string(),
        ToolContent::Image { mime, .. } => return format!("<image/{mime}>"),
        ToolContent::Mixed(parts) => parts
            .iter()
            .map(summarize_content)
            .collect::<Vec<_>>()
            .join(" | "),
    };
    let one_line: String = raw.lines().map(str::trim).collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= PREVIEW_MAX {
        one_line
    } else {
        let truncated: String = one_line.chars().take(PREVIEW_MAX).collect();
        format!("{truncated}…")
    }
}

/// `/status`：会话状态摘要（复用 `minicoding_core::util::terminal::format_session_status`）。
async fn handle_status_command(rt: &Runtime, session_tokens: usize, turn_count: usize) {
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
fn print_tokens(rt: &Runtime, session_tokens: usize, turn_count: usize) {
    let ctx = rt.context();
    let msg = terminal::format_tokens_summary(
        ctx.message_count(),
        ctx.token_count(),
        (turn_count > 0).then_some(session_tokens),
        (turn_count > 0).then_some(turn_count),
    );
    anstream::eprintln!("{DIM}{msg}{DIM:#}");
}

// ==================== @文件引用（遗留：对标 CC @path）====================

/// `@路径` 自动补全 Helper（Tab 触发）：补全光标前最后一个未闭合的
/// `@` token 之后的相对路径（基于会话真实工作目录，含目录并追加 `/`）。
struct AtFileHelper {
    workdir: camino::Utf8PathBuf,
}

impl Completer for AtFileHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &RlContext<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let before = &line[..pos];
        let Some(at) = before.rfind('@') else {
            return Ok((pos, Vec::new()));
        };
        // '@' 之后到光标之间不能有空白（否则不是进行中的路径 token）
        let prefix = &before[at + 1..];
        if prefix.contains(char::is_whitespace) {
            return Ok((pos, Vec::new()));
        }
        let workdir = self.workdir.as_std_path();

        // prefix 拆 (目录部分, 文件名前缀)；拒绝逃出工作区的绝对路径或 `..` 目录段
        let (dir_rel, name_prefix) = match prefix.rfind('/') {
            Some(i) => (&prefix[..=i], &prefix[i + 1..]),
            None => ("", prefix),
        };
        let scan_dir = if dir_rel.is_empty() {
            workdir.to_path_buf()
        } else {
            let Ok(resolved) = minicoding_core::policy::resolve_under(&self.workdir, dir_rel)
            else {
                return Ok((pos, Vec::new()));
            };
            resolved.into_std_path_buf()
        };
        let mut candidates = Vec::new();
        let Ok(entries) = std::fs::read_dir(&scan_dir) else {
            return Ok((pos, Vec::new()));
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(name_prefix) || name.starts_with('.') {
                continue;
            }
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            candidates.push(Pair {
                display: format!("{}{}", name, if is_dir { "/" } else { "" }),
                replacement: format!("{dir_rel}{name}{}", if is_dir { "/" } else { "" }),
            });
        }
        candidates.sort_by(|a, b| a.replacement.cmp(&b.replacement));
        Ok((at + 1, candidates))
    }
}

impl rustyline::hint::Hinter for AtFileHelper {
    type Hint = String;
}
impl rustyline::highlight::Highlighter for AtFileHelper {}
impl rustyline::validate::Validator for AtFileHelper {
    fn validate(
        &self,
        ctx: &mut rustyline::validate::ValidationContext<'_>,
    ) -> rustyline::Result<rustyline::validate::ValidationResult> {
        if is_incomplete_multiline(ctx.input()) {
            Ok(rustyline::validate::ValidationResult::Incomplete)
        } else {
            Ok(rustyline::validate::ValidationResult::Valid(None))
        }
    }
}
impl Helper for AtFileHelper {}

/// 展开用户输入中的 `@相对路径` 引用（遗留：对标 CC @file）。
///
/// 每个 `@path` token（至空白结束；支持引号包裹 `"@a b.txt"`）在 workdir 内
/// 经 `resolve_under` 校验后读取内容，以 `<file_ref path>` 边界附加到消息尾部
/// （单文件 32KiB 截断）；越界/读取失败替换为错误占位提示，不静默丢弃。
/// 原始 token 从正文移除，保持提问简洁。
#[must_use]
fn expand_at_refs(line: &str, workdir: &camino::Utf8PathBuf) -> String {
    use minicoding_core::policy::resolve_under;

    const MAX_FILE_BYTES: usize = 32 * 1024;
    use std::fmt::Write as _;
    let mut body = line.to_string();
    let mut attachments = String::new();

    // 简易 tokenizer：优先匹配引号包裹的 "@..."，再匹配裸 @非空白+
    let mut out = String::new();
    let bytes: Vec<char> = body.chars().collect();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == '@' && (i == 0 || bytes[i - 1].is_whitespace()) {
            // 收集 token 至空白
            let start = i;
            let mut j = i + 1;
            while j < bytes.len() && !bytes[j].is_whitespace() {
                j += 1;
            }
            let path_ref: String = bytes[start + 1..j].iter().collect();
            i = j;
            if path_ref.is_empty() {
                out.push('@');
                continue;
            }
            let safe_path_attr = minicoding_core::util::sanitize_xml_attr(&path_ref);
            match resolve_under(workdir, &path_ref) {
                Ok(abs) => match read_at_ref_bounded(abs.as_std_path(), MAX_FILE_BYTES) {
                    Ok((raw_text, total_bytes, truncated)) => {
                        // C-04：敏感文件经统一脱敏再注入提示与会话转录。
                        let safe_text = if minicoding_core::policy::is_sensitive_path(&abs) {
                            minicoding_core::policy::redact(&raw_text)
                        } else {
                            raw_text
                        };
                        let content = if truncated {
                            format!("{safe_text}\n…[截断，共 {total_bytes} 字节]")
                        } else {
                            safe_text
                        };
                        // C-05：对注入正文的闭合标签做大小写不敏感转义，防止文件内容逃逸 `<file_ref>` 数据边界。
                        let bounded_content =
                            minicoding_core::util::escape_closing_tag_ci(&content, "</file_ref>");
                        let _ = write!(
                            attachments,
                            "\n<file_ref path=\"{safe_path_attr}\">\n{bounded_content}\n</file_ref>"
                        );
                    }
                    Err(e) => {
                        let safe_err = minicoding_core::util::sanitize_xml_attr(&e.to_string());
                        let _ = write!(
                            attachments,
                            "\n<file_ref path=\"{safe_path_attr}\" error=\"读取失败: {safe_err}\" />"
                        );
                    }
                },
                Err(e) => {
                    let safe_err = minicoding_core::util::sanitize_xml_attr(&e.to_string());
                    let _ = write!(
                        attachments,
                        "\n<file_ref path=\"{safe_path_attr}\" error=\"路径越界或不存在: {safe_err}\" />"
                    );
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    drop(bytes);
    body = out.trim_end().to_string();
    if attachments.is_empty() {
        body
    } else {
        format!("{body}\n{attachments}")
    }
}

/// 有界流式读取 `@path` 目标文件（最多读取 `max_bytes + 1` 字节，防大文件 OOM），
/// 并在 UTF-8 字符边界处安全截断，避免多字节中文末尾出现乱码。
fn read_at_ref_bounded(
    path: &std::path::Path,
    max_bytes: usize,
) -> std::io::Result<(String, u64, bool)> {
    use std::io::Read as _;
    let file = std::fs::File::open(path)?;
    let total_bytes = file.metadata().map_or(0, |m| m.len());
    let mut buf = Vec::with_capacity(max_bytes.min(32 * 1024) + 1);
    file.take(max_bytes as u64 + 1).read_to_end(&mut buf)?;
    let truncated = buf.len() > max_bytes;
    if truncated {
        buf.truncate(max_bytes);
        let valid_len = minicoding_core::util::trim_incomplete_utf8_tail_len(&buf, true);
        buf.truncate(valid_len);
    }
    Ok((
        String::from_utf8_lossy(&buf).into_owned(),
        total_bytes.max(buf.len() as u64),
        truncated,
    ))
}
