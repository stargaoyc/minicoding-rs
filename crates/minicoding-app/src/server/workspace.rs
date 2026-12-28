//! Workspace 端点（项目工作区，见 `design.md` §26.9）。
//!
//! 只读浏览（root/list/read）等价 `fs.read`（C-01 仅约束副作用），不经
//! `PermissionPolicy`，但记录审计日志（只读浏览轨迹，供会话审计）；路径一律
//! 经 `resolve_path` 相对 workdir 解析 + C-03 越界校验。切换工作区
//! （`POST /workspace`）走 `Runtime::switch_workdir`（Ask 审批 + 审计 + SSE
//! 权限弹窗，复用前端机制）。

use crate::server::http::{AppState, HttpError};
use crate::server::session_mgr::SessionManagerError;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Json;
use minicoding_core::storage::{AuditKind, AuditRecord};
use minicoding_protocol::workspace::{
    WorkspaceDiffEntry, WorkspaceDiffResponse, WorkspaceFileChange, WorkspaceListEntry,
    WorkspaceListResponse, WorkspaceReadResponse, WorkspaceRoot, WorkspaceSwitchResponse,
};
use minicoding_tools::resolve_path;
use serde::Deserialize;
use time::OffsetDateTime;
use tokio::io::AsyncReadExt;

/// 前端忽略目录（大目录/构建产物，避免文件树拉取无意义内容，C-07 资源约束）。
const IGNORE_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    ".next",
    ".nuxt",
    "coverage",
    "vendor",
    "venv",
    ".venv",
    "__pycache__",
    ".cache",
    ".minicoding",
];

/// 文件内容读取上限（C-07：与 `fs.read` 对齐，超出截断）。
const MAX_READ_BYTES: usize = 64 * 1024;
/// 单层目录枚举上限（C-07：防巨型未忽略目录耗尽内存/阻塞 HTTP 响应）。
const MAX_LIST_ENTRIES: usize = 1000;
/// 排序前最大扫描条目数（避免先按 FS 任意遍历序截断，同时对超巨目录保持有界内存）。
const MAX_SCAN_ENTRIES: usize = MAX_LIST_ENTRIES * 4;

/// `GET /workspace/list` 查询参数。
#[derive(Debug, Deserialize)]
pub struct ListQuery {
    /// 相对 workdir 的目录路径（省略 = 根目录）。
    #[serde(default)]
    pub path: Option<String>,
}

/// `GET /workspace/read` 查询参数。
#[derive(Debug, Deserialize)]
pub struct ReadQuery {
    /// 相对 workdir 的文件路径。
    pub path: String,
}

/// `POST /workspace` 请求 body。
#[derive(Debug, Deserialize)]
pub struct SwitchBody {
    /// 目标工作区绝对路径。
    pub path: String,
}

