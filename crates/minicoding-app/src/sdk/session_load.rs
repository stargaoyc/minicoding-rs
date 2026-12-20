//! 会话加载与分叉（自 `builder.rs` 拆分，基于统一 `StorageBundle` 同时支持 JSONL 与 SQLite）。

use anyhow::{Context, Result};
use camino::Utf8PathBuf;
use minicoding_core::model::{Message, Session, SessionId};
use minicoding_store::StorageBundle;
use time::OffsetDateTime;

/// 会话加载模式（`--resume`/`--replay`/`--fork-session` 互斥）。
#[derive(Debug, Clone)]
pub enum SessionLoadMode {
    /// 新建空会话（默认）。
    None,
    /// `--resume <id>`：恢复会话继续提问。
    Resume(String),
    /// `--replay <id>`：回放历史，默认禁副作用（C-06）。
    Replay {
        id: String,
        allow_side_effects: bool,
    },
    /// `--fork-session <id>`：从原会话分叉到新会话。
    Fork(String),
}

/// 按 [`SessionLoadMode`] 从统一 [`StorageBundle`] 加载或分叉会话。
///
/// - `Resume`/`Replay`：优先从主库（SQLite）加载；若主库为空且为 SQLite，自动只读回退至历史 JSONL
///   目录（确保老用户升级到默认 SQLite 后 `--resume`/`--replay`/`--fork-session` 无缝兼容）；
/// - `Fork`：复制消息到主库的新会话 ID，原会话保持只读。
///
/// # Errors
/// 会话不存在、重放失败或 fork 写入失败时返回错误。
pub(crate) fn load_session_by_mode(
    bundle: &StorageBundle,
    mode: &SessionLoadMode,
    workdir: Utf8PathBuf,
    config_hash_val: u64,
) -> Result<Option<Session>> {
    let source_id = match mode {
        SessionLoadMode::None => return Ok(None),
        SessionLoadMode::Resume(id)
        | SessionLoadMode::Replay { id, .. }
        | SessionLoadMode::Fork(id) => id,
    };

    let legacy_jsonl = if bundle.backend() == minicoding_core::config::StorageBackend::Sqlite {
        StorageBundle::open_default(minicoding_core::config::StorageBackend::Jsonl).ok()
    } else {
        None
    };

    match mode {
        SessionLoadMode::None => Ok(None),
        SessionLoadMode::Resume(_) | SessionLoadMode::Replay { .. } => {
            for candidate in std::iter::once(bundle).chain(legacy_jsonl.as_ref()) {
                if let Some(s) = load_session_via_event_sourcing(
                    candidate,
                    source_id,
                    workdir.clone(),
                    config_hash_val,
                )? {
                    tracing::info!(
                        session = %source_id,
                        backend = ?candidate.backend(),
                        messages = s.messages.len(),
                        "session loaded via event sourcing replay"
                    );
                    return Ok(Some(s));
                }
            }
            tracing::info!(
                session = %source_id,
                "no event stream found, falling back to message log"
            );
            let messages = load_messages_with_fallback(bundle, legacy_jsonl.as_ref(), source_id)?;
            let created_at = messages
                .first()
                .map_or_else(OffsetDateTime::now_utc, |m| m.created_at);
            Ok(Some(Session {
                id: source_id.clone(),
                created_at,
                workdir,
                config_hash: config_hash_val,
                messages,
            }))
        }
        SessionLoadMode::Fork(_) => {
            let messages = load_messages_with_fallback(bundle, legacy_jsonl.as_ref(), source_id)?;
            let created_at = messages
                .first()
                .map_or_else(OffsetDateTime::now_utc, |m| m.created_at);
            let new_id = ulid::Ulid::new().to_string();
            bundle
                .fork_session_sync(&new_id, &messages)
                .context("fork 会话复制失败")?;
            tracing::info!(
                from = source_id,
                to = %new_id,
                count = messages.len(),
                "session forked"
            );
            Ok(Some(Session {
                id: new_id,
                created_at,
                workdir,
                config_hash: config_hash_val,
                messages,
            }))
        }
    }
}

fn load_session_via_event_sourcing(
    bundle: &StorageBundle,
    session_id: &str,
    workdir: Utf8PathBuf,
    config_hash_val: u64,
) -> Result<Option<Session>> {
    use minicoding_store::{replay_session_state, session_from_messages};

    let sid = session_id.to_string();
    let snapshot = bundle
        .load_snapshot_sync(&sid)
        .context("加载 snapshot 失败")?;
    let events = bundle.load_events_sync(&sid).context("加载事件流失败")?;

    if events.is_empty() && snapshot.is_none() {
        return Ok(None);
    }

    let replayed = replay_session_state(snapshot.as_ref(), events)
        .map_err(|e| anyhow::anyhow!("事件重放失败: {e}"))?;

    let session = if replayed.session.messages.is_empty() {
        session_from_messages(sid, workdir, config_hash_val, replayed.session.messages)
    } else {
        Session {
            id: replayed.session.id,
            created_at: replayed.session.created_at,
            workdir,
            config_hash: config_hash_val,
            messages: replayed.session.messages,
        }
    };
    Ok(Some(session))
}

fn load_messages_with_fallback(
    primary: &StorageBundle,
    legacy: Option<&StorageBundle>,
    session_id: &str,
) -> Result<Vec<Message>> {
    let id: SessionId = session_id.to_string();
    let messages = primary
        .load_messages_sync(&id)
        .with_context(|| format!("读取会话 {session_id} 消息失败"))?;
    if !messages.is_empty() {
        return Ok(messages);
    }
    if let Some(legacy_bundle) = legacy {
        let legacy_msgs = legacy_bundle
            .load_messages_sync(&id)
            .with_context(|| format!("读取历史 JSONL 会话 {session_id} 消息失败"))?;
        if !legacy_msgs.is_empty() {
            return Ok(legacy_msgs);
        }
    }
    anyhow::bail!("会话 {session_id} 不存在或无消息");
}
