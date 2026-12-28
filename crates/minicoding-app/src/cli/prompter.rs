//! CLI 原始终端免回车单键审批交互器（`SingleKeyInteractivePrompter`）。
//!
//! 解决 `minicoding_core::policy::InteractivePrompter` 使用阻塞 `stdin.read_line()` 的两处体验痛点：
//! 1. 按 `y` / `a` / `n` / `N` / `Esc` 立即生效，无需额外敲回车（对齐 Claude Code 终端手感）；
//! 2. 经 `CancelOnDrop(Arc<AtomicBool>)` + 50ms 非阻塞 `event::poll` 配合外层 `tokio::select!`，
//!    按 `Ctrl-C` 或外部取消时在 ≤50ms 内释放终端并由 RAII `RawModeGuard` 恢复 cooked 模式，
//!    绝不吃掉回到 REPL 后的下一次按键。
//!
//! 当禁用 `tui` feature（不编入 `crossterm`）或 `enable_raw_mode` 失败时，自动平滑回退到
//! `minicoding_core::policy::InteractivePrompter`。

use minicoding_core::policy::{Decision, PermissionPrompt, PermissionPrompter};
use minicoding_core::provider::BoxFuture;

/// CLI 免回车单键权限交互器。
#[derive(Debug, Default)]
pub struct SingleKeyInteractivePrompter;

impl SingleKeyInteractivePrompter {
    /// 创建单键权限交互器。
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(feature = "tui")]
mod raw_impl {
    use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
    use minicoding_core::policy::{Decision, PermissionPrompt, PromptOption};
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    /// RAII 终端原始模式守卫：任何返回路径或 panic 均无条件恢复 cooked 模式。
    struct RawModeGuard;

    impl Drop for RawModeGuard {
        fn drop(&mut self) {
            let _ = disable_raw_mode();
        }
    }

    /// RAII 取消传播守卫：外层 Future 被 `tokio::select!` 取消 Drop 时置位停止阻塞轮询线程。
    pub(super) struct CancelOnDrop(pub(super) Arc<AtomicBool>);

    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    pub(super) fn render_prompt_banner(req: &PermissionPrompt) {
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
        eprint!("[permission] {hint}（免回车直按 / Esc 或 Ctrl-C 拒绝）: ");
        let _ = std::io::stderr().flush();
    }

    /// 阻塞线程池内执行 50ms 轮询单键读取；若终端不支持 raw mode 返回 `None` 供调用方回退。
    pub(super) fn read_single_key_blocking(
        options: &[PromptOption],
        abort_flag: &AtomicBool,
    ) -> Option<Decision> {
        let allow_always = options.contains(&PromptOption::AllowAlways);
        let deny_always = options.contains(&PromptOption::DenyAlways);

        if enable_raw_mode().is_err() {
            return None;
        }
        let raw_guard = RawModeGuard;

        loop {
            if abort_flag.load(Ordering::SeqCst) {
                return Some(Decision::Deny("turn cancelled".to_string()));
            }
            match event::poll(Duration::from_millis(50)) {
                Ok(true) => {
                    let Ok(ev) = event::read() else {
                        return Some(Decision::Deny("stdin read error".to_string()));
                    };
                    let Event::Key(key) = ev else {
                        continue;
                    };
                    if key.kind != KeyEventKind::Press {
                        continue;
                    }
                    if key.modifiers.contains(KeyModifiers::CONTROL)
                        && matches!(key.code, KeyCode::Char('c' | 'C'))
                    {
                        drop(raw_guard);
                        eprintln!("\n[permission] 已通过 Ctrl-C 取消本次权限确认");
                        return Some(Decision::Deny("interrupted by Ctrl-C".to_string()));
                    }
                    match key.code {
                        KeyCode::Char('y' | 'Y') => {
                            drop(raw_guard);
                            eprintln!("y");
                            return Some(Decision::Allow);
                        }
                        KeyCode::Char('a' | 'A') if allow_always => {
                            drop(raw_guard);
                            eprintln!("a");
                            return Some(Decision::AllowAlways);
                        }
                        KeyCode::Char('N') if deny_always => {
                            drop(raw_guard);
                            eprintln!("N");
                            return Some(Decision::DenyAlways("denied by user".to_string()));
                        }
                        KeyCode::Char('n')
                            if key.modifiers.contains(KeyModifiers::SHIFT) && deny_always =>
                        {
                            drop(raw_guard);
                            eprintln!("N");
                            return Some(Decision::DenyAlways("denied by user".to_string()));
                        }
                        KeyCode::Char('n' | 'N') | KeyCode::Esc => {
                            drop(raw_guard);
                            eprintln!("n");
                            return Some(Decision::Deny("denied by user".to_string()));
                        }
                        _ => {}
                    }
                }
                Ok(false) => {}
                Err(_) => return None,
            }
        }
    }
}

/// 进程级终端审批互斥锁：防止并发只读询问（如多条并行 `ui.ask`）同时开启 raw mode 争抢按键与交错打印。
static PROMPT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

impl PermissionPrompter for SingleKeyInteractivePrompter {
    fn prompt(&self, req: PermissionPrompt) -> BoxFuture<'_, Decision> {
        #[cfg(feature = "tui")]
        {
            Box::pin(async move {
                use std::sync::Arc;
                use std::sync::atomic::AtomicBool;

                let _prompt_guard = PROMPT_LOCK.lock().await;
                raw_impl::render_prompt_banner(&req);
                let abort_flag = Arc::new(AtomicBool::new(false));
                let _cancel_guard = raw_impl::CancelOnDrop(Arc::clone(&abort_flag));
                let options = req.options.clone();
                let res = tokio::task::spawn_blocking(move || {
                    raw_impl::read_single_key_blocking(&options, &abort_flag)
                })
                .await;

                match res {
                    Ok(Some(decision)) => decision,
                    Ok(None) => {
                        // Raw mode 不可用时平滑回退到标准行读取交互器
                        eprintln!();
                        minicoding_core::policy::InteractivePrompter::new()
                            .prompt(req)
                            .await
                    }
                    Err(_) => Decision::Deny("prompter task failed".to_string()),
                }
            })
        }

        #[cfg(not(feature = "tui"))]
        {
            Box::pin(async move {
                let _prompt_guard = PROMPT_LOCK.lock().await;
                minicoding_core::policy::InteractivePrompter::new()
                    .prompt(req)
                    .await
            })
        }
    }
}
