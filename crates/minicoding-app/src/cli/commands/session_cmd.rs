//! `minicoding session list`/`delete`/`prune`/`export`/`migrate` 子命令。
//!
//! `session` 子命令：列出 / 删除 / 清理 / 导出本地 SQLite WAL 会话，以及通过
//! `minicoding session migrate` 一次性幂等迁移历史 JSONL 目录至 `state.db`。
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
    /// 将指定会话导出为 JSONL、Markdown 或任务进度 Markdown（`tasks`）。
    Export {
        /// 待导出会话 ID。
        id: String,
        /// 导出格式：`jsonl`（默认）、`md` 或 `tasks`（按需导出 SQLite 任务进度）。
        #[arg(long, default_value = "jsonl")]
        format: String,
        /// 可选输出文件路径（省略时打印到 stdout）。
        #[arg(long, short = 'o')]
        output: Option<camino::Utf8PathBuf>,
        /// 导出前对消息文本再执行一次 C-04 凭证脱敏（推荐用于对外分享会话记录）。
        #[arg(long, default_value_t = false)]
        redact: bool,
    },
    /// 将历史 JSONL 会话目录与审计日志一次性幂等迁移至 SQLite WAL (`state.db`)。
    Migrate(crate::cli::commands::MigrateStorageCommand),
}

/// `session` 顶层子命令。
#[derive(clap::Args, Debug)]
pub struct SessionCommand {
    #[command(subcommand)]
    pub action: SessionAction,
}

/// 执行 `session` 子命令（直连唯一必选 SQLite WAL 主库；`migrate` 执行历史 JSONL 一次性导入）。
///
/// # Errors
/// 存储后端打开失败、列表/删除/迁移失败时返回错误。
pub fn run_session_command(cmd: &SessionCommand) -> Result<()> {
    if let SessionAction::Migrate(mig_cmd) = &cmd.action {
        return crate::cli::commands::run_migrate_storage_command(mig_cmd);
    }
    let backend = minicoding_core::config::load_config()
        .map_or(StorageBundle::default_backend(), |c| c.storage.backend);
    let bundle = StorageBundle::open_default(backend).context("初始化会话存储后端失败")?;
    match &cmd.action {
        SessionAction::List { limit, all } => list_sessions(&bundle, *limit, *all),
        SessionAction::Delete { id } => delete_session(&bundle, id),
        SessionAction::Prune { days, dry_run } => prune_sessions(&bundle, *days, *dry_run),
        SessionAction::Export {
            id,
            format,
            output,
            redact,
        } => export_session(&bundle, id, format, output.as_deref(), *redact),
        SessionAction::Migrate(_) => unreachable!(),
    }
}

/// 列出会话并按最近活动倒序渲染（直读 SQLite WAL 主库，零旧目录穿透）。
fn list_sessions(storage: &StorageBundle, limit: usize, all: bool) -> Result<()> {
    let mut metas = storage.list_sessions_sync().context("列出会话失败")?;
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
        for id in &pruned {
            minicoding_store::ShadowGitCheckpointStore::remove_session_index_default(id);
        }
        println!("已清理 {} 个超过 {days} 天未活动的会话", pruned.len());
    }
    Ok(())
}

/// 删除会话（同时清理消息、事件流、快照与 Shadow Git 检查点索引）。
fn delete_session(storage: &StorageBundle, id: &str) -> Result<()> {
    storage
        .delete_session_sync(&id.to_string())
        .with_context(|| format!("删除会话 {id} 失败"))?;
    minicoding_store::ShadowGitCheckpointStore::remove_session_index_default(id);
    println!("已删除会话 {id}");
    Ok(())
}

