//! `JSONL` 会话存储：每条消息一行 JSON，追加写，崩溃安全（`fsync`）。
//!
//! 集成会话索引（`index.json`，见 `index.rs`）与导出（见 `export.rs`）：
//! - `list_sessions` 优先走索引缓存，索引不存在时回退扫描并落盘；
//! - `append` / `delete` 同步更新索引（best effort，不阻塞主路径）；
//! - `export` 按 `ExportFormat` 导出会话为 Markdown / JSONL。
//!
//! 写入安全（修 ）：`append` 在 `{session_id}.lock` 阻塞式排他锁内
//! 完成「单次 `write_all`（消息行 + 换行）+ `fsync` + 索引更新」，消除两次
//! syscall 之间的交错窗口——两个进程并发追加同一会话时后者等待前者，不会把
//! 两条消息并成一行不可解析的 JSON。
//!
//! 格式版本（修 ）：新会话首行写 `{"_header":{...}}` 头；`load` 校验
//! `format_version`，更新版本写入的文件显式报 `StorageError::FormatUnsupported`
//!（防静默丢事件）。旧文件（无 header）按 v1 处理。`load` 跳过坏行（部分损坏
//! 可恢复），仅全坏时返回 `Corrupted`（与 `scan` 行为一致）。

use crate::export::{ExportFormat, export_session_jsonl, export_session_md};
use crate::index::{SessionIndex, SessionIndexEntry};
use crate::lock::SessionLock;
use camino::Utf8PathBuf;
use minicoding_core::model::{Message, Role, SessionId};
use minicoding_core::otel::span_name;
use minicoding_core::provider::BoxFuture;
use minicoding_core::storage::{SessionListItem, Storage, StorageError};
use std::sync::{Arc, Mutex};
use time::OffsetDateTime;
use tokio::io::AsyncWriteExt;

/// 消息流格式版本。旧文件（无 header）视为 v1。
const MESSAGE_FORMAT_VERSION: u32 = 1;

/// 单行消息长度上限（24 MiB）：与 HTTP 24 MiB 请求体上限对齐，容纳最多 4 张 4 MiB Base64 图片附件（~22 MiB），
/// 同时防范异常/损坏超长行撑爆解析内存（C-07）。
const MAX_MESSAGE_LINE_BYTES: usize = 24 * 1024 * 1024;

/// 消息流 header 行的 JSON 前缀（用于 load/scan 跳过 header 行）。
const HEADER_PREFIX: &str = "{\"_header\"";

/// `JSONL` 会话存储。
///
/// 文件布局：`{base_dir}/{session_id}.jsonl`，首行可选 `{"_header":...}`，
/// 每行一条 `Message`（JSON）。追加写，每条消息后 `fsync` 保证崩溃安全。
/// 会话索引 `{base_dir}/index.json` 缓存元数据，`list_sessions` 优先读索引。
pub struct JsonlStorage {
    base_dir: Utf8PathBuf,
    /// In-process session index cache shared with blocking index maintenance tasks.
    index_cache: Arc<Mutex<Option<SessionIndex>>>,
}

impl JsonlStorage {
    /// 创建存储实例，若 `base_dir` 不存在则创建。
    #[must_use]
    pub fn new(base_dir: Utf8PathBuf) -> Self {
        let _ = std::fs::create_dir_all(base_dir.as_std_path());
        Self::open_readonly(base_dir)
    }

    /// 以只读方式绑定目录（不创建目录，避免在纯 SQLite 安装中污染 `~/.minicoding/sessions`）。
    #[must_use]
    pub fn open_readonly(base_dir: Utf8PathBuf) -> Self {
        Self {
            base_dir,
            index_cache: Arc::new(Mutex::new(None)),
        }
    }

    fn session_path(&self, session: &SessionId) -> Utf8PathBuf {
        self.base_dir.join(format!("{session}.jsonl"))
    }

    fn index_path(&self) -> Utf8PathBuf {
        self.base_dir.join("index.json")
    }

