//! HTTP 会话高级控制面端点（RFC-0004 Track 4 & Track 5：从 `http.rs` 拆分以控制单文件体积）。
//!
//! - `POST /sessions/{id}/compact`：主动执行正交 V2 结构化压缩（支持可选 `focus`）；
//! - `GET  /sessions/{id}/context`：返回 System / Tools / History / 高低水位占用透视；
//! - `POST /sessions/{id}/rewind`：经 Shadow Git 检查点回溯代码与/或对话；
//! - `POST /sessions/{id}/redo-rewind`：撤销最近一次 `/rewind`；
//! - `GET  /sessions/{id}/cost`：返回实时 token 用量、Prompt Cache 命中率与美元成本。

use crate::server::http::{AppState, HttpError};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Json;
use minicoding_core::journal::RewindMode;
use serde::Deserialize;

/// `POST /sessions/{id}/compact` 请求体。
#[derive(Debug, Default, Deserialize)]
pub struct CompactBody {
    #[serde(default)]
    pub focus: Option<String>,
}

/// `POST /sessions/{id}/rewind` 请求体。
#[derive(Debug, Default, Deserialize)]
pub struct RewindBody {
    #[serde(default)]
    pub steps: usize,
    #[serde(default)]
    pub mode: RewindMode,
}

/// `POST /sessions/{id}/compact` — 主动触发正交 V2 结构化上下文压缩。
///
/// # Errors
/// 会话不存在返回 404；正在运行 turn 返回 409；压缩失败返回 500。
pub async fn compact_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    body: Option<Json<CompactBody>>,
) -> Result<Json<serde_json::Value>, HttpError> {
    let session = state.mgr.get_or_load(&session_id).await?;
    let focus = body.and_then(|Json(b)| b.focus);
    let summary = session
        .actor
        .compact(focus)
        .await
        .map_err(map_runtime_err)?;
    Ok(Json(serde_json::json!({
        "tokens_before": summary.tokens_before,
        "tokens_after": summary.tokens_after,
        "masked_count": summary.masked_count,
        "summarized_count": summary.summarized_count,
        "truncated_count": summary.truncated_count,
    })))
}

/// `GET /sessions/{id}/context` — 返回会话上下文空间占用透视。
///
/// # Errors
/// 会话不存在返回 404；Actor 已关闭返回 500。
pub async fn context_breakdown(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> Result<Json<serde_json::Value>, HttpError> {
    let session = state.mgr.get_or_load(&session_id).await?;
    let b = session
        .actor
        .context_breakdown()
        .await
        .map_err(map_runtime_err)?;
    Ok(Json(serde_json::json!({
        "context_window": b.context_window,
        "high_watermark": b.high_watermark,
        "low_watermark": b.low_watermark,
        "used_tokens": b.used_tokens(),
        "free_until_compact": b.free_until_compact(),
        "system_tokens": b.system_tokens,
        "tools_tokens": b.tools_tokens,
        "history_tokens": b.history_tokens,
        "message_count": b.message_count,
    })))
}

/// `POST /sessions/{id}/rewind` — 经独立 Shadow Git 检查点回溯代码与/或对话。
///
/// # Errors
/// 会话不存在返回 404；运行中 turn 返回 409；无检查点或分支不匹配返回 409。
pub async fn rewind_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    body: Option<Json<RewindBody>>,
) -> Result<Json<serde_json::Value>, HttpError> {
    let session = state.mgr.get_or_load(&session_id).await?;
    let req = body.map_or_else(RewindBody::default, |Json(b)| b);
    let report = session
        .actor
        .rewind(req.steps.max(1), req.mode)
        .await
        .map_err(map_runtime_err)?;
    // C-28：/rewind 反向恢复同样落审计日志（摘要级别，与 /undo 保持一致）
    let rec = minicoding_core::storage::AuditRecord {
        ts: time::OffsetDateTime::now_utc(),
        session: session.runtime.session().id.clone(),
        kind: minicoding_core::storage::AuditKind::ToolCall,
        tool: Some("rewind".to_string()),
        decision: None,
        detail: format!(
            "http rewind: steps={} mode={:?} checkpoint={} tree_sha={} restored_messages={}",
            req.steps.max(1),
            report.mode,
            report.checkpoint_id,
            report.tree_sha,
            report.restored_message_count,
        ),
    };
    if let Err(e) = session.runtime.audit().record(rec).await {
        tracing::warn!(error = %e, "rewind audit record failed");
    }
    Ok(Json(serde_json::json!({
        "checkpoint_id": report.checkpoint_id,
        "tree_sha": report.tree_sha,
        "restored_message_count": report.restored_message_count,
        "mode": report.mode,
        "redo_available": report.redo_available,
    })))
}

/// `POST /sessions/{id}/redo-rewind` — 撤销最近一次 `/rewind`。
///
/// # Errors
/// 会话不存在返回 404；无 redo 快照或正在运行 turn 返回 409。
pub async fn redo_rewind_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> Result<Json<serde_json::Value>, HttpError> {
    let session = state.mgr.get_or_load(&session_id).await?;
    let report = session.actor.redo_rewind().await.map_err(map_runtime_err)?;
    let rec = minicoding_core::storage::AuditRecord {
        ts: time::OffsetDateTime::now_utc(),
        session: session.runtime.session().id.clone(),
        kind: minicoding_core::storage::AuditKind::ToolCall,
        tool: Some("redo_rewind".to_string()),
        decision: None,
        detail: format!(
            "http redo-rewind: mode={:?} checkpoint={} tree_sha={} restored_messages={}",
            report.mode, report.checkpoint_id, report.tree_sha, report.restored_message_count,
        ),
    };
    if let Err(e) = session.runtime.audit().record(rec).await {
        tracing::warn!(error = %e, "redo-rewind audit record failed");
    }
    Ok(Json(serde_json::json!({
        "checkpoint_id": report.checkpoint_id,
        "tree_sha": report.tree_sha,
        "restored_message_count": report.restored_message_count,
        "mode": report.mode,
        "redo_available": report.redo_available,
    })))
}

/// `GET /sessions/{id}/cost` — 返回本会话实时 token 用量、Prompt Cache 命中率与美元成本。
///
/// # Errors
/// 会话不存在返回 404；Actor 已关闭返回 500。
pub async fn session_cost(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> Result<Json<serde_json::Value>, HttpError> {
    let session = state.mgr.get_or_load(&session_id).await?;
    let s = session.actor.cost_stats().await.map_err(map_runtime_err)?;
    Ok(Json(serde_json::json!({
        "llm_calls": s.llm_calls,
        "input_tokens": s.input_tokens,
        "output_tokens": s.output_tokens,
        "cache_read_tokens": s.cache_read_tokens,
        "cache_write_tokens": s.cache_write_tokens,
        "cache_hit_ratio_pct": s.cache_hit_ratio_pct(),
        "total_cost_usd": s.total_cost_usd,
    })))
}

#[allow(clippy::needless_pass_by_value)]
fn map_runtime_err(err: minicoding_core::model::RuntimeError) -> HttpError {
    let status = match &err {
        minicoding_core::model::RuntimeError::TurnInProgress => StatusCode::CONFLICT,
        minicoding_core::model::RuntimeError::Config(msg)
            if msg.contains("no entries") || msg.contains("mismatch") =>
        {
            StatusCode::CONFLICT
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    HttpError {
        status,
        message: err.to_string(),
    }
}