/// `GET /workspace/root` — 返回会话工作目录。
///
/// # Errors
/// 会话不存在时返回 404。
pub async fn workspace_root(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> Result<Json<WorkspaceRoot>, HttpError> {
    let session = state
        .mgr
        .get_or_load(&session_id)
        .await
        .map_err(|_| SessionManagerError::NotFound(session_id.clone()))?;
    let path = session.runtime.workdir().await;
    let name = path
        .file_name()
        .map_or_else(|| path.as_str().to_string(), str::to_string);
    Ok(Json(WorkspaceRoot {
        path: path.to_string(),
        name,
    }))
}

/// `GET /workspace/list` — 目录列表（单层，含 ignore 过滤）。
///
/// # Errors
/// 会话不存在返回 404；路径越界返回 403（C-03）；目录不存在返回 404。
pub async fn workspace_list(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<ListQuery>,
) -> Result<Json<WorkspaceListResponse>, HttpError> {
    let session = state
        .mgr
        .get_or_load(&session_id)
        .await
        .map_err(|_| SessionManagerError::NotFound(session_id.clone()))?;
    let workdir = session.runtime.workdir().await;
    let dir = match &query.path {
        Some(rel) => resolve_path(&workdir, rel).map_err(|e| http_err_from_tool(&e))?,
        None => workdir.clone(),
    };

    let mut entries = Vec::new();
    let mut read_dir = tokio::fs::read_dir(&dir)
        .await
        .map_err(|e| io_err(&dir, &e))?;
    let mut truncated_scan = false;
    while let Some(entry) = read_dir.next_entry().await.map_err(|e| io_err_any(&e))? {
        if entries.len() >= MAX_SCAN_ENTRIES {
            truncated_scan = true;
            break;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        // 隐藏文件/目录默认不展示（`list` 是浏览视图，非工具沙箱逃逸面）
        if name.starts_with('.') {
            continue;
        }
        let file_type = entry.file_type().await.map_err(|e| io_err_any(&e))?;
        if file_type.is_dir() {
            if IGNORE_DIRS.contains(&name.as_str()) {
                continue;
            }
            entries.push(WorkspaceListEntry {
                name,
                kind: "dir".to_string(),
                size: None,
            });
        } else if file_type.is_file() {
            let size = entry.metadata().await.ok().map(|m| m.len());
            entries.push(WorkspaceListEntry {
                name,
                kind: "file".to_string(),
                size,
            });
        }
        // 符号链接等其它类型跳过（避免循环/越界浏览）
    }
    entries.sort_by(|a, b| b.kind.cmp(&a.kind).then_with(|| a.name.cmp(&b.name)));
    if entries.len() > MAX_LIST_ENTRIES {
        entries.truncate(MAX_LIST_ENTRIES);
        truncated_scan = true;
    }
    if truncated_scan {
        tracing::debug!(dir = %dir, limit = MAX_LIST_ENTRIES, "workspace.list truncated after bounded sort");
    }

    record_audit(&session.runtime, "workspace.list", dir.as_ref()).await;
    Ok(Json(WorkspaceListResponse {
        path: dir.to_string(),
        entries,
    }))
}

/// `GET /workspace/read` — 文件内容（≤ 64 KiB，超出截断，C-07）。
///
/// # Errors
/// 会话不存在返回 404；路径越界返回 403（C-03）；文件不存在返回 404；
/// 目标是目录返回 400。
pub async fn workspace_read(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<ReadQuery>,
) -> Result<Json<WorkspaceReadResponse>, HttpError> {
    let session = state
        .mgr
        .get_or_load(&session_id)
        .await
        .map_err(|_| SessionManagerError::NotFound(session_id.clone()))?;
    let workdir = session.runtime.workdir().await;
    let path = resolve_path(&workdir, &query.path).map_err(|e| http_err_from_tool(&e))?;

    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|e| io_err(&path, &e))?;
    if !metadata.is_file() {
        return Err(HttpError {
            status: StatusCode::BAD_REQUEST,
            message: format!("not a regular file: {}", path.as_str()),
        });
    }
    // 精确读取 `MAX_READ_BYTES + 1` 字节而非整
    // 文件读入后截断——数 GB 日志/数据文件此前会全量进内存（OOM 面，C-07
    // 上限承诺失效）。多读 1 字节用于 truncated 判定。
    let size = metadata.len();
    let mut file = tokio::io::BufReader::new(
        tokio::fs::File::open(&path)
            .await
            .map_err(|e| io_err(&path, &e))?,
    );
    let read_cap = MAX_READ_BYTES.saturating_add(1);
    let alloc_len = if size == 0 {
        read_cap
    } else {
        read_cap.min(usize::try_from(size).unwrap_or(read_cap))
    };
    let mut buf = vec![0u8; alloc_len];
    let mut read_total = 0usize;
    while read_total < buf.len() {
        let n = file
            .read(&mut buf[read_total..])
            .await
            .map_err(|e| io_err(&path, &e))?;
        if n == 0 {
            break;
        }
        read_total += n;
    }
    let truncated = read_total > MAX_READ_BYTES || size > MAX_READ_BYTES as u64;
    let slice_len = trim_incomplete_utf8_tail(&buf[..read_total.min(MAX_READ_BYTES)], truncated);
    let raw_content = String::from_utf8_lossy(&buf[..slice_len]).to_string();
    // C-04 全量脱敏：即使非敏感文件名（如 `src/config.rs`）内含硬编码密钥也一并脱敏，敏感路径额外记日志。
    if minicoding_tools::is_sensitive_path(&path) {
        tracing::debug!(path = %path, "workspace.read redacting sensitive file");
    }
    let content = minicoding_core::policy::redact(&raw_content);

    record_audit(&session.runtime, "workspace.read", path.as_ref()).await;
    Ok(Json(WorkspaceReadResponse {
        content,
        size: size as u64,
        truncated,
    }))
}

/// `GET /workspace/diff` — 会话内文件改动历史（来自 Shadow Git 持久化检查点，敏感文件经 C-04 脱敏）。
///
/// # Errors
/// 会话不存在返回 404；读取差异失败返回 500。
pub async fn workspace_diff(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> Result<Json<WorkspaceDiffResponse>, HttpError> {
    let session = state
        .mgr
        .get_or_load(&session_id)
        .await
        .map_err(|_| SessionManagerError::NotFound(session_id.clone()))?;
    let runtime = session.runtime.clone();
    let entries = runtime.workspace_diff().await.map_err(|e| HttpError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("workspace diff failed: {e}"),
    })?;

    let mapped = entries
        .into_iter()
        .map(|entry| WorkspaceDiffEntry {
            op_id: entry.op_id.clone(),
            prompt_snippet: entry.prompt_snippet,
            files: entry
                .files
                .into_iter()
                .map(|f| to_dto(&f))
                .collect::<Vec<_>>(),
        })
        .collect::<Vec<_>>();
    Ok(Json(WorkspaceDiffResponse { entries: mapped }))
}

/// `POST /workspace` — 切换工作目录（Ask 审批 + 审计 + SSE 权限弹窗）。
///
/// 目标路径校验（绝对路径 + 目录存在性）在 `Runtime::switch_workdir` 内完成。
///
/// # Errors
/// 会话不存在返回 404；目标路径非法（非绝对/不存在/非目录）返回 400；
/// turn 进行中等待超过 60s 返回 409。
pub async fn workspace_switch(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Json(body): Json<SwitchBody>,
) -> Result<Json<WorkspaceSwitchResponse>, HttpError> {
    let session = state
        .mgr
        .get_or_load(&session_id)
        .await
        .map_err(|_| SessionManagerError::NotFound(session_id.clone()))?;

    // turn 串行锁：切换与进行中的 turn 互斥（C-31 上下文一致性）。等待设
    // 60s 上限——turn 最长 600s，若先前消息仍在跑（LLM 卡住等），切换应立即
    // 返回 409 而不是无界排队（否则前端"切换中"无限转圈）。
    let _turn_guard =
        tokio::time::timeout(std::time::Duration::from_secs(60), session.turn_lock.lock())
            .await
            .map_err(|_| HttpError {
                status: StatusCode::CONFLICT,
                message: "会话忙：上一轮消息仍在处理中，请稍后再试".to_string(),
            })?;
    if session.is_closed() {
        return Err(SessionManagerError::NotFound(session_id).into());
    }
    let target = camino::Utf8PathBuf::from(body.path);
    let switched = session
        .actor
        .switch_workspace(target)
        .await
        .map_err(|e| HttpError {
            status: StatusCode::BAD_REQUEST,
            message: e.to_string(),
        })?;
    let path = session.actor.status().workdir;
    Ok(Json(WorkspaceSwitchResponse {
        switched,
        path: path.to_string(),
    }))
}

// ─── Helpers ────────────────────────────────────────────────────────────────

/// 截断读取场景下剥离尾部被切半的 UTF-8 多字节序列（最多回退 3 字节），避免末尾产生 `U+FFFD` 乱码。
fn trim_incomplete_utf8_tail(bytes: &[u8], truncated: bool) -> usize {
    if !truncated || bytes.is_empty() {
        return bytes.len();
    }
    let check_from = bytes.len().saturating_sub(4);
    if std::str::from_utf8(&bytes[check_from..]).is_ok() {
        return bytes.len();
    }
    // 仅在最后 1..=3 字节属于不完整 UTF-8 起始序列时回退；中间损坏字节仍交 lossy 处理。
    for back in 1..=3.min(bytes.len()) {
        let candidate_start = bytes.len() - back;
        let lead = bytes[candidate_start];
        let expected_len = if lead & 0xE0 == 0xC0 {
            2
        } else if lead & 0xF0 == 0xE0 {
            3
        } else if lead & 0xF8 == 0xF0 {
            4
        } else {
            continue;
        };
        if back < expected_len
            && bytes[candidate_start + 1..]
                .iter()
                .all(|&b| (b & 0xC0) == 0x80)
        {
            return candidate_start;
        }
    }
    bytes.len()
}

/// 只读浏览审计同路径去重窗口（5s 内重复点击同一目录/文件跳过冗余 SQLite 写事务）。
const BROWSE_AUDIT_DEDUP_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);
/// 只读浏览审计按会话合并窗口（2s 内高频切换文件树合并为单条批量审计写入，减轻 SQLite 写锁竞争）。
const BROWSE_AUDIT_COALESCE_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);
/// 单次批量合并上限（到达即提前刷盘，防内存堆积）。
const MAX_BROWSE_PENDING_PER_SESSION: usize = 16;
/// 进程级浏览审计去重缓存条目上限（C-07 有界内存）。
const MAX_BROWSE_DEDUP_ENTRIES: usize = 512;
/// 进程级活跃浏览审计桶上限（C-07 有界内存）。
const MAX_BROWSE_AUDIT_SESSIONS: usize = 128;