    /// 同步加载会话全部消息（`--resume` 启动期用）。
    ///
    /// 与 `Storage::load` 同语义，但用 `std::fs` 同步读取——仅在 CLI 启动期
    /// （tokio runtime 尚未创建时）使用。运行时路径应走 `Storage::load`。
    ///
    /// # Errors
    /// - `StorageError::Io`：读取失败（除 `NotFound`）；
    /// - `StorageError::Corrupted`：消息行全部损坏（部分损坏跳过坏行）；
    /// - `StorageError::FormatUnsupported`：文件由更新版本写入。
    #[tracing::instrument(skip(self), fields(otel.name = "storage.load"))]
    pub fn load_messages_sync(&self, session: &SessionId) -> Result<Vec<Message>, StorageError> {
        let path = self.session_path(session);
        let content = match std::fs::read_to_string(path.as_std_path()) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        parse_session_lines(&content)
    }

    /// 同步列出会话元数据（`session list` 子命令用）。
    ///
    /// 与 `Storage::list_sessions` 同语义，但用 `std::fs` 同步读取。优先读
    /// `index.json`，不存在时回退扫描目录。
    ///
    /// # Errors
    /// 索引文件读取失败或目录扫描失败时返回错误。
    pub fn list_sessions_sync(&self) -> Result<Vec<SessionListItem>, StorageError> {
        // 1. 尝试缓存
        {
            let guard = self.lock_index();
            if let Some(idx) = guard.as_ref()
                && !idx.is_empty()
            {
                return Ok(idx.to_metas());
            }
        }
        // 2. 加载索引文件
        let index = SessionIndex::load(&self.index_path())?;
        if !index.is_empty() {
            let metas = index.to_metas();
            let mut guard = self.lock_index();
            *guard = Some(index);
            return Ok(metas);
        }
        // 3. 回退：同步扫描目录
        let entries = match std::fs::read_dir(self.base_dir.as_std_path()) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Vec::new());
            }
            Err(e) => return Err(e.into()),
        };
        let mut index = SessionIndex::new();
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            // Skip `{session}.events.jsonl` event stream files during message index scan.
            if stem.ends_with(".events") {
                continue;
            }
            let content = match std::fs::read_to_string(&path) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("skip unreadable session file {}: {e}", path.display());
                    continue;
                }
            };
            let (lines, unsupported) = extract_message_lines(&content);
            if unsupported {
                tracing::warn!(
                    "skip session file {}: format_version too new",
                    path.display()
                );
                continue;
            }
            if lines.is_empty() {
                continue;
            }
            let first = match serde_json::from_str::<Message>(lines[0]) {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!("skip corrupted session file {}: {e}", path.display());
                    continue;
                }
            };
            let last = match serde_json::from_str::<Message>(lines[lines.len() - 1]) {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!("skip corrupted session file {}: {e}", path.display());
                    continue;
                }
            };
            let summary = find_first_user_summary(&lines);
            index.add(SessionIndexEntry {
                session_id: stem.to_string(),
                summary,
                message_count: lines.len(),
                created_at: first.created_at,
                updated_at: last.created_at,
                parent_uuid: None,
            });
        }
        let metas = index.to_metas();
        // 扫描回退路径经 `mutate_index` 落盘——
        // 此前直接 `index.save`（tmp+rename 无跨进程锁），并发 append 的
        // `mutate_index` 更新可被覆盖（last-rename-wins 丢条目）。锁内合并：
        // 磁盘索引 + 扫描结果并集（`add` 按 session_id upsert，扫描数据优先）。
        if let Err(e) = self.mutate_index(|idx| {
            for entry in index.list().iter().cloned() {
                idx.add(entry);
            }
        }) {
            tracing::warn!("failed to persist session index: {e}");
        }
        // 内存缓存（扫描结果为准，进程内读路径一致）
        {
            let mut guard = self.lock_index();
            *guard = Some(index.clone());
        }
        Ok(metas)
    }

    /// 同步删除会话（`session delete` 子命令用）。
    ///
    /// 与 `Storage::delete` 同语义，但用 `std::fs` 同步删除。
    ///
    /// # Errors
    /// 文件删除失败（除 `NotFound`）时返回错误。
    pub fn delete_session_sync(&self, session: &SessionId) -> Result<(), StorageError> {
        let path = self.session_path(session);
        let lock_path = self.base_dir.join(format!("{session}.lock"));
        // Hold exclusive session lock while removing the transcript and index entry.
        // Do not unlink the lock file while held to avoid flock inode split-brain.
        let _guard = crate::lock::SessionLock::acquire_blocking(&lock_path)?;
        match std::fs::remove_file(path.as_std_path()) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        self.remove_from_index(session);
        Ok(())
    }

    /// 同步复制消息到新会话文件（`--fork-session` 用）。
    ///
    /// 逐行追加写 + fsync，遵循 JSONL 崩溃安全追加写约定（`data-model.md` §3.2）。
    /// 原会话文件只读不写（`design.md` §10.5）。新会话文件创建后更新索引。
    ///
    /// # Errors
    /// 文件创建或写入失败时返回错误。
    pub fn fork_session_sync(
        &self,
        new_session_id: &SessionId,
        messages: &[Message],
    ) -> Result<(), StorageError> {
        let path = self.session_path(new_session_id);
        {
            use std::io::Write;
            // C-04：fork 转录含源会话敏感内容，0600 创建
            let mut opts = std::fs::OpenOptions::new();
            opts.append(true).create(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(path.as_std_path())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = file.metadata()
                    && meta.permissions().mode() & 0o777 != 0o600
                {
                    let mut perm = meta.permissions();
                    perm.set_mode(0o600);
                    let _ = file.set_permissions(perm);
                }
            }
            if file.metadata()?.len() == 0 {
                // 新文件写格式头，与 append 路径一致
                let header = format!(
                    "{{\"_header\":{{\"format_version\":{MESSAGE_FORMAT_VERSION},\"app\":\"minicoding\",\"app_version\":\"{}\"}}}}\n",
                    env!("CARGO_PKG_VERSION")
                );
                file.write_all(header.as_bytes())?;
            }
            for msg in messages {
                let line = serde_json::to_string(msg)
                    .map_err(|e| StorageError::Serialize(e.to_string()))?;
                file.write_all(line.as_bytes())?;
                file.write_all(b"\n")?;
            }
            //   批量写后**一次 fsync**（此前每条消息一次 fsync +
            // 一次 mutate_index。对大 fork 分别 5000 次 IO 放大）。
            file.flush()?;
            file.sync_all()?;
        }
        // 一次索引更新（替代逐条 upsert）
        //   改为一次 mutate_index 批量 upsert 全部消息
        // （此前每条消息一次 mutate_index：每次 acquire 锁 + 全量 load + 全量 save）。
        if !messages.is_empty() {
            let now = OffsetDateTime::now_utc();
            let result = self.mutate_index(|idx| {
                for msg in messages {
                    let summary = if matches!(msg.role, Role::User) {
                        let text = msg.text();
                        if text.is_empty() {
                            None
                        } else {
                            Some(text.chars().take(80).collect())
                        }
                    } else {
                        None
                    };
                    idx.upsert_on_append(new_session_id, summary, now);
                }
            });
            if let Err(e) = result {
                tracing::warn!("fork 后索引更新失败: {e}");
            }
        }
        Ok(())
    }

    /// 锁定索引缓存（从 poison 中恢复：索引仅为缓存，重建无害）。
    fn lock_index(&self) -> std::sync::MutexGuard<'_, Option<SessionIndex>> {
        self.index_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 导出会话为指定格式。
    ///
    /// # Errors
    /// - `StorageError::NotFound`：会话无消息文件或为空；
    /// - `StorageError::Io`：读取消息文件失败；
    /// - `StorageError::Corrupted`：消息行 JSON 解析失败。
    pub async fn export(
        &self,
        id: &SessionId,
        format: ExportFormat,
    ) -> Result<String, StorageError> {
        let messages = self.load(id).await?;
        if messages.is_empty() {
            return Err(StorageError::NotFound(id.clone()));
        }
        let first = &messages[0];
        let last = &messages[messages.len() - 1];
        let meta = SessionListItem {
            id: id.clone(),
            created_at: first.created_at,
            message_count: messages.len(),
            last_message_at: last.created_at,
            summary: None,
        };
        Ok(match format {
            ExportFormat::Markdown => export_session_md(&messages, &meta),
            ExportFormat::Jsonl => export_session_jsonl(&messages),
        })
    }

    /// 跨进程安全的 index 修改：在 `{base_dir}/index.lock` 排他锁内执行 load → modify → save。
    ///
    /// # Errors
    /// 加锁失败 / 磁盘加载 / 落盘失败时返回 `StorageError`。
    fn mutate_index<T>(&self, f: impl FnOnce(&mut SessionIndex) -> T) -> Result<T, StorageError> {
        mutate_index_with(&self.base_dir, &self.index_cache, f)
    }

    /// 删除会话后从索引移除（best effort）。
    fn remove_from_index(&self, session_id: &str) {
        remove_from_index_with(&self.base_dir, &self.index_cache, session_id);
    }

    /// 同步更新会话索引中的摘要字段。
    ///
    /// # Errors
    /// 索引文件读取或写入失败时返回 `StorageError`。
    pub fn update_summary_sync(
        &self,
        session_id: &SessionId,
        summary: &str,
    ) -> Result<(), StorageError> {
        update_summary_with(&self.base_dir, &self.index_cache, session_id, summary)
    }

    /// 从目录扫描构建索引（索引文件不存在时的回退路径）。
    async fn build_index_from_scan(&self) -> Result<SessionIndex, StorageError> {
        let mut entries = match tokio::fs::read_dir(&self.base_dir).await {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(SessionIndex::new());
            }
            Err(e) => return Err(e.into()),
        };
        let mut index = SessionIndex::new();
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            // 跳过 `{session}.events.jsonl` 事件流文件
            // （纯事件文件，不含消息行；误解析产生 warn 噪音 + IO 浪费）。
            if stem.ends_with(".events") {
                continue;
            }
            let content = match tokio::fs::read_to_string(&path).await {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("skip unreadable session file {}: {e}", path.display());
                    continue;
                }
            };
            let (lines, unsupported) = extract_message_lines(&content);
            if unsupported {
                tracing::warn!(
                    "skip session file {}: format_version too new",
                    path.display()
                );
                continue;
            }
            if lines.is_empty() {
                continue;
            }
            let first = match serde_json::from_str::<Message>(lines[0]) {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!("skip corrupted session file {}: {e}", path.display());
                    continue;
                }
            };
            let last = match serde_json::from_str::<Message>(lines[lines.len() - 1]) {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!("skip corrupted session file {}: {e}", path.display());
                    continue;
                }
            };
            let summary = find_first_user_summary(&lines);
            index.add(SessionIndexEntry {
                session_id: stem.to_string(),
                summary,
                message_count: lines.len(),
                created_at: first.created_at,
                updated_at: last.created_at,
                parent_uuid: None,
            });
        }
        Ok(index)
    }
}

