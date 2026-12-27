//! 权限交互器实现（`PermissionPrompter`）。
//!
//! - [`NonInteractivePrompter`]：始终 `Deny`，CI/脚本的安全默认；
//! - [`AutoApprovePrompter`]：始终 `Allow`，`exec` 批量执行模式（显式意图 + 审计记录）；
//! - [`InteractivePrompter`]：stderr 打印风险摘要后从 stdin 读 `y/n` 确认；
//! - [`CallbackPrompter`]：闭包注入，供 M8 SDK 嵌入使用。
//!
//! 决策（`PermissionPolicy`）与交互（`Prompter`）分离，见 `docs/design.md` §9.1。

use minicoding_core::policy::{Decision, PermissionPrompt, PermissionPrompter};
use minicoding_core::provider::BoxFuture;

/// 非交互式交互器：始终拒绝。
///
/// 适用于 CI、脚本、无人值守场景，作为安全默认——任何副作用询问都不会被自动放行。
pub struct NonInteractivePrompter;

impl NonInteractivePrompter {
    /// 创建非交互式交互器。
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Default for NonInteractivePrompter {
    fn default() -> Self {
        Self::new()
    }
}

impl PermissionPrompter for NonInteractivePrompter {
    fn prompt(&self, _req: PermissionPrompt) -> BoxFuture<'_, Decision> {
        Box::pin(async move { Decision::Deny("non-interactive mode".to_string()) })
    }
}

/// 批量执行交互器：始终允许。
///
/// 供 `minicoding exec` 使用——用户显式声明"非交互批量执行"，策略层
/// （`BuiltinPolicy` + 沙箱策略）仍校验越界/黑名单（C-03），每次决策仍由
/// Runtime 落 `audit.log`（C-01 在实现层不被绕过）。
pub struct AutoApprovePrompter;

impl AutoApprovePrompter {
    /// 创建批量执行交互器。
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Default for AutoApprovePrompter {
    fn default() -> Self {
        Self::new()
    }
}

impl PermissionPrompter for AutoApprovePrompter {
    fn prompt(&self, _req: PermissionPrompt) -> BoxFuture<'_, Decision> {
        Box::pin(async move { Decision::Allow })
    }
}

/// 交互式交互器：stderr 提示后从 stdin 读取 `y/n` 确认。
///
/// stdin 为阻塞 IO，通过 `tokio::task::spawn_blocking` 包裹读取，避免阻塞
/// 异步运行时线程（AGENTS.md §2.4：阻塞调用包裹线程）。
pub struct InteractivePrompter;

impl InteractivePrompter {
    /// 创建交互式交互器。
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Default for InteractivePrompter {
    fn default() -> Self {
        Self::new()
    }
}

impl PermissionPrompter for InteractivePrompter {
    fn prompt(&self, req: PermissionPrompt) -> BoxFuture<'_, Decision> {
        Box::pin(async move {
            // prompt 提供 Always 选项时开放 `a` 键（始终允许/拒绝）。
            // Allow/Deny 选项独立判定——此前 `has_always` 把
            // DenyAlways 也当总开关，仅提供 DenyAlways 的受限 prompt（C-23
            // 类）仍显示 `[a]始终允许`，菜单承诺与 options 集不符；core 的
            //  折叠兜底使其无实害，但每次误按都多一次无谓审计告警。
            let allow_always_offered = req
                .options
                .contains(&minicoding_core::policy::PromptOption::AllowAlways);
            let deny_always_offered = req
                .options
                .contains(&minicoding_core::policy::PromptOption::DenyAlways);
            eprintln!(
                "[permission] {} (risk: {})",
                req.summary,
                minicoding_core::util::terminal::permission_risk_label(req.risk)
            );
            if let Some(ref diff) = req.preview {
                eprintln!("[permission diff preview]");
                for line in diff.lines() {
                    match minicoding_core::util::terminal::classify_diff_line(line) {
                        minicoding_core::util::terminal::DiffLineKind::Added => {
                            eprintln!("  \x1b[32m{line}\x1b[0m");
                        }
                        minicoding_core::util::terminal::DiffLineKind::Removed => {
                            eprintln!("  \x1b[31m{line}\x1b[0m");
                        }
                        minicoding_core::util::terminal::DiffLineKind::Hunk => {
                            eprintln!("  \x1b[36m{line}\x1b[0m");
                        }
                        minicoding_core::util::terminal::DiffLineKind::Context => {
                            eprintln!("  {line}");
                        }
                    }
                }
            }
            let hint = minicoding_core::util::terminal::permission_shortcuts_hint(&req.options);
            eprintln!("[permission] {hint}（Ctrl-C 取消）");
            // 监听 Ctrl-C：审批等待期间按 Ctrl-C 立即返回 Deny("interrupted by Ctrl-C")，不再卡死在 stdin read_line。
            let read_fut = async move {
                if allow_always_offered || deny_always_offered {
                    match tokio::task::spawn_blocking(move || {
                        read_ynad(allow_always_offered, deny_always_offered)
                    })
                    .await
                    {
                        Ok(Some(
                            d @ (Decision::Allow | Decision::AllowAlways | Decision::DenyAlways(_)),
                        )) => d,
                        _ => Decision::Deny("denied by user".to_string()),
                    }
                } else {
                    match tokio::task::spawn_blocking(read_yes_no).await {
                        Ok(true) => Decision::Allow,
                        Ok(false) => Decision::Deny("denied by user".to_string()),
                        Err(_) => Decision::Deny("prompter task failed".to_string()),
                    }
                }
            };
            tokio::select! {
                decision = read_fut => decision,
                sig = tokio::signal::ctrl_c() => {
                    if sig.is_ok() {
                        eprintln!("\n[permission] 已通过 Ctrl-C 取消本次权限确认");
                        Decision::Deny("interrupted by Ctrl-C".to_string())
                    } else {
                        Decision::Deny("denied by user".to_string())
                    }
                }
            }
        })
    }
}