struct BrowseSessionBucket {
    last_flush: Option<std::time::Instant>,
    pending: Vec<(String, String)>,
    flush_scheduled: bool,
}

#[derive(Default)]
struct BrowseAuditCoalescer {
    dedup: std::collections::HashMap<(String, String, String), std::time::Instant>,
    sessions: std::collections::HashMap<String, BrowseSessionBucket>,
}

enum BrowseAuditAction {
    Skip,
    FlushNow(Vec<(String, String)>),
    ScheduleDelayed,
}

impl BrowseAuditCoalescer {
    fn ingest(
        &mut self,
        session_id: &str,
        tool: &str,
        path: &str,
        now: std::time::Instant,
    ) -> BrowseAuditAction {
        let dedup_key = (session_id.to_string(), tool.to_string(), path.to_string());
        if self
            .dedup
            .get(&dedup_key)
            .is_some_and(|t| now.saturating_duration_since(*t) < BROWSE_AUDIT_DEDUP_WINDOW)
        {
            return BrowseAuditAction::Skip;
        }
        if self.dedup.len() >= MAX_BROWSE_DEDUP_ENTRIES {
            self.dedup
                .retain(|_, t| now.saturating_duration_since(*t) < BROWSE_AUDIT_DEDUP_WINDOW);
            if self.dedup.len() >= MAX_BROWSE_DEDUP_ENTRIES {
                self.dedup.clear();
            }
        }
        self.dedup.insert(dedup_key, now);

        if !self.sessions.contains_key(session_id)
            && self.sessions.len() >= MAX_BROWSE_AUDIT_SESSIONS
        {
            self.sessions.retain(|_, b| !b.pending.is_empty());
            if self.sessions.len() >= MAX_BROWSE_AUDIT_SESSIONS {
                return BrowseAuditAction::FlushNow(vec![(tool.to_string(), path.to_string())]);
            }
        }

        let bucket = self
            .sessions
            .entry(session_id.to_string())
            .or_insert_with(|| BrowseSessionBucket {
                last_flush: None,
                pending: Vec::new(),
                flush_scheduled: false,
            });
        bucket.pending.push((tool.to_string(), path.to_string()));

        let due_by_time = bucket
            .last_flush
            .is_none_or(|t| now.saturating_duration_since(t) >= BROWSE_AUDIT_COALESCE_WINDOW);
        if due_by_time || bucket.pending.len() >= MAX_BROWSE_PENDING_PER_SESSION {
            bucket.last_flush = Some(now);
            let batch = std::mem::take(&mut bucket.pending);
            return BrowseAuditAction::FlushNow(batch);
        }

        if !bucket.flush_scheduled {
            bucket.flush_scheduled = true;
            return BrowseAuditAction::ScheduleDelayed;
        }
        BrowseAuditAction::Skip
    }