/// 从消息行中提取首条用户消息文本作为摘要（截断 80 字符）。
fn find_first_user_summary(lines: &[&str]) -> Option<String> {
    for line in lines {
        let Ok(msg) = serde_json::from_str::<Message>(line) else {
            continue;
        };
        if matches!(msg.role, Role::User) {
            let text = msg.text();
            if !text.is_empty() {
                return Some(text.chars().take(80).collect());
            }
        }
    }
    None
}

/// 会话文件头。JSON 布局 `{"_header":{"format_version":1,...}}`，
/// 由 `append` 在创建空会话文件时写入；旧文件无此头，按 v1 处理。
#[derive(serde::Deserialize)]
struct HeaderLine {
    #[serde(rename = "_header")]
    header: Header,
}

#[derive(serde::Deserialize)]
struct Header {
    format_version: u32,
}

/// 判断一行是否为会话文件头（以 `{"_header"` 前缀判定，避免全量解析开销）。
fn is_header_line(line: &str) -> bool {
    line.starts_with(HEADER_PREFIX)
}

/// 提取消息行并校验 header 版本（scan 路径共用）。
///
/// 返回 `(消息行列表, 版本过高)`：header 行被跳过；header 的 `format_version`
/// 大于当前支持版本时置 `true`，调用方应跳过整个会话（与 `load` 的
/// `FormatUnsupported` 拒绝行为一致，防止把新版文件当旧数据索引）。
fn extract_message_lines(content: &str) -> (Vec<&str>, bool) {
    let mut lines = Vec::new();
    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        //  超长行跳过（防畸形行被当作消息解析）
        if line.len() > MAX_MESSAGE_LINE_BYTES {
            tracing::warn!(
                "跳过超长消息行（{} 字节 > {MAX_MESSAGE_LINE_BYTES}）",
                line.len()
            );
            continue;
        }
        if is_header_line(line) {
            if let Ok(header) = serde_json::from_str::<HeaderLine>(line)
                && header.header.format_version > MESSAGE_FORMAT_VERSION
            {
                return (lines, true);
            }
            continue;
        }
        lines.push(line);
    }
    (lines, false)
}