/// 读取一行并解析 `y`/`a`/`n`/`N`：仅在实际开放对应选项时才返回 `AllowAlways` / `DenyAlways`
/// （确保 C-23 受保护文件与 `plan.exit` 等仅含 `DenyAlways` 的 prompt 能正确兑现大写 `N`）。
fn read_ynad(allow_always_offered: bool, deny_always_offered: bool) -> Option<Decision> {
    use std::io::BufRead;
    let mut line = String::new();
    let stdin = std::io::stdin();
    if stdin.lock().read_line(&mut line).is_err() {
        return None;
    }
    let trimmed = line.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "y" | "yes" => Some(Decision::Allow),
        "a" if allow_always_offered => Some(Decision::AllowAlways),
        _ if trimmed == "N" && deny_always_offered => {
            Some(Decision::DenyAlways("denied always by user".to_string()))
        }
        _ => Some(Decision::Deny("denied by user".to_string())),
    }
}

/// 从 stdin 读取一行并判定是否为肯定回答（`y`/`yes`，大小写不敏感）。
fn read_yes_no() -> bool {
    use std::io::BufRead;
    let mut line = String::new();
    let stdin = std::io::stdin();
    if stdin.lock().read_line(&mut line).is_err() {
        return false;
    }
    let trimmed = line.trim();
    trimmed.eq_ignore_ascii_case("y") || trimmed.eq_ignore_ascii_case("yes")
}

/// 闭包注入式交互器（供 M8 SDK 嵌入使用）。
///
/// SDK 调用方提供同步闭包 `Fn(PermissionPrompt) -> Decision`，由 `CallbackPrompter`
/// 在 `prompt` 调用时同步执行并通过 `BoxFuture` 包装返回。闭包捕获的上下文（如
/// GUI 事件循环、RPC 回调句柄）由调用方负责 `Send + Sync`。
///
/// 与 `InteractivePrompter` 的区别：`InteractivePrompter` 直接读 stdin，仅适用
/// CLI；`CallbackPrompter` 把交互方式交给嵌入方，便于 SDK 适配任意 UI/RPC 后端。
///
/// # 示例
///
/// ```
/// use minicoding_core::policy::{Decision, PermissionPrompter, PermissionPrompt, Risk};
/// use minicoding_core::policy::CallbackPrompter;
///
/// let prompter = CallbackPrompter::new(|_req| Decision::Allow);
/// # // 静态闭包满足 Send + Sync 要求
/// ```
pub struct CallbackPrompter<F>
where
    F: Fn(PermissionPrompt) -> Decision + Send + Sync,
{
    callback: F,
}

impl<F> CallbackPrompter<F>
where
    F: Fn(PermissionPrompt) -> Decision + Send + Sync,
{
    /// 创建闭包交互器。
    #[must_use]
    pub fn new(callback: F) -> Self {
        Self { callback }
    }
}

impl<F> PermissionPrompter for CallbackPrompter<F>
where
    F: Fn(PermissionPrompt) -> Decision + Send + Sync,
{
    fn prompt(&self, req: PermissionPrompt) -> BoxFuture<'_, Decision> {
        let decision = (self.callback)(req);
        Box::pin(async move { decision })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use minicoding_core::policy::{PromptOption, Risk};

    fn sample_prompt(tool: &str) -> PermissionPrompt {
        PermissionPrompt {
            id: "test".to_string(),
            tool: tool.to_string(),
            summary: "test summary".to_string(),
            risk: Risk::Medium,
            options: vec![PromptOption::AllowOnce, PromptOption::DenyOnce],
            preview: None,
        }
    }

    #[tokio::test]
    async fn callback_prompter_allow() {
        let prompter = CallbackPrompter::new(|_req| Decision::Allow);
        let decision = prompter.prompt(sample_prompt("fs.write")).await;
        assert_eq!(decision, Decision::Allow);
    }

    #[tokio::test]
    async fn callback_prompter_deny() {
        let prompter = CallbackPrompter::new(|req| Decision::Deny(format!("denied: {}", req.tool)));
        let decision = prompter.prompt(sample_prompt("shell.run")).await;
        assert_eq!(decision, Decision::Deny("denied: shell.run".to_string()));
    }

    #[tokio::test]
    async fn callback_prompter_inspects_request() {
        // 闭包可读取请求字段做风险感知决策
        let prompter = CallbackPrompter::new(|req| {
            if req.risk == Risk::High {
                Decision::Deny("high risk".to_string())
            } else {
                Decision::Allow
            }
        });
        let low = prompter
            .prompt(PermissionPrompt {
                id: "1".into(),
                tool: "fs.read".into(),
                summary: "low".into(),
                risk: Risk::Low,
                options: vec![PromptOption::AllowOnce],
                preview: None,
            })
            .await;
        assert_eq!(low, Decision::Allow);

        let high = prompter
            .prompt(PermissionPrompt {
                id: "2".into(),
                tool: "shell.run".into(),
                summary: "high".into(),
                risk: Risk::High,
                options: vec![PromptOption::AllowOnce],
                preview: None,
            })
            .await;
        assert_eq!(high, Decision::Deny("high risk".to_string()));
    }
}
