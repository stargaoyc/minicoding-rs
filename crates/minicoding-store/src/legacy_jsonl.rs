//! 历史 JSONL 会话目录的纯只读迁移与兼容读取器（RFC-0010 Wave 1）。
//!
//! 随着 SQLite WAL + FTS5 成为唯一主写存储后端（RFC-0008），本模块取代原
//! `jsonl.rs` / `event_store.rs` / `snapshot_store.rs` / `index.rs` 四套读写实现，
//! 收口为单一紧凑、零磁盘写副作用的只读读取器：
//! - 绝不创建目录、绝不写锁文件或清理临时文件；
//! - 支撑 `session list` 历史合并、`--resume`/`--replay` 只读回退、`session export` 导出
//!   与 `migrate-storage` 幂等迁移至 SQLite WAL (`state.db`)；
//! - 容忍单行损坏（跳过坏行并告警），对高于 [`FORMAT_VERSION`] 的未来格式显式返回
//!   `StorageError::FormatUnsupported`。

use camino::Utf8PathBuf;
use minicoding_core::model::{Message, Role, SessionId};
use minicoding_core::provider::BoxFuture;
use minicoding_core::storage::{
    EventRecord, EventStore, SessionListItem, SessionSnapshot, SnapshotStore, Storage, StorageError,
};
use serde::Deserialize;
use time::OffsetDateTime;

/// 当前支持的 JSONL 会话文件最高格式版本号。
const FORMAT_VERSION: u32 = 1;

#[derive(Deserialize)]
struct HeaderWrapper {
    #[serde(rename = "_header")]
    header: SessionHeader,
}

#[derive(Deserialize)]
struct SessionHeader {
    format_version: u32,
}

#[derive(Deserialize)]
struct LegacyIndexFile {
    #[serde(default)]
    entries: Vec<LegacyIndexEntry>,
}

#[derive(Deserialize)]
struct LegacyIndexEntry {
    session_id: String,
    #[serde(default)]
    summary: Option<String>,
    message_count: usize,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    updated_at: OffsetDateTime,
}

fn readonly_err() -> StorageError {
    StorageError::Io(std::io::Error::new(
        std::io::ErrorKind::ReadOnlyFilesystem,
        "legacy JSONL storage is read-only; primary writes are persisted in SQLite state.db",
    ))
}

/// 历史 JSONL 会话目录只读读取器（同时实现只读侧 `Storage` / `EventStore` / `SnapshotStore`）。
#[derive(Debug, Clone)]
pub struct LegacyJsonlReader {
    base_dir: Utf8PathBuf,
}

impl LegacyJsonlReader {
    /// 以纯只读方式绑定目录（不创建目录，不产生任何磁盘副作用）。
    #[must_use]
    pub const fn open_readonly(base_dir: Utf8PathBuf) -> Self {
        Self { base_dir }
    }

    fn session_path(&self, session: &SessionId) -> Utf8PathBuf {
        self.base_dir.join(format!("{session}.jsonl"))
    }

    fn events_path(&self, session: &SessionId) -> Utf8PathBuf {
        self.base_dir.join(format!("{session}.events.jsonl"))
    }

    fn snapshot_path(&self, session: &SessionId) -> Utf8PathBuf {
        self.base_dir.join(format!("{session}.snapshot.json"))
    }

    fn index_path(&self) -> Utf8PathBuf {
        self.base_dir.join("index.json")
    }

    /// 同步加载指定历史会话的全部消息（文件不存在返回空 `Vec`）。
    ///
    /// # Errors
    /// IO 失败、文件声明更高格式版本或全部消息行均损坏时返回 `StorageError`。
    pub fn load_messages_sync(&self, session: &SessionId) -> Result<Vec<Message>, StorageError> {
        let path = self.session_path(session);
        let content = match std::fs::read_to_string(path.as_std_path()) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        parse_session_lines(&content)
    }

    /// 同步列出历史 JSONL 目录中的会话元数据（优先读 `index.json`，缺失或损坏时只读扫描目录）。
    ///
    /// # Errors
    /// 目录读取 IO 失败时返回 `StorageError`。
    pub fn list_sessions_sync(&self) -> Result<Vec<SessionListItem>, StorageError> {
        let index_path = self.index_path();
        if let Ok(raw) = std::fs::read_to_string(index_path.as_std_path())
            && !raw.trim().is_empty()
            && let Ok(parsed) = serde_json::from_str::<LegacyIndexFile>(&raw)
            && !parsed.entries.is_empty()
        {
            return Ok(parsed
                .entries
                .into_iter()
                .map(|e| SessionListItem {
                    id: e.session_id,
                    created_at: e.created_at,
                    message_count: e.message_count,
                    last_message_at: e.updated_at,
                    summary: e.summary,
                })
                .collect());
        }

        let entries = match std::fs::read_dir(self.base_dir.as_std_path()) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut items = Vec::new();
        for entry in entries.flatten() {
            let Ok(path) = Utf8PathBuf::from_path_buf(entry.path()) else {
                continue;
            };
            let Some(name) = path.file_name() else {
                continue;
            };
            if name.ends_with(".events.jsonl") {
                continue;
            }
            let Some(sid) = name.strip_suffix(".jsonl") else {
                continue;
            };
            let Ok(msgs) = self.load_messages_sync(&sid.to_string()) else {
                continue;
            };
            if msgs.is_empty() {
                continue;
            }
            let created_at = msgs[0].created_at;
            let last_message_at = msgs.last().map_or(created_at, |m| m.created_at);
            let summary = msgs
                .iter()
                .find(|m| matches!(m.role, Role::User) && !m.text().is_empty())
                .map(|m| m.text().chars().take(80).collect());
            items.push(SessionListItem {
                id: sid.to_string(),
                created_at,
                message_count: msgs.len(),
                last_message_at,
                summary,
            });
        }
        Ok(items)
    }