/// 解析会话文件内容：跳过 header 行与坏行，校验格式版本。
///
/// 容错规则：单行 JSON 解析失败仅跳过并记 warn，不使整个会话不可读；
/// 全部消息行均损坏时返回 `StorageError::Corrupted`（与 scan 跳过该会话的行为
/// 呼应，load 需显式报错而非静默返回空列表，避免 `--resume` 悄悄丢失数据）。
/// header 的 `format_version` 大于当前支持版本时返回
/// `StorageError::FormatUnsupported`（防静默丢事件）。
fn parse_session_lines(content: &str) -> Result<Vec<Message>, StorageError> {
    let mut messages = Vec::new();
    let mut saw_bad = false;
    let mut non_empty = 0usize;
    for (idx, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        non_empty += 1;
        //  超长行跳过（防畸形行撑爆内存/被当作消息解析）
        if line.len() > MAX_MESSAGE_LINE_BYTES {
            saw_bad = true;
            tracing::warn!(
                "skip oversized message line {} ({} bytes > {MAX_MESSAGE_LINE_BYTES})",
                idx + 1,
                line.len()
            );
            continue;
        }
        if is_header_line(line) {
            if let Ok(header) = serde_json::from_str::<HeaderLine>(line)
                && header.header.format_version > MESSAGE_FORMAT_VERSION
            {
                return Err(StorageError::FormatUnsupported(format!(
                    "line {}: format_version {} > supported {MESSAGE_FORMAT_VERSION}",
                    idx + 1,
                    header.header.format_version
                )));
            }
            continue;
        }
        match serde_json::from_str::<Message>(line) {
            Ok(msg) => messages.push(msg),
            Err(e) => {
                saw_bad = true;
                tracing::warn!("skip corrupted message line {}: {e}", idx + 1);
            }
        }
    }
    if messages.is_empty() && saw_bad {
        return Err(StorageError::Corrupted(format!(
            "all {non_empty} non-empty lines failed to parse"
        )));
    }
    Ok(messages)
}