    fn drain_scheduled(
        &mut self,
        session_id: &str,
        now: std::time::Instant,
    ) -> Vec<(String, String)> {
        let Some(bucket) = self.sessions.get_mut(session_id) else {
            return Vec::new();
        };
        bucket.flush_scheduled = false;
        if bucket.pending.is_empty() {
            return Vec::new();
        }
        bucket.last_flush = Some(now);
        std::mem::take(&mut bucket.pending)
    }
}

static BROWSE_AUDIT_COALESCER: std::sync::LazyLock<std::sync::Mutex<BrowseAuditCoalescer>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(BrowseAuditCoalescer::default()));

fn build_browse_audit_record(session_id: String, batch: &[(String, String)]) -> AuditRecord {
    if batch.len() == 1 {
        let (tool, path) = &batch[0];
        AuditRecord {
            ts: OffsetDateTime::now_utc(),
            session: session_id,
            kind: AuditKind::ToolCall,
            tool: Some(tool.clone()),
            decision: None,
            detail: format!("workspace browse: {path}"),
        }
    } else {
        let summary = batch
            .iter()
            .map(|(tool, path)| format!("{tool}:{path}"))
            .collect::<Vec<_>>()
            .join(", ");
        AuditRecord {
            ts: OffsetDateTime::now_utc(),
            session: session_id,
            kind: AuditKind::ToolCall,
            tool: Some("workspace.browse".to_string()),
            decision: None,
            detail: format!("workspace browse (coalesced {}): {summary}", batch.len()),
        }
    }
}

