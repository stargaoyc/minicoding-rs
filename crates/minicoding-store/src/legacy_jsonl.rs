//! 历史 JSONL 会话目录的最小纯只读迁移读取器（仅供显式 `minicoding session migrate` 一次性导入）。
//!
//! 热路径已彻底移除历史 JSONL 目录回退；本模块仅提供同步只读解析能力（消息 / 事件流 / 快照），
//! 绝不创建目录、绝不写锁文件或执行写操作，容忍单行损坏并对高于 [`FORMAT_VERSION`] 的未来格式显式返回
//! `StorageError::FormatUnsupported`。

use camino::Utf8PathBuf;
use minicoding_core::model::{Message, SessionId};
use minicoding_core::storage::{EventRecord, SessionSnapshot, StorageError};
use serde::Deserialize;

/// 当前支持的 JSONL 会话文件最高格式版本号。
const FORMAT_VERSION: u32 = 1;
/// 单个历史 JSONL/快照文件迁移读取上限（64 MiB，拒绝符号链接并防 OOM，C-03/C-07）。
const MAX_LEGACY_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// 安全有界读取历史迁移文件：缺失返回 `Ok(None)`，符号链接、非常规文件或超限 fail-closed 报错。
fn read_legacy_file_safe(path: &std::path::Path) -> Result<Option<String>, StorageError> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(StorageError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "refusing to read symlink or non-regular legacy file: {}",
                path.display()
            ),
        )));
    }
    if meta.len() > MAX_LEGACY_FILE_BYTES {
        return Err(StorageError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "legacy session file exceeds {MAX_LEGACY_FILE_BYTES} bytes limit ({} bytes): {}",
                meta.len(),
                path.display()
            ),
        )));
    }
    let text = minicoding_core::util::read_file_strict_bounded_utf8(
        path,
        usize::try_from(MAX_LEGACY_FILE_BYTES).unwrap_or(64 * 1024 * 1024),
    )?;
    Ok(Some(text))
}

#[derive(Deserialize)]
struct HeaderWrapper {
    #[serde(rename = "_header")]
    header: SessionHeader,
}

#[derive(Deserialize)]
struct SessionHeader {
    format_version: u32,
}

/// 历史 JSONL 会话目录最小只读读取器（仅供 `migrate_jsonl_to_sqlite` 一次性迁移使用）。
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

    /// 同步加载指定历史会话的全部消息（文件不存在返回空 `Vec`）。
    ///
    /// # Errors
    /// IO 失败、文件声明更高格式版本或全部消息行均损坏时返回 `StorageError`。
    pub fn load_messages_sync(&self, session: &SessionId) -> Result<Vec<Message>, StorageError> {
        let path = self.session_path(session);
        let Some(content) = read_legacy_file_safe(path.as_std_path())? else {
            return Ok(Vec::new());
        };
        parse_session_lines(&content)
    }

    /// 同步加载指定历史会话的全部持久化事件（跳过单个损坏行）。
    ///
    /// # Errors
    /// 文件读取 IO 失败（非 `NotFound`）时返回 `StorageError`。
    pub fn load_events_sync(&self, session: &SessionId) -> Result<Vec<EventRecord>, StorageError> {
        let path = self.events_path(session);
        let Some(content) = read_legacy_file_safe(path.as_std_path())? else {
            return Ok(Vec::new());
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
        let Some(content) = read_legacy_file_safe(path.as_std_path())? else {
            return Ok(None);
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

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use minicoding_core::storage::{PersistedEvent, SessionState};
    use time::OffsetDateTime;

    #[test]
    fn open_readonly_has_zero_disk_side_effects() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing = Utf8PathBuf::from_path_buf(tmp.path().join("nonexistent")).expect("utf8");
        let reader = LegacyJsonlReader::open_readonly(missing.clone());
        assert!(!missing.exists(), "open_readonly must never mkdir");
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
                compacted_through_message_id: None,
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