impl Storage for JsonlStorage {
    #[tracing::instrument(skip(self, session, msg), fields(otel.name = span_name::STORAGE_APPEND))]
    fn append(
        &self,
        session: &SessionId,
        msg: &Message,
    ) -> BoxFuture<'_, Result<(), StorageError>> {
        let path = self.session_path(session);
        let lock_path = self.base_dir.join(format!("{session}.lock"));
        let msg = msg.clone();
        let session_id = session.clone();
        Box::pin(async move {
            let line =
                serde_json::to_string(&msg).map_err(|e| StorageError::Serialize(e.to_string()))?;

            // 阻塞式排他锁：同会话并发追加串行化，避免两次 write 交错。
            // fs2 是同步 API，经 spawn_blocking 执行避免阻塞 async reactor。
            // `_lock` 名称前缀非"未使用"：RAII guard 持有排他锁至作用域结束
            // （unlock 由 Drop 完成），代码不直接引用它。
            let _lock = tokio::task::spawn_blocking({
                let lock_path = lock_path.clone();
                move || SessionLock::acquire_blocking(lock_path)
            })
            .await
            .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))??;

            // C-04：会话转录可能含 shell 输出等敏感内容，0600 创建
            let mut opts = tokio::fs::OpenOptions::new();
            opts.append(true).create(true);
            #[cfg(unix)]
            opts.mode(0o600); // C-04（tokio 自带该方法）
            let mut file = opts.open(&path).await?;
            #[cfg(unix)]
            tighten_existing(&file, &path).await;
            // 首次创建（空文件）时先写格式头。
            if file.metadata().await?.len() == 0 {
                let header = format!(
                    "{{\"_header\":{{\"format_version\":{MESSAGE_FORMAT_VERSION},\"app\":\"minicoding\",\"app_version\":\"{}\"}}}}\n",
                    env!("CARGO_PKG_VERSION")
                );
                file.write_all(header.as_bytes()).await?;
            }
            // 单次 write_all（消息行 + 换行）：原子追加，消除两 syscall 间交错窗口。
            let mut buf = line.into_bytes();
            buf.push(b'\n');
            file.write_all(&buf).await?;
            file.sync_all().await?;
            drop(file);

