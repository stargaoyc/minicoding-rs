//! `minicoding session list`/`delete` 子命令。
//!
//! 直接复用 `JsonlStorage` 的同步方法（`list_sessions_sync`/`delete_session_sync`），
//! 不构建 `Runtime`，无需 API key——子命令只做存储 IO 与终端渲染。
//!
//! ## 输出格式
//!
//! `list` 输出表格（无 TTY 时降级为 tab 分隔，便于脚本管道）：
//! ```text
//! SESSION ID                          CREATED              MESSAGES  LAST ACTIVITY
//! 01HXXXXXXXXXXXXXXXXXXXXXXXXXXX      2026-08-01 12:00:00        42  2026-08-01 12:05:33
//! ```
//!
//! `delete <id>` 删除会话文件 + 索引项，原文件不可恢复（不进回收站）。

use std::io::IsTerminal;

use anyhow::{Context, Result};
use minicoding_store::StorageBundle;
use time::format_description::well_known::Rfc3339;

/// `session` 子命令动作。
#[derive(clap::Subcommand, Debug)]
pub enum SessionAction {
    /// 列出最近会话（默认按最近活动倒序显示前 20 条，可用 `--limit` 或 `--all` 调整）。
    List {
        /// 最多展示条数（默认 20；传 `--all` 显示全部）。
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// 显示全部历史会话（忽略 `--limit`）。
        #[arg(long)]
        all: bool,
    },
    /// 删除指定会话（原文件不可恢复）。
    Delete {
        /// 待删除会话 ID。
        id: String,
    },
    /// 清理早于指定天数的历史会话（支持 `--dry-run` 预览）。
    Prune {
        /// 保留最近天数（默认清理 30 天前未活动的会话）。
        #[arg(long, default_value_t = 30)]
        days: u64,
        /// 仅预览待清理会话，不执行实际删除。
        #[arg(long)]
        dry_run: bool,
    },
    /// 将指定会话导出为 JSONL 或 Markdown（JSONL 作为只读迁移导入 + 导出格式保留）。
    Export {
        /// 待导出会话 ID。
        id: String,
        /// 导出格式：`jsonl`（默认）或 `md`。
        #[arg(long, default_value = "jsonl")]
        format: String,
        /// 可选输出文件路径（省略时打印到 stdout）。
        #[arg(long, short = 'o')]
        output: Option<camino::Utf8PathBuf>,
    },
}

/// `session` 顶层子命令。
#[derive(clap::Args, Debug)]
pub struct SessionCommand {
    #[command(subcommand)]
    pub action: SessionAction,
}

/// 执行 `session` 子命令（按 `config.storage.backend` 自动支持 JSONL 与 SQLite）。
///
/// # Errors
/// 存储后端打开失败、列表/删除失败时返回错误。
pub fn run_session_command(cmd: &SessionCommand) -> Result<()> {
    let backend = minicoding_core::config::load_config()
        .map_or(StorageBundle::default_backend(), |c| c.storage.backend);
    let bundle = StorageBundle::open_default(backend).context("初始化会话存储后端失败")?;
    match &cmd.action {
        SessionAction::List { limit, all } => list_sessions(&bundle, *limit, *all),
        SessionAction::Delete { id } => delete_session(&bundle, id),
        SessionAction::Prune { days, dry_run } => prune_sessions(&bundle, *days, *dry_run),
        SessionAction::Export { id, format, output } => {
            export_session(&bundle, id, format, output.as_deref())
        }
    }
}