/// 只读浏览审计（按路径 5s 去重 + 按会话 2s 异步批量合并，减轻高频切换文件树时的 SQLite 零碎写事务）。
async fn record_audit(runtime: &minicoding_core::runtime::Runtime, tool: &str, path: &str) {
    let session_id = runtime.session().id.clone();
    let action = {
        let mut coalescer = BROWSE_AUDIT_COALESCER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        coalescer.ingest(&session_id, tool, path, std::time::Instant::now())
    };
    match action {
        BrowseAuditAction::Skip => {}
        BrowseAuditAction::FlushNow(batch) => {
            if batch.is_empty() {
                return;
            }
            let rec = build_browse_audit_record(session_id, &batch);
            if let Err(e) = runtime.audit().record(rec).await {
                tracing::warn!(error = %e, "workspace audit record failed");
            }
        }
        BrowseAuditAction::ScheduleDelayed => {
            let audit = runtime.audit().clone();
            tokio::spawn(async move {
                tokio::time::sleep(BROWSE_AUDIT_COALESCE_WINDOW).await;
                let batch = {
                    let mut coalescer = BROWSE_AUDIT_COALESCER
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    coalescer.drain_scheduled(&session_id, std::time::Instant::now())
                };
                if batch.is_empty() {
                    return;
                }
                let rec = build_browse_audit_record(session_id, &batch);
                if let Err(e) = audit.record(rec).await {
                    tracing::warn!(error = %e, "coalesced workspace audit record failed");
                }
            });
        }
    }
}

/// 把 `FileChange` 转为前端 DTO（tag 序列化，`minicoding_protocol::workspace`；统一经 C-04 脱敏防密钥外泄）。
fn to_dto(change: &minicoding_core::journal::FileChange) -> WorkspaceFileChange {
    use minicoding_core::journal::FileChange;
    let text = |b: &[u8]| {
        let raw = String::from_utf8_lossy(b);
        minicoding_core::policy::redact(&raw)
    };
    match change {
        FileChange::Written {
            path,
            before,
            after,
        } => WorkspaceFileChange::Written {
            path: path.to_string(),
            before: before.as_ref().map(|b| text(b)),
            after: text(after),
        },
        FileChange::Edited {
            path,
            before,
            after,
        } => WorkspaceFileChange::Edited {
            path: path.to_string(),
            before: text(before),
            after: text(after),
        },
        FileChange::Deleted { path, content } => WorkspaceFileChange::Deleted {
            path: path.to_string(),
            content: text(content),
        },
        FileChange::Created { path, content } => WorkspaceFileChange::Created {
            path: path.to_string(),
            content: text(content),
        },
    }
}

/// `ToolError` → `HttpError`（越界映射 403，C-03 语义暴露给前端）。
fn http_err_from_tool(e: &minicoding_core::model::ToolError) -> HttpError {
    use minicoding_core::model::ToolError;
    let status = match e {
        ToolError::PathEscaped(_) => StatusCode::FORBIDDEN,
        ToolError::NotFound(_) => StatusCode::NOT_FOUND,
        _ => StatusCode::BAD_REQUEST,
    };
    HttpError {
        status,
        message: e.to_string(),
    }
}