            // Update session index on the blocking pool while still holding the session lock.
            let base_dir = self.base_dir.clone();
            let index_cache = Arc::clone(&self.index_cache);
            let _ = tokio::task::spawn_blocking(move || {
                update_index_on_append_with(&base_dir, &index_cache, &session_id, &msg);
            })
            .await;
            Ok(())
        })
    }

    fn load(&self, session: &SessionId) -> BoxFuture<'_, Result<Vec<Message>, StorageError>> {
        let path = self.session_path(session);
        Box::pin(async move {
            let content = match tokio::fs::read_to_string(&path).await {
                Ok(c) => c,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Vec::new());
                }
                Err(e) => return Err(e.into()),
            };
            parse_session_lines(&content)
        })
    }

    fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionListItem>, StorageError>> {
        Box::pin(async move {
            {
                let guard = self.lock_index();
                if let Some(idx) = guard.as_ref()
                    && !idx.is_empty()
                {
                    return Ok(idx.to_metas());
                }
            }
            let index_path = self.index_path();
            let loaded = tokio::task::spawn_blocking(move || SessionIndex::load(&index_path))
                .await
                .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))?;

            let index = match loaded {
                Ok(idx) => idx,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "session index corrupted, rebuilding from directory scan"
                    );
                    let index = self.build_index_from_scan().await?;
                    let metas = index.to_metas();
                    {
                        let mut guard = self.lock_index();
                        *guard = Some(index.clone());
                    }
                    let base_dir = self.base_dir.clone();
                    let index_cache = Arc::clone(&self.index_cache);
                    let persist_res = tokio::task::spawn_blocking(move || {
                        mutate_index_with(&base_dir, &index_cache, |idx| *idx = index)
                    })
                    .await;
                    if let Ok(Err(e)) = persist_res {
                        tracing::warn!("failed to persist rebuilt session index: {e}");
                    }
                    return Ok(metas);
                }
            };
            if !index.is_empty() {
                let metas = index.to_metas();
                let mut guard = self.lock_index();
                *guard = Some(index);
                return Ok(metas);
            }
            let index = self.build_index_from_scan().await?;
            let metas = index.to_metas();
            {
                let mut guard = self.lock_index();
                *guard = Some(index.clone());
            }
            let base_dir = self.base_dir.clone();
            let index_cache = Arc::clone(&self.index_cache);
            let persist_res = tokio::task::spawn_blocking(move || {
                mutate_index_with(&base_dir, &index_cache, |idx| *idx = index)
            })
            .await;
            if let Ok(Err(e)) = persist_res {
                tracing::warn!("failed to persist rebuilt session index: {e}");
            }
            Ok(metas)
        })
    }

    fn delete(&self, session: &SessionId) -> BoxFuture<'_, Result<(), StorageError>> {
        let path = self.session_path(session);
        let lock_path = self.base_dir.join(format!("{session}.lock"));
        let base_dir = self.base_dir.clone();
        let index_cache = Arc::clone(&self.index_cache);
        let session_id = session.clone();
        Box::pin(async move {
            // Acquire flock, delete transcript, and remove index entry on the blocking pool.
            // Keep the lock file in place to prevent POSIX flock unlink split-brain.
            tokio::task::spawn_blocking(move || -> Result<(), StorageError> {
                let _guard = crate::lock::SessionLock::acquire_blocking(lock_path)?;
                match std::fs::remove_file(path.as_std_path()) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
                remove_from_index_with(&base_dir, &index_cache, &session_id);
                Ok(())
            })
            .await
            .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))?
        })
    }

    fn update_summary(
        &self,
        session: &SessionId,
        summary: &str,
    ) -> BoxFuture<'_, Result<(), StorageError>> {
        let base_dir = self.base_dir.clone();
        let index_cache = Arc::clone(&self.index_cache);
        let session_id = session.clone();
        let summary = summary.to_string();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                update_summary_with(&base_dir, &index_cache, &session_id, &summary)
            })
            .await
            .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))?
        })
    }
}

