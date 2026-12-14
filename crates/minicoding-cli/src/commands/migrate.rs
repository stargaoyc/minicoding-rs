//! `minicoding migrate-storage` 子命令：将历史 JSONL 会话、事件流、快照与审计日志
//! 一次性幂等迁移至单库 SQLite WAL (`state.db`)。

use anyhow::{Context, Result};
use camino::Utf8PathBuf;
use clap::Args;

/// `migrate-storage` 子命令参数。
#[derive(Args, Debug)]
pub struct MigrateStorageCommand {
    /// 源 JSONL 会话目录（默认 `~/.minicoding/sessions`）。
    #[arg(long)]
    pub sessions_dir: Option<Utf8PathBuf>,

    /// 源审计日志路径（默认 `~/.minicoding/audit.log`）。
    #[arg(long)]
    pub audit_log: Option<Utf8PathBuf>,

    /// 目标 SQLite 数据库路径（默认 `~/.minicoding/state.db`）。
    #[arg(long)]
    pub db: Option<Utf8PathBuf>,
}

/// 执行 JSONL -> SQLite 迁移。
///
/// # Errors
/// 路径解析失败、未启用 `sqlite` feature 或数据库写入失败时返回错误。
pub fn run_migrate_storage_command(cmd: &MigrateStorageCommand) -> Result<()> {
    let sessions_dir = match &cmd.sessions_dir {
        Some(p) => p.clone(),
        None => minicoding_core::paths::sessions_dir().context("无法确定 sessions 目录")?,
    };
    let audit_log = match &cmd.audit_log {
        Some(p) => p.clone(),
        None => minicoding_core::paths::audit_log_path().context("无法确定 audit.log 路径")?,
    };
    let db_path = match &cmd.db {
        Some(p) => p.clone(),
        None => minicoding_core::paths::state_db_path().context("无法确定 state.db 路径")?,
    };

    #[cfg(feature = "sqlite")]
    {
        let store = minicoding_storage::SqliteStore::open(&db_path)
            .with_context(|| format!("打开 SQLite 数据库失败: {db_path}"))?;
        let report = minicoding_storage::migrate_jsonl_to_sqlite(
            &sessions_dir,
            Some(&audit_log),
            &store,
        )
        .context("JSONL -> SQLite 迁移失败")?;

        println!("迁移完成: {db_path}");
        println!("  会话数:     {}", report.sessions_migrated);
        println!("  消息数:     {}", report.messages_migrated);
        println!("  事件数:     {}", report.events_migrated);
        println!("  快照数:     {}", report.snapshots_migrated);
        println!("  审计记录:   {}", report.audit_records_migrated);
        if report.skipped_corrupted_lines > 0 {
            println!("  跳过坏行:   {}", report.skipped_corrupted_lines);
        }
        println!("提示: 在 ~/.minicoding/config.toml 中设置 [storage] backend = \"sqlite\" 即可启用。");
        Ok(())
    }

    #[cfg(not(feature = "sqlite"))]
    {
        let _ = (sessions_dir, audit_log, db_path);
        anyhow::bail!(
            "当前二进制未启用 `sqlite` feature。请使用 `cargo build -p minicoding-cli --features sqlite` 重新编译后执行迁移。"
        );
    }
}