    /// 同步加载指定历史会话的全部持久化事件（跳过单个损坏行）。
    ///
    /// # Errors
    /// 文件读取 IO 失败（非 `NotFound`）时返回 `StorageError`。
    pub fn load_events_sync(&self, session: &SessionId) -> Result<Vec<EventRecord>, StorageError> {
        let path = self.events_path(session);
        let content = match std::fs::read_to_string(path.as_std_path()) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut records = Vec::new();
        for (idx, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<EventRecord>(trimmed) {
                Ok(rec) => records.push(rec),
                Err(e) => {
                    tracing::warn!(
                        line = idx + 1,
                        error = %e,
                        "legacy JSONL: skipping corrupted event line"
                    );
                }
            }
        }
        Ok(records)
    }

    /// 同步加载指定历史会话的快照（不存在或损坏时安全回退 `Ok(None)`）。
    ///
    /// # Errors
    /// 文件读取 IO 失败（非 `NotFound`）时返回 `StorageError`。
    pub fn load_snapshot_sync(
        &self,
        session: &SessionId,
    ) -> Result<Option<SessionSnapshot>, StorageError> {
        let path = self.snapshot_path(session);
        let content = match std::fs::read_to_string(path.as_std_path()) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        match serde_json::from_str::<SessionSnapshot>(&content) {
            Ok(snap) => Ok(Some(snap)),
            Err(e) => {
                tracing::warn!(
                    session = %session,
                    error = %e,
                    "legacy JSONL: snapshot corrupted, falling back to event replay"
                );
                Ok(None)
            }
        }
    }
}

fn parse_session_lines(content: &str) -> Result<Vec<Message>, StorageError> {
    let lines: Vec<&str> = content
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return Ok(Vec::new());
    }
    let start_idx = if let Ok(hdr) = serde_json::from_str::<HeaderWrapper>(lines[0]) {
        if hdr.header.format_version > FORMAT_VERSION {
            return Err(StorageError::FormatUnsupported(format!(
                "format_version {} > supported {}",
                hdr.header.format_version, FORMAT_VERSION
            )));
        }
        1
    } else {
        0
    };

    let mut messages = Vec::new();
    let mut corrupted = 0usize;
    for (offset, line) in lines[start_idx..].iter().enumerate() {
        match serde_json::from_str::<Message>(line) {
            Ok(msg) => messages.push(msg),
            Err(e) => {
                corrupted += 1;
                tracing::warn!(
                    line = start_idx + offset + 1,
                    error = %e,
                    "legacy JSONL: skipping corrupted message line"
                );
            }
        }
    }
    if messages.is_empty() && corrupted > 0 {
        return Err(StorageError::Corrupted(format!(
            "all {corrupted} lines corrupted in legacy JSONL session"
        )));
    }
    Ok(messages)
}

impl Storage for LegacyJsonlReader {
    fn append(
        &self,
        _session: &SessionId,
        _msg: &Message,
    ) -> BoxFuture<'_, Result<(), StorageError>> {
        Box::pin(async { Err(readonly_err()) })
    }

    fn load(&self, session: &SessionId) -> BoxFuture<'_, Result<Vec<Message>, StorageError>> {
        let this = self.clone();
        let sid = session.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let path = this.session_path(&sid);
                if !path.as_std_path().is_file() {
                    return Err(StorageError::NotFound(sid));
                }
                this.load_messages_sync(&sid)
            })
            .await
            .map_err(|e| StorageError::Io(std::io::Error::other(e)))?
        })
    }

    fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionListItem>, StorageError>> {
        let this = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || this.list_sessions_sync())
                .await
                .map_err(|e| StorageError::Io(std::io::Error::other(e)))?
        })
    }

    fn delete(&self, _session: &SessionId) -> BoxFuture<'_, Result<(), StorageError>> {
        Box::pin(async { Err(readonly_err()) })
    }

    fn update_summary(
        &self,
        _session: &SessionId,
        _summary: &str,
    ) -> BoxFuture<'_, Result<(), StorageError>> {
        Box::pin(async { Err(readonly_err()) })
    }
}