/// 列出会话并按最近活动倒序渲染（主后端为 SQLite 时同时合并只读历史 JSONL 会话，保持与 Server/resume 一致）。
fn list_sessions(storage: &StorageBundle, limit: usize, all: bool) -> Result<()> {
    let mut metas = storage.list_sessions_sync().context("列出会话失败")?;
    if storage.backend() == minicoding_core::config::StorageBackend::Sqlite
        && let Ok(legacy) = StorageBundle::open_legacy_jsonl_readonly()
        && let Ok(legacy_metas) = legacy.list_sessions_sync()
    {
        let existing: std::collections::HashSet<String> =
            metas.iter().map(|m| m.id.clone()).collect();
        for m in legacy_metas {
            if !existing.contains(&m.id) {
                metas.push(m);
            }
        }
    }
    // 按最近活动倒序（最新在最前），便于用户快速找到近期会话。
    metas.sort_by_key(|m| std::cmp::Reverse(m.last_message_at));

    if metas.is_empty() {
        println!("（暂无会话）");
        return Ok(());
    }

    let total = metas.len();
    let visible = if all || limit == 0 || total <= limit {
        &metas[..]
    } else {
        &metas[..limit]
    };

    if std::io::stdout().is_terminal() {
        // TTY：表格头部 + 对齐列
        println!(
            "{:<38}  {:<19}  {:>8}  {:<19}",
            "SESSION ID", "CREATED", "MESSAGES", "LAST ACTIVITY"
        );
        println!("{}", "-".repeat(86));
        for m in visible {
            println!(
                "{:<38}  {:<19}  {:>8}  {:<19}",
                m.id,
                fmt_short(&m.created_at),
                m.message_count,
                fmt_short(&m.last_message_at),
            );
        }
        println!();
        if visible.len() < total {
            println!(
                "显示最近 {} 个会话（共 {} 个；使用 `--all` 或 `--limit <N>` 查看更多）",
                visible.len(),
                total
            );
        } else {
            println!("共 {total} 个会话");
        }
    } else {
        // 非 TTY：tab 分隔，便于 awk/jq 处理
        for m in visible {
            println!(
                "{}\t{}\t{}\t{}",
                m.id,
                m.created_at.format(&Rfc3339).unwrap_or_default(),
                m.message_count,
                m.last_message_at.format(&Rfc3339).unwrap_or_default(),
            );
        }
    }
    Ok(())
}

/// 清理早于指定天数的历史会话（SQLite 原子清理，支持 `--dry-run` 预览）。
fn prune_sessions(storage: &StorageBundle, days: u64, dry_run: bool) -> Result<()> {
    let pruned = storage
        .prune_sessions_older_than_sync(days, dry_run)
        .with_context(|| format!("清理超过 {days} 天的历史会话失败"))?;
    if pruned.is_empty() {
        println!("无可清理会话（没有早于 {days} 天前未活动的 SQLite 会话）");
    } else if dry_run {
        println!(
            "[dry-run] 发现 {} 个超过 {days} 天未活动的会话将被清理：",
            pruned.len()
        );
        for id in &pruned {
            println!("  {id}");
        }
    } else {
        println!("已清理 {} 个超过 {days} 天未活动的会话", pruned.len());
    }
    Ok(())
}

/// 删除会话（同时清理消息、事件流与快照）。
fn delete_session(storage: &StorageBundle, id: &str) -> Result<()> {
    storage
        .delete_session_sync(&id.to_string())
        .with_context(|| format!("删除会话 {id} 失败"))?;
    println!("已删除会话 {id}");
    Ok(())
}

/// 将会话导出为 JSONL 或 Markdown（主库无记录时自动从只读历史 JSONL 目录兜底读取）。
fn export_session(
    storage: &StorageBundle,
    id: &str,
    format: &str,
    output: Option<&camino::Utf8Path>,
) -> Result<()> {
    let sid = id.to_string();
    let mut messages = storage
        .load_messages_sync(&sid)
        .with_context(|| format!("读取会话 {id} 消息失败"))?;
    if messages.is_empty()
        && storage.backend() == minicoding_core::config::StorageBackend::Sqlite
        && let Ok(legacy) = StorageBundle::open_legacy_jsonl_readonly()
        && let Ok(legacy_msgs) = legacy.load_messages_sync(&sid)
    {
        messages = legacy_msgs;
    }
    if messages.is_empty() {
        anyhow::bail!("会话 {id} 不存在或无消息可导出");
    }
    let rendered = match format.trim().to_ascii_lowercase().as_str() {
        "jsonl" => minicoding_store::export_session_jsonl(&messages),
        "md" | "markdown" => {
            let created_at = messages
                .first()
                .map_or_else(time::OffsetDateTime::now_utc, |m| m.created_at);
            let last_message_at = messages.last().map_or(created_at, |m| m.created_at);
            let meta = minicoding_core::storage::SessionListItem {
                id: sid,
                created_at,
                message_count: messages.len(),
                last_message_at,
                summary: None,
            };
            minicoding_store::export_session_md(&messages, &meta)
        }
        other => anyhow::bail!("不支持的导出格式 `{other}`（可选: jsonl | md）"),
    };
    if let Some(path) = output {
        minicoding_core::util::write_private(path.as_std_path(), rendered.as_bytes())
            .with_context(|| format!("写入导出文件失败: {path}"))?;
        println!("已导出会话 {id} ({format}) -> {path}");
    } else {
        print!("{rendered}");
    }
    Ok(())
}