/// 对消息内容块与工具调用入参执行 C-04 凭证脱敏（保留消息与 JSON 结构供安全分享导出）。
fn redact_messages_for_export(
    messages: Vec<minicoding_core::model::Message>,
) -> Vec<minicoding_core::model::Message> {
    use minicoding_core::model::{ContentBlock, ToolContent};
    fn redact_json_value(v: &mut serde_json::Value) {
        match v {
            serde_json::Value::String(s) => *s = minicoding_core::policy::redact(s),
            serde_json::Value::Array(items) => {
                for item in items {
                    redact_json_value(item);
                }
            }
            serde_json::Value::Object(map) => {
                for val in map.values_mut() {
                    redact_json_value(val);
                }
            }
            _ => {}
        }
    }
    fn redact_tool_content(tc: &mut ToolContent) {
        match tc {
            ToolContent::Text(s) => *s = minicoding_core::policy::redact(s),
            ToolContent::Json(v) => redact_json_value(v),
            ToolContent::Image { .. } => {}
            ToolContent::Mixed(parts) => {
                for p in parts {
                    redact_tool_content(p);
                }
            }
        }
    }
    messages
        .into_iter()
        .map(|mut msg| {
            for tc in &mut msg.tool_calls {
                redact_json_value(&mut tc.input);
            }
            for block in &mut msg.content {
                match block {
                    ContentBlock::Text { text } => {
                        *text = minicoding_core::policy::redact(text);
                    }
                    ContentBlock::Thinking { thinking, .. } => {
                        *thinking = minicoding_core::policy::redact(thinking);
                    }
                    ContentBlock::ToolUse(tc) => redact_json_value(&mut tc.input),
                    ContentBlock::ToolResult { content, .. } => redact_tool_content(content),
                    ContentBlock::Image { .. } => {}
                }
            }
            msg
        })
        .collect()
}

/// 将导出文本输出到 stdout 或安全写入目标文件（拒绝父目录或目标为符号链接，C-03）。
fn write_export_output(
    output: Option<&camino::Utf8Path>,
    rendered: &str,
    id: &str,
    format: &str,
) -> Result<()> {
    if let Some(path) = output {
        if let Some(parent) = path.parent()
            && !parent.as_str().is_empty()
            && std::fs::symlink_metadata(parent.as_std_path())
                .is_ok_and(|m| m.file_type().is_symlink())
        {
            anyhow::bail!("拒绝向符号链接目录写入导出文件: {path}");
        }
        minicoding_core::util::write_private(path.as_std_path(), rendered.as_bytes())
            .with_context(|| format!("写入导出文件失败: {path}"))?;
        println!("已导出会话 {id} ({format}) -> {path}");
    } else {
        print!("{rendered}");
    }
    Ok(())
}

