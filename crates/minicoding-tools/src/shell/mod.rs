//! Shell 工具组（`shell.run` + `shell.background`/`shell.output`/`shell.kill`）。
//!
//! - `shell.run`：同步执行，等待完成返回输出；
//! - `shell.background`：异步 spawn，立即返回 `shell_id`；
//! - `shell.output`：非阻塞读取已累积的 stdout/stderr；
//! - `shell.kill`：终止后台 shell。
//!
//! 后台 shell 由 [`BackgroundShellStore`] 抽象管理（与 `TaskStore` 同构），
//! 默认实现 [`InMemoryBackgroundShellStore`] 持有 `tokio::sync::Mutex<HashMap>`。

mod background;
mod kill;
mod output;
mod run;

pub use background::{
    BackgroundShellStatus, BackgroundShellStore, InMemoryBackgroundShellStore, ShellBackground,
};
pub use kill::ShellKill;
pub use output::ShellOutput;
pub use run::ShellRun;

use minicoding_core::tool::ToolRegistry;
use std::sync::Arc;

/// 构造跨平台清空环境变量的 Shell 命令（Windows `cmd /C`，Unix `sh -c`），供 `shell.run` 与 `shell.background` 复用。
pub(crate) fn build_shell_command(command: &str, workdir: &str) -> tokio::process::Command {
    let mut cmd = if cfg!(windows) {
        let mut c = tokio::process::Command::new("cmd");
        c.arg("/C").arg(command);
        c
    } else {
        let mut c = tokio::process::Command::new("sh");
        c.arg("-c").arg(command);
        c
    };
    cmd.current_dir(workdir).env_clear();
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    cmd
}

/// 注册全部 shell 工具到 `registry`（`SideEffect::Command`，需经权限审批）。
///
/// `shell.background`/`output`/`kill` 共享一个 [`InMemoryBackgroundShellStore`]。
/// Runtime 若需自定义存储，可用各工具的 `new(store)` 构造后自行注册。
pub fn register_shell_tools(registry: &mut ToolRegistry) {
    let store: Arc<dyn BackgroundShellStore> = Arc::new(InMemoryBackgroundShellStore::new());
    registry.register(Arc::new(ShellRun::new()));
    registry.register(Arc::new(ShellBackground::new(store.clone())));
    registry.register(Arc::new(ShellOutput::new(store.clone())));
    registry.register(Arc::new(ShellKill::new(store)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_shell_tools_registers_all_four() {
        let mut registry = ToolRegistry::new();
        register_shell_tools(&mut registry);
        assert!(registry.get("shell.run").is_some());
        assert!(registry.get("shell.background").is_some());
        assert!(registry.get("shell.output").is_some());
        assert!(registry.get("shell.kill").is_some());
        assert_eq!(registry.len(), 4);
    }
}