fn io_err(path: &camino::Utf8Path, e: &std::io::Error) -> HttpError {
    let status = if e.kind() == std::io::ErrorKind::NotFound {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    HttpError {
        status,
        message: format!("{}: {e}", path.as_str()),
    }
}

fn io_err_any(e: &std::io::Error) -> HttpError {
    HttpError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use axum::http::StatusCode;
    use camino::Utf8PathBuf;
    use minicoding_core::journal::FileChange;

    #[test]
    fn file_change_to_dto_roundtrip() {
        let changes = vec![
            FileChange::Written {
                path: Utf8PathBuf::from("a.txt"),
                before: None,
                after: b"hello".to_vec(),
            },
            FileChange::Edited {
                path: Utf8PathBuf::from("b.txt"),
                before: b"old".to_vec(),
                after: b"new".to_vec(),
            },
            FileChange::Deleted {
                path: Utf8PathBuf::from("c.txt"),
                content: b"gone".to_vec(),
            },
            FileChange::Created {
                path: Utf8PathBuf::from("d.txt"),
                content: b"fresh".to_vec(),
            },
        ];
        for c in &changes {
            let dto = to_dto(c);
            let json = serde_json::to_value(&dto).expect("dto serializable");
            // tag 序列化：kind 字段区分四种变体
            assert!(json.get("kind").is_some(), "dto must carry kind tag");
            assert!(json.get("path").is_some(), "dto must carry path");
        }
        // 具体形态校验（前端依赖 tag 字段）
        let written = to_dto(&changes[0]);
        assert!(
            serde_json::to_value(&written)
                .unwrap()
                .get("kind")
                .unwrap()
                .is_string()
        );
    }

    #[test]
    fn path_escape_maps_to_forbidden() {
        let e = minicoding_core::model::ToolError::PathEscaped("../escape".to_string());
        let http = http_err_from_tool(&e);
        assert_eq!(http.status, StatusCode::FORBIDDEN);
    }

    #[test]
    fn not_found_maps_to_404() {
        let e = minicoding_core::model::ToolError::NotFound("missing".to_string());
        let http = http_err_from_tool(&e);
        assert_eq!(http.status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn io_not_found_maps_to_404() {
        let http = io_err(
            &Utf8PathBuf::from("/tmp/nope.txt"),
            &std::io::Error::new(std::io::ErrorKind::NotFound, "nope"),
        );
        assert_eq!(http.status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn trim_incomplete_utf8_tail_avoids_replacement_char_on_truncated_boundary() {
        let full = "abc中".as_bytes();
        let cut = &full[..5];
        let trimmed_len = trim_incomplete_utf8_tail(cut, true);
        assert_eq!(trimmed_len, 3);
        assert_eq!(String::from_utf8_lossy(&cut[..trimmed_len]), "abc");
        assert_eq!(trim_incomplete_utf8_tail(full, false), full.len());
    }

    #[test]
    fn browse_audit_coalescer_dedups_and_batches_rapid_clicks() {
        let mut c = BrowseAuditCoalescer::default();
        let t0 = std::time::Instant::now();

        // 首次点击立即落盘
        assert!(matches!(
            c.ingest("s1", "workspace.list", "src", t0),
            BrowseAuditAction::FlushNow(ref b) if b.len() == 1
        ));
        // 窗口内重复点击同一路径被去重
        assert!(matches!(
            c.ingest(
                "s1",
                "workspace.list",
                "src",
                t0 + std::time::Duration::from_millis(500)
            ),
            BrowseAuditAction::Skip
        ));
        // 窗口内高频切换多个不同目录：首次排期延迟合并，后续静默入队
        assert!(matches!(
            c.ingest(
                "s1",
                "workspace.list",
                "src/a",
                t0 + std::time::Duration::from_millis(600)
            ),
            BrowseAuditAction::ScheduleDelayed
        ));
        assert!(matches!(
            c.ingest(
                "s1",
                "workspace.read",
                "src/a/lib.rs",
                t0 + std::time::Duration::from_millis(700)
            ),
            BrowseAuditAction::Skip
        ));
        // 到期后合并为一条批量审计记录
        let batch = c.drain_scheduled("s1", t0 + BROWSE_AUDIT_COALESCE_WINDOW);
        assert_eq!(batch.len(), 2);
        let rec = build_browse_audit_record("s1".to_string(), &batch);
        assert!(rec.detail.contains("coalesced 2"), "{}", rec.detail);
        assert!(rec.detail.contains("workspace.list:src/a"));
        assert!(rec.detail.contains("workspace.read:src/a/lib.rs"));
    }
}