/// 格式化为 `YYYY-MM-DD HH:MM:SS`（UTC，带 `Z` 后缀）。
///
/// 不依赖 `time` 的 `local-offset` feature（该 feature 在多线程下需 unsafe），
/// 统一显示 UTC，用户可通过 `TZ` 环境变量在 shell 层做时区转换。
fn fmt_short(t: &time::OffsetDateTime) -> String {
    use time::macros::format_description;
    let fmt = format_description!("[year]-[month]-[day] [hour]:[minute]:[second]Z");
    t.format(fmt).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use minicoding_core::model::{Message, SessionId};
    use minicoding_core::storage::Storage;
    use minicoding_store::JsonlStorage;
    use tempfile::TempDir;
    use time::OffsetDateTime;
    use time::macros::format_description;

    fn setup_storage() -> (TempDir, JsonlStorage) {
        let dir = TempDir::new().expect("tempdir");
        let storage = JsonlStorage::new(
            camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8"),
        );
        (dir, storage)
    }

    #[tokio::test]
    async fn list_returns_appended_sessions() {
        let (_dir, storage) = setup_storage();
        let id_a: SessionId = "01AAA00000000000000000000".to_string();
        let id_b: SessionId = "01BBB00000000000000000000".to_string();
        storage
            .append(&id_a, &Message::user_text("a"))
            .await
            .unwrap();
        storage
            .append(&id_b, &Message::user_text("b"))
            .await
            .unwrap();
        let mut metas = storage.list_sessions_sync().unwrap();
        // 按 last_message_at 倒序，与 list_sessions 一致
        metas.sort_by_key(|m| std::cmp::Reverse(m.last_message_at));
        assert_eq!(metas.len(), 2);
        assert!(metas.iter().any(|m| m.id == id_a));
        assert!(metas.iter().any(|m| m.id == id_b));
    }

    #[test]
    fn delete_removes_session_file_and_index_entry() {
        let (_dir, storage) = setup_storage();
        let id: SessionId = "01DEL00000000000000000000".to_string();
        // 同步写入：用 fork_session_sync 复制一条消息作为初始文件
        let msg = Message::user_text("hello");
        storage
            .fork_session_sync(&id, std::slice::from_ref(&msg))
            .unwrap();
        // 文件存在
        let metas = storage.list_sessions_sync().unwrap();
        assert!(metas.iter().any(|m| m.id == id));
        // 删除
        storage.delete_session_sync(&id).unwrap();
        // 文件已删除
        let metas = storage.list_sessions_sync().unwrap();
        assert!(!metas.iter().any(|m| m.id == id));
    }

    /// 验证 `fmt_short` 不 panic 且返回非空字符串。
    #[test]
    fn fmt_short_returns_non_empty_string() {
        let t = OffsetDateTime::now_utc();
        let s = fmt_short(&t);
        assert!(!s.is_empty(), "expected non-empty: s");
    }

    /// 验证 `format_description!` 宏在当前 `time` 配置下可用。
    #[test]
    fn format_description_macro_is_usable() {
        let _fmt = format_description!("[year]-[month]-[day]");
    }
}
