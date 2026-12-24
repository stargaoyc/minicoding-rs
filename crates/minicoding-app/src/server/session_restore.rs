//! 会话磁盘懒恢复与事件重放（单一 SQLite WAL 主库，自 `session_mgr.rs` 拆分；热路径无历史 JSONL 回退）。

use super::{
    DiskSessionStore, OffsetDateTime, RestoredSecurityContext, Session, SessionManager,
    SessionManagerError, StorageBundle, parse_permission_mode, replay_session_state,
};

impl SessionManager {
    /// 从磁盘加载 `Session`（snapshot + 事件流重放优先，消息表回退；仅读 SQLite 主库）。
    pub(super) async fn load_session_from_disk(
        &self,
        disk: &DiskSessionStore,
        session_id: &str,
    ) -> Result<(Session, Option<RestoredSecurityContext>), SessionManagerError> {
        self.load_session_from_bundle(&disk.bundle, session_id)
            .await
    }

    pub(super) async fn load_session_from_bundle(
        &self,
        bundle: &StorageBundle,
        session_id: &str,
    ) -> Result<(Session, Option<RestoredSecurityContext>), SessionManagerError> {
        let sid = session_id.to_string();
        let snapshot = bundle
            .snapshot_store()
            .load(&sid)
            .await
            .map_err(|e| SessionManagerError::BuildFailed(format!("snapshot 加载失败: {e}")))?;
        let security = snapshot.as_ref().map(|s| RestoredSecurityContext {
            permission_mode: s.state.permission_mode.as_deref().and_then(|raw| {
                let parsed = parse_permission_mode(raw);
                if parsed.is_none() {
                    tracing::warn!(
                        session = %session_id,
                        raw,
                        "unknown permission_mode in snapshot; ignoring"
                    );
                }
                parsed
            }),
            sandbox_preset: s.state.sandbox_preset.clone(),
        });
        let events = if let Some(snap) = snapshot.as_ref() {
            bundle
                .event_store()
                .load_after(&sid, snap.seq)
                .await
                .map_err(|e| SessionManagerError::BuildFailed(format!("事件流加载失败: {e}")))?
        } else {
            bundle
                .event_store()
                .load(&sid)
                .await
                .map_err(|e| SessionManagerError::BuildFailed(format!("事件流加载失败: {e}")))?
        };
        if !events.is_empty() || snapshot.is_some() {
            match replay_session_state(snapshot.as_ref(), events) {
                Ok(replayed) => {
                    let has_mode_event = replayed.audit_trail.iter().any(|ev| {
                        matches!(
                            ev,
                            minicoding_core::storage::PersistedEvent::PermissionModeChanged { .. }
                        )
                    });
                    let merged_security = match (security, has_mode_event) {
                        (Some(mut sec), true) => {
                            sec.permission_mode = Some(replayed.final_permission_mode);
                            Some(sec)
                        }
                        (Some(sec), false) => Some(sec),
                        (None, true) => Some(RestoredSecurityContext {
                            permission_mode: Some(replayed.final_permission_mode),
                            sandbox_preset: None,
                        }),
                        (None, false) => None,
                    };
                    return Ok((replayed.session, merged_security));
                }
                Err(e) => {
                    tracing::warn!(
                        session = %session_id,
                        error = %e,
                        "事件重放失败，回退消息日志路径"
                    );
                }
            }
        }
        let messages = match bundle.storage().load(&session_id.to_string()).await {
            Ok(msgs) => msgs,
            Err(minicoding_core::storage::StorageError::NotFound(_)) => {
                return Err(SessionManagerError::NotFound(session_id.to_string()));
            }
            Err(e) => return Err(SessionManagerError::BuildFailed(e.to_string())),
        };
        if messages.is_empty() {
            return Err(SessionManagerError::NotFound(session_id.to_string()));
        }
        let created_at = messages
            .first()
            .map_or_else(OffsetDateTime::now_utc, |m| m.created_at);
        Ok((
            Session {
                id: session_id.to_string(),
                created_at,
                workdir: self.default_params.workdir.clone(),
                config_hash: 0,
                messages,
            },
            None,
        ))
    }
}