impl EventStore for LegacyJsonlReader {
    fn append(
        &self,
        _session: &SessionId,
        _record: EventRecord,
    ) -> BoxFuture<'_, Result<(), StorageError>> {
        Box::pin(async { Err(readonly_err()) })
    }

    fn load(&self, session: &SessionId) -> BoxFuture<'_, Result<Vec<EventRecord>, StorageError>> {
        let this = self.clone();
        let sid = session.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || this.load_events_sync(&sid))
                .await
                .map_err(|e| StorageError::Io(std::io::Error::other(e)))?
        })
    }

    fn load_after(
        &self,
        session: &SessionId,
        after_seq: u64,
    ) -> BoxFuture<'_, Result<Vec<EventRecord>, StorageError>> {
        let this = self.clone();
        let sid = session.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let all = this.load_events_sync(&sid)?;
                Ok(all.into_iter().filter(|e| e.seq > after_seq).collect())
            })
            .await
            .map_err(|e| StorageError::Io(std::io::Error::other(e)))?
        })
    }

    fn next_seq(&self, session: &SessionId) -> BoxFuture<'_, Result<u64, StorageError>> {
        let this = self.clone();
        let sid = session.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let all = this.load_events_sync(&sid)?;
                Ok(all.last().map_or(1, |e| e.seq.saturating_add(1)))
            })
            .await
            .map_err(|e| StorageError::Io(std::io::Error::other(e)))?
        })
    }

    fn delete(&self, _session: &SessionId) -> BoxFuture<'_, Result<(), StorageError>> {
        Box::pin(async { Err(readonly_err()) })
    }
}

impl SnapshotStore for LegacyJsonlReader {
    fn save(&self, _snapshot: SessionSnapshot) -> BoxFuture<'_, Result<(), StorageError>> {
        Box::pin(async { Err(readonly_err()) })
    }

    fn load(
        &self,
        session: &SessionId,
    ) -> BoxFuture<'_, Result<Option<SessionSnapshot>, StorageError>> {
        let this = self.clone();
        let sid = session.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || this.load_snapshot_sync(&sid))
                .await
                .map_err(|e| StorageError::Io(std::io::Error::other(e)))?
        })
    }

    fn delete(&self, _session: &SessionId) -> BoxFuture<'_, Result<(), StorageError>> {
        Box::pin(async { Err(readonly_err()) })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use minicoding_core::storage::{PersistedEvent, SessionState};

    #[test]
    fn open_readonly_has_zero_disk_side_effects() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing = Utf8PathBuf::from_path_buf(tmp.path().join("nonexistent")).expect("utf8");
        let reader = LegacyJsonlReader::open_readonly(missing.clone());
        assert!(!missing.exists(), "open_readonly must never mkdir");
        assert!(reader.list_sessions_sync().expect("list").is_empty());
        assert!(
            reader
                .load_messages_sync(&"01NONE".to_string())
                .expect("load")
                .is_empty()
        );
    }

    #[test]
    fn parses_messages_skips_corrupted_and_rejects_future_format() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf8");
        let reader = LegacyJsonlReader::open_readonly(dir.clone());

        let good_msg = serde_json::to_string(&Message::user_text("hello legacy")).expect("json");
        std::fs::write(
            dir.join("01OK.jsonl"),
            format!("{{\"_header\":{{\"format_version\":1}}}}\n{good_msg}\n{{broken line\n"),
        )
        .expect("write");
        let loaded = reader
            .load_messages_sync(&"01OK".to_string())
            .expect("should tolerate single bad line");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].text(), "hello legacy");

        let metas = reader.list_sessions_sync().expect("list");
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].id, "01OK");

        std::fs::write(
            dir.join("01FUTURE.jsonl"),
            "{\"_header\":{\"format_version\":999}}\n",
        )
        .expect("write future");
        let err = reader
            .load_messages_sync(&"01FUTURE".to_string())
            .expect_err("future version must fail");
        assert!(matches!(err, StorageError::FormatUnsupported(_)));
    }

    #[test]
    fn reads_events_and_snapshots() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf8");
        let reader = LegacyJsonlReader::open_readonly(dir.clone());

        let sid = "01EV".to_string();
        let ev = EventRecord::new(1, sid.clone(), PersistedEvent::StepEnded { iter: 0 });
        std::fs::write(
            dir.join("01EV.events.jsonl"),
            format!("{}\n{{bad\n", serde_json::to_string(&ev).expect("ev")),
        )
        .expect("write ev");
        assert_eq!(reader.load_events_sync(&sid).expect("events").len(), 1);

        let snap = SessionSnapshot::new(
            1,
            SessionState {
                id: sid.clone(),
                created_at: OffsetDateTime::UNIX_EPOCH,
                workdir: ".".into(),
                config_hash: 0,
                messages: vec![],
                permission_mode: Some("plan".into()),
                sandbox_preset: None,
            },
        );
        std::fs::write(
            dir.join("01EV.snapshot.json"),
            serde_json::to_string(&snap).expect("snap"),
        )
        .expect("write snap");
        let loaded = reader
            .load_snapshot_sync(&sid)
            .expect("snap")
            .expect("present");
        assert_eq!(loaded.state.permission_mode.as_deref(), Some("plan"));
    }
}
