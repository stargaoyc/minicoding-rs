//! HTTP 会话控制面端点（见 `docs/api.md` §4.2）。
//!
//! - `POST /sessions/{id}/compact`：主动执行增量结构化压缩（支持可选 `focus`）；
//! - `GET  /sessions/{id}/context`：返回 System / Tools / History / 高低水位占用透视；
//! - `POST /sessions/{id}/rewind`：经 Shadow Git 检查点回溯代码与/或对话；
//! - `POST /sessions/{id}/redo-rewind`：撤销最近一次 `/rewind`；
//! - `GET  /sessions/{id}/cost`：返回实时 token 用量、Prompt Cache 命中率与美元成本；
//! - `POST /sessions/{id}/title`：重命名并锁定会话标题（`title_locked = 1`，对齐 ACP `session/set_title`）；
//! - `POST /config/probe-models`：短超时探测 `OpenAI` 兼容网关 `GET <api_base>/models` 可用模型列表。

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

/// `POST /sessions/{id}/model` 请求体。
#[derive(Debug, Deserialize)]
pub struct SetModelBody {
    pub model: String,
}

/// `POST /sessions/{id}/model` — 会话内热切换模型（窗口缩小时自动触发预压缩）。
///
/// # Errors
/// 会话不存在返回 404；模型名为空或过长返回 400；Actor 已关闭返回 500。
pub async fn set_session_model(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Json(body): Json<SetModelBody>,
) -> Result<Json<serde_json::Value>, HttpError> {
    let model = body.model.trim();
    if model.is_empty() || model.len() > 160 || model.chars().any(char::is_control) {
        return Err(HttpError {
            status: StatusCode::BAD_REQUEST,
            message: "model 名称不能为空、不得包含控制字符且长度不得超过 160 字符".to_string(),
        });
    }
    let session = state.mgr.get_or_load(&session_id).await?;
    session
        .actor
        .set_model(model.to_string())
        .await
        .map_err(map_runtime_err)?;
    tracing::info!(session = %session_id, model, "session model switched via HTTP");
    Ok(Json(serde_json::json!({ "ok": true, "model": model })))
}

/// `POST /sessions/{id}/compact` `focus` 指令最大字符上限（C-07 防异常超长聚焦文本灌爆摘要提示词）。
const MAX_COMPACT_FOCUS_CHARS: usize = 2048;

/// `POST /sessions/{id}/compact` — 主动触发增量结构化上下文压缩。
///
/// # Errors
/// 会话不存在返回 404；`focus` 超长返回 400；正在运行 turn 返回 409；压缩失败返回 500。
pub async fn compact_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    body: Option<Json<CompactBody>>,
) -> Result<Json<serde_json::Value>, HttpError> {
    let focus = body.and_then(|Json(b)| b.focus);
    if focus
        .as_deref()
        .is_some_and(|f| f.chars().count() > MAX_COMPACT_FOCUS_CHARS)
    {
        return Err(HttpError {
            status: StatusCode::BAD_REQUEST,
            message: format!("compact focus exceeds {MAX_COMPACT_FOCUS_CHARS} characters limit"),
        });
    }
    let session = state.mgr.get_or_load(&session_id).await?;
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

/// `POST /sessions/{id}/title` 请求体。
#[derive(Debug, Deserialize)]
pub struct SetTitleBody {
    pub title: String,
}

/// `POST /config/probe-models` 请求体（可选指定待探测的 `api_base`）。
#[derive(Debug, Default, Deserialize)]
pub struct ProbeModelsBody {
    #[serde(default)]
    pub api_base: Option<String>,
}

/// 判定两个 HTTP(S) URL 是否严格同源（scheme + host + effective port，且不含 `@` userinfo），
/// 防止用户传入第三方 `api_base` 时将服务端持有的云端 `api_key` 转发至外部主机（SSRF 凭证外泄防护，C-04）。
pub(super) fn same_url_origin(a: &str, b: &str) -> bool {
    fn parse_origin(raw: &str) -> Option<(String, String, u16)> {
        let uri = raw.trim().parse::<axum::http::Uri>().ok()?;
        let scheme = uri.scheme_str()?.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return None;
        }
        let authority = uri.authority()?;
        if authority.as_str().contains('@') {
            return None;
        }
        let host = uri.host()?.to_ascii_lowercase();
        let default_port = if scheme == "https" { 443 } else { 80 };
        let port = uri.port_u16().unwrap_or(default_port);
        Some((scheme, host, port))
    }
    parse_origin(a)
        .zip(parse_origin(b))
        .is_some_and(|(oa, ob)| oa == ob)
}