/// Cross-process locked index read-modify-write helper.
fn mutate_index_with<T>(
    base_dir: &camino::Utf8Path,
    index_cache: &Mutex<Option<SessionIndex>>,
    f: impl FnOnce(&mut SessionIndex) -> T,
) -> Result<T, StorageError> {
    let lock = SessionLock::acquire_blocking(base_dir.join("index.lock"))?;
    let index_path = base_dir.join("index.json");
    let mut index = match SessionIndex::load(&index_path) {
        Ok(idx) => idx,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "session index corrupted, starting mutation from empty index"
            );
            SessionIndex::new()
        }
    };
    let out = f(&mut index);
    index.save(&index_path)?;
    let mut guard = index_cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard = Some(index);
    drop(guard);
    drop(lock);
    Ok(out)
}

fn update_index_on_append_with(
    base_dir: &camino::Utf8Path,
    index_cache: &Mutex<Option<SessionIndex>>,
    session_id: &str,
    msg: &Message,
) {
    let make_summary = || {
        if matches!(msg.role, Role::User) {
            let text = msg.text();
            if text.is_empty() {
                None
            } else {
                Some(text.chars().take(80).collect())
            }
        } else {
            None
        }
    };
    let result = mutate_index_with(base_dir, index_cache, |idx| {
        idx.upsert_on_append(session_id, make_summary(), OffsetDateTime::now_utc());
    });
    if let Err(e) = result {
        let retried = mutate_index_with(base_dir, index_cache, |idx| {
            idx.upsert_on_append(session_id, make_summary(), OffsetDateTime::now_utc());
        });
        match retried {
            Ok(()) => tracing::warn!("index lock transient failure on append, retried ok: {e}"),
            Err(re) => {
                tracing::error!("failed to update session index on append (retried): {e}; {re}");
            }
        }
    }
}

fn remove_from_index_with(
    base_dir: &camino::Utf8Path,
    index_cache: &Mutex<Option<SessionIndex>>,
    session_id: &str,
) {
    if let Err(e) = mutate_index_with(base_dir, index_cache, |idx| {
        idx.remove(session_id);
    }) {
        tracing::warn!("failed to remove session from index: {e}");
    }
}

fn update_summary_with(
    base_dir: &camino::Utf8Path,
    index_cache: &Mutex<Option<SessionIndex>>,
    session_id: &SessionId,
    summary: &str,
) -> Result<(), StorageError> {
    mutate_index_with(base_dir, index_cache, |idx| {
        if idx.get(session_id.as_str()).is_none() {
            tracing::warn!(
                session = %session_id,
                "update_summary: session not in index, skipping"
            );
            return;
        }
        idx.update_summary(session_id.as_str(), summary.to_string());
    })
}

/// 已存在文件的权限兜底收紧到 0600（历史文件可能是宽权限创建）。
#[cfg(unix)]
pub(crate) async fn tighten_existing(file: &tokio::fs::File, path: &camino::Utf8PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = file.metadata().await {
        let mode = meta.permissions().mode() & 0o777;
        if mode != 0o600 {
            let mut perm = meta.permissions();
            perm.set_mode(0o600);
            let _ = tokio::fs::set_permissions(path, perm).await;
        }
    }
}

#[cfg(test)]
#[path = "jsonl_tests.rs"]
mod tests;
