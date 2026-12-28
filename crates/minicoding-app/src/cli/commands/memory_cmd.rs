//! `minicoding memory list`/`read`/`clear` 子命令：查看与管理统一 SQLite 跨会话记忆（`state.db::auto_memories`）。

use anyhow::{Context, Result};
use camino::Utf8PathBuf;
use minicoding_store::AutoMemory;
use std::io::IsTerminal;

/// `memory` 子命令动作。
#[derive(clap::Subcommand, Debug)]
pub enum MemoryAction {
    /// 列出已保存的跨会话记忆条目。
    List,
    /// 打印记忆全文。
    Read,
    /// 清空跨会话记忆。
    Clear {
        /// 兼容旧旗标（历史 `long_term.md` 已统一迁入 SQLite 记忆池；一并清理遗留 `long_term.md`）。
        #[arg(long, default_value_t = false)]
        long_term: bool,
        /// 跳过二次确认（CI/脚本用）。
        #[arg(long, default_value_t = false)]
        force: bool,
    },
}

/// `memory` 顶层子命令。
#[derive(clap::Args, Debug)]
pub struct MemoryCommand {
    #[command(subcommand)]
    pub action: MemoryAction,
}

/// 执行 `memory` 子命令。
///
/// 不构建 `Runtime`、无需 API key——只做记忆存储 IO 与终端渲染。
///
/// # Errors
/// 记忆目录不可解析、读取/清空失败时返回错误。
pub fn run_memory_command(cmd: &MemoryCommand) -> Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async move { run_memory_command_async(cmd).await })
}

/// async 执行体（`tokio::runtime::block_on` 内运行，提供 tokio reactor）。
async fn run_memory_command_async(cmd: &MemoryCommand) -> Result<()> {
    match &cmd.action {
        MemoryAction::List => list_memory().await,
        MemoryAction::Read => read_memory().await,
        MemoryAction::Clear { long_term, force } => clear_memory(*long_term, *force).await,
    }
}

/// 记忆目录（与 `minicoding-memory` 默认一致：`MINICODING_HOME/memory`）。
fn memory_dir() -> Result<Utf8PathBuf> {
    minicoding_core::paths::memory_dir().context("无法确定记忆目录")
}

/// 构造与当前存储后端对齐的 `AutoMemory`（SQLite 后端优先读 `state.db::auto_memories`）。
fn open_auto_memory(dir: &camino::Utf8Path) -> AutoMemory {
    let backend = minicoding_core::config::load_config()
        .map_or(minicoding_store::StorageBundle::default_backend(), |c| {
            c.storage.backend
        });
    if let Ok(bundle) = minicoding_store::StorageBundle::open_default(backend)
        && let Some(sqlite) = bundle.sqlite_store()
    {
        return AutoMemory::with_sqlite(dir, sqlite);
    }
    AutoMemory::with_dir(dir)
}

/// 列出统一记忆正文。
async fn list_memory() -> Result<()> {
    let dir = memory_dir()?;
    let auto = open_auto_memory(&dir);
    let text = auto.load_rendered().await.context("读取记忆失败")?;
    println!("== memory (SQLite state.db::auto_memories) ==");
    if text.trim().is_empty() {
        println!("(空)");
    } else {
        println!("{text}");
    }
    Ok(())
}

/// 打印记忆全文（与 `list` 相同，语义更明确）。
async fn read_memory() -> Result<()> {
    list_memory().await
}

/// 清空统一记忆（`--long-term` 一并删除历史遗留 `long_term.md`）。
async fn clear_memory(long_term: bool, force: bool) -> Result<()> {
    let dir = memory_dir()?;
    let scope = if long_term {
        "统一记忆 + 历史 long_term.md"
    } else {
        "统一记忆"
    };
    if !force {
        let input = prompt_confirm(&format!("确认清空记忆（{scope}）？此操作不可恢复 [y/N]: "))?;
        if !input.trim().eq_ignore_ascii_case("y") {
            println!("已取消");
            return Ok(());
        }
    }

    let auto = open_auto_memory(&dir);
    auto.clear().await.context("清空记忆失败")?;
    println!("统一记忆已清空");

    if long_term {
        let legacy_path = dir.join("long_term.md");
        if std::fs::symlink_metadata(legacy_path.as_std_path())
            .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
        {
            let _ = std::fs::remove_file(legacy_path.as_std_path());
            println!("历史 long_term.md 已移除");
        }
    }
    Ok(())
}

/// 交互确认（stdin 非 TTY 时要求 `--force`）。
fn prompt_confirm(prompt: &str) -> Result<String> {
    use std::io::Write;
    if !std::io::stdin().is_terminal() {
        anyhow::bail!("stdin 非交互终端：请显式使用 --force 跳过确认");
    }
    print!("{prompt}");
    std::io::stdout().flush().ok();
    let mut buf = String::new();
    std::io::stdin().read_line(&mut buf)?;
    Ok(buf)
}