/// `POST /sessions/{id}/title` — 重命名并锁定会话标题（免冷会话懒加载，对齐 ACP `session/set_title`）。
///
/// # Errors
/// 标题为空返回 400；会话不存在返回 404；存储写入失败返回 500。
pub async fn set_session_title(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Json(body): Json<SetTitleBody>,
) -> Result<Json<serde_json::Value>, HttpError> {
    const MAX_TITLE_CHARS: usize = 120;
    let normalized: String = body
        .title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_TITLE_CHARS)
        .collect();
    if normalized.is_empty() {
        return Err(HttpError {
            status: StatusCode::BAD_REQUEST,
            message: "会话标题不能为空".to_string(),
        });
    }
    let updated = state
        .mgr
        .set_session_title(&session_id, &normalized)
        .await?;
    if !updated {
        return Err(HttpError {
            status: StatusCode::NOT_FOUND,
            message: format!("session {session_id} not found"),
        });
    }
    Ok(Json(serde_json::json!({
        "ok": true,
        "title": normalized,
    })))
}

/// `POST /config/probe-models` — 短超时（3s）探测 `OpenAI` 兼容网关可用模型列表（供 Web `SetupDialog` 下拉选择）。
///
/// 安全约束（C-04）：
/// - 本机环回目标绝不发送任何云端密钥；
/// - 仅当探测目标与服务端已配置的 `state.cfg.api_base` **严格同源**时才附带服务端凭证，
///   防止借任意外部 `api_base` 窃取服务端 API Key。
///
/// # Errors
/// URL 非法返回 400；探测网络/上游失败返回 502。
pub async fn probe_models(
    State(state): State<AppState>,
    body: Option<Json<ProbeModelsBody>>,
) -> Result<Json<serde_json::Value>, HttpError> {
    let default_base = if state.cfg.api_base.trim().is_empty() {
        "https://api.openai.com/v1"
    } else {
        state.cfg.api_base.trim()
    };
    let effective_base = body
        .as_ref()
        .and_then(|Json(b)| b.api_base.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_base);

    let effective_key = if minicoding_providers::is_loopback_api_base(effective_base)
        || !same_url_origin(effective_base, default_base)
    {
        String::new()
    } else {
        crate::sdk::cred::resolve_effective_api_key(
            None,
            effective_base,
            default_base,
            &state.cfg.api_key,
            true,
        )
    };

    let models = minicoding_providers::probe_openai_models(
        effective_base,
        &effective_key,
        std::time::Duration::from_secs(3),
    )
    .await
    .map_err(|e| {
        let status = match e {
            minicoding_core::model::LlmError::Config(_) => StatusCode::BAD_REQUEST,
            _ => StatusCode::BAD_GATEWAY,
        };
        HttpError {
            status,
            message: format!("探测模型失败: {e}"),
        }
    })?;

    Ok(Json(serde_json::json!({
        "api_base": effective_base,
        "models": models,
    })))
}

#[allow(clippy::needless_pass_by_value)]
fn map_runtime_err(err: minicoding_core::model::RuntimeError) -> HttpError {
    let status = match &err {
        minicoding_core::model::RuntimeError::TurnInProgress => StatusCode::CONFLICT,
        minicoding_core::model::RuntimeError::Config(msg)
            if msg.contains("no entries")
                || msg.contains("mismatch")
                || msg.contains("无法仅回溯")
                || msg.contains("已发生压缩") =>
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