/// 将 SQLite 主库中的会话导出为 JSONL、Markdown 或任务进度 Markdown（`tasks`）。
fn export_session(
    storage: &StorageBundle,
    id: &str,
    format: &str,
    output: Option<&camino::Utf8Path>,
    redact_output: bool,
) -> Result<()> {
    let sid = id.to_string();
    let fmt_norm = format.trim().to_ascii_lowercase();
    if fmt_norm == "tasks" {
        const MAX_EXPORT_TASKS_BYTES: usize = 1024 * 1024;
        let Some(sqlite) = storage.sqlite_store() else {
            anyhow::bail!("当前存储后端不支持导出会话任务进度");
        };
        let tasks = sqlite
            .load_tasks_for_session_sync(&sid)
            .with_context(|| format!("读取会话 {id} 任务失败"))?;
        if tasks.is_empty() {
            anyhow::bail!("会话 {id} 不存在或无任务可导出");
        }
        let rendered =
            minicoding_core::prompt::contributors::progress::render_tasks_markdown_capped(
                &tasks,
                MAX_EXPORT_TASKS_BYTES,
            );
        return write_export_output(output, &rendered, id, format);
    }

    let messages = storage
        .load_messages_sync(&sid)
        .with_context(|| format!("读取会话 {id} 消息失败"))?;
    if messages.is_empty() {
        anyhow::bail!(
            "会话 {id} 不存在或无消息可导出（历史 JSONL 会话请先运行 `minicoding session migrate`）"
        );
    }
    let messages = if redact_output {
        redact_messages_for_export(messages)
    } else {
        messages
    };
    let rendered = match fmt_norm.as_str() {
        "jsonl" => minicoding_store::export_session_jsonl(&messages),
        "md" | "markdown" => {
            let created_at = messages
                .first()
                .map_or_else(time::OffsetDateTime::now_utc, |m| m.created_at);
            let last_message_at = messages.last().map_or(created_at, |m| m.created_at);
            let summary = storage
                .list_sessions_sync()
                .ok()
                .and_then(|list| {
                    list.into_iter()
                        .find(|s| s.id == sid)
                        .and_then(|s| s.summary)
                })
                .map(|s| {
                    if redact_output {
                        minicoding_core::policy::redact(&s)
                    } else {
                        s
                    }
                });
            let meta = minicoding_core::storage::SessionListItem {
                id: sid,
                created_at,
                message_count: messages.len(),
                last_message_at,
                summary,
            };
            minicoding_store::export_session_md(&messages, &meta)
        }
        other => anyhow::bail!("不支持的导出格式 `{other}`（可选: jsonl | md | tasks）"),
    };
    write_export_output(output, &rendered, id, format)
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
    use minicoding_store::SqliteStore;
    use time::OffsetDateTime;
    use time::macros::format_description;

    fn setup_storage() -> SqliteStore {
        SqliteStore::in_memory().expect("in-memory sqlite")
    }

    #[tokio::test]
    async fn list_returns_appended_sessions() {
        let storage = setup_storage();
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
        let storage = setup_storage();
        let id: SessionId = "01DEL00000000000000000000".to_string();
        // 同步写入：用 fork_session_sync 复制一条消息作为初始记录
        let msg = Message::user_text("hello");
        storage
            .fork_session_sync(&id, std::slice::from_ref(&msg))
            .unwrap();
        let metas = storage.list_sessions_sync().unwrap();
        assert!(metas.iter().any(|m| m.id == id));
        storage.delete_session_sync(&id).unwrap();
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

    #[test]
    fn redact_messages_for_export_scrubs_user_and_tool_credentials() {
        let mut assistant = Message::assistant_text("Bearer top-secret-token-xyz");
        let tc = minicoding_core::model::ToolCall {
            id: "call_1".to_string(),
            name: "shell.run".to_string(),
            input: serde_json::json!({
                "command": "curl -H 'Authorization: Bearer sk-toolcall-secret-9999999999'"
            }),
        };
        assistant.tool_calls.push(tc.clone());
        assistant
            .content
            .push(minicoding_core::model::ContentBlock::ToolUse(tc));

        let msgs = vec![
            Message::user_text("use OPENAI_API_KEY=sk-secret-1234567890abcdef"),
            assistant,
        ];
        let scrubbed = redact_messages_for_export(msgs);
        assert!(!scrubbed[0].text().contains("sk-secret-1234567890abcdef"));
        assert!(!scrubbed[1].text().contains("top-secret-token-xyz"));
        let tc_json = scrubbed[1].tool_calls[0].input.to_string();
        assert!(
            !tc_json.contains("sk-toolcall-secret-9999999999"),
            "tool_calls input must be redacted: {tc_json}"
        );
        let block_json = serde_json::to_string(&scrubbed[1].content).unwrap();
        assert!(
            !block_json.contains("sk-toolcall-secret-9999999999"),
            "ContentBlock::ToolUse input must be redacted: {block_json}"
        );
    }

    #[tokio::test]
    async fn export_session_tasks_writes_redacted_markdown_on_demand() {
        use minicoding_core::model::TaskStatus;
        use minicoding_core::storage::{TaskPatch, TaskStore};

        let bundle = StorageBundle::in_memory().expect("in-memory bundle");
        let sqlite = bundle.sqlite_store().expect("sqlite store");
        let sid: SessionId = "01TASKS000000000000000000".to_string();
        let task_store = minicoding_store::SqliteTaskStore::new(sqlite, sid.clone());
        let t = task_store
            .create("Migrate task progress".to_string())
            .await
            .expect("create");
        task_store
            .update(
                t.id.clone(),
                TaskPatch {
                    status: Some(TaskStatus::InProgress),
                    ..Default::default()
                },
            )
            .await
            .expect("in progress");
        task_store
            .update(
                t.id,
                TaskPatch {
                    status: Some(TaskStatus::Completed),
                    summary: Some("done with sk-secret-1234567890abcdef1234".to_string()),
                    ..Default::default()
                },
            )
            .await
            .expect("completed");

        let tmp = tempfile::tempdir().expect("tempdir");
        let out_file =
            camino::Utf8PathBuf::from_path_buf(tmp.path().join("progress.md")).expect("utf8");
        export_session(&bundle, &sid, "tasks", Some(&out_file), false).expect("export tasks");
        let content = std::fs::read_to_string(out_file.as_std_path()).expect("read export");
        assert!(content.contains("- [x] Migrate task progress"));
        assert!(!content.contains("sk-secret-1234567890abcdef1234"));
    }
}
