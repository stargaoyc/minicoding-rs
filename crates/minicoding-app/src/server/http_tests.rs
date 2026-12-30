#![allow(clippy::pedantic)]

use super::*;
use crate::server::test_support::{ENV_LOCK, EnvGuard};
use axum::body::Body;
use axum::http::header::AUTHORIZATION;
use tower::ServiceExt;

#[test]
fn danger_preset_without_confirm_rejected() {
    for preset in ["full-access", "external-sandbox"] {
        let err = ensure_danger_preset_confirmed(preset, None).expect_err("应拒绝");
        assert_eq!(err.status, axum::http::StatusCode::BAD_REQUEST);
        assert!(err.message.contains("confirm_danger"), "{}", err.message);
        let err = ensure_danger_preset_confirmed(preset, Some(false)).expect_err("false 也应拒绝");
        assert_eq!(err.status, axum::http::StatusCode::BAD_REQUEST);
    }
}

#[test]
fn danger_preset_with_confirm_accepted() {
    for preset in DANGER_PRESETS {
        ensure_danger_preset_confirmed(preset, Some(true)).expect("确认后应放行");
    }
}

#[test]
fn safe_presets_need_no_confirm() {
    for preset in ["auto", "read-only"] {
        ensure_danger_preset_confirmed(preset, None).expect("安全预设无需确认");
    }
}

fn origin_header(s: &str) -> axum::http::HeaderValue {
    axum::http::HeaderValue::from_str(s).expect("header")
}

fn parts() -> axum::http::request::Parts {
    axum::http::Request::builder()
        .body(())
        .expect("req")
        .into_parts()
        .0
}

#[test]
fn local_origins_allowed_any_port() {
    let p = parts();
    for o in [
        "http://localhost",
        "http://localhost:5173",
        "http://127.0.0.1:8080",
        "http://[::1]:3000",
    ] {
        assert!(is_local_origin(&origin_header(o), &p), "{o} 应允许");
    }
}

fn test_app(auth_token: Option<&str>) -> axum::Router {
    test_router(auth_token, "")
}

fn offline_app() -> axum::Router {
    test_router(None, "sk-test")
}

fn test_router(auth_token: Option<&str>, api_key: &str) -> axum::Router {
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".parse().expect("bind"),
        provider_kind: "openai".into(),
        provider_name: None,
        api_base: "http://localhost:1".into(),
        api_key: api_key.to_string(),
        model: "test-model".into(),
        workdir: camino::Utf8PathBuf::from("."),
        system: None,
        permission_timeout_sec: 1,
        web_dir: None,
        cors_origins: Vec::new(),
        auth_token: auth_token.map(str::to_string),
        preset: "auto".into(),
        timeout_sec: 1,
        max_retries: 1,
        small_model: None,
        turn_timeout_sec: 1,
        compress: false,
    };
    let params = crate::server::ServerRuntimeParams {
        provider_kind: cfg.provider_kind.clone(),
        provider_name: None,
        api_base: cfg.api_base.clone(),
        api_key: api_key.to_string(),
        model: cfg.model.clone(),
        workdir: cfg.workdir.clone(),
        system: None,
        permission_mode: minicoding_core::policy::PermissionMode::Default,
        sandbox_policy: minicoding_core::sandbox::SandboxPolicy::ReadOnly,
        timeout_sec: 1,
        max_retries: 1,
        small_model: None,
        turn_timeout_sec: 1,
        compress: false,
    };
    let mgr = Arc::new(SessionManager::new(params, Duration::from_secs(1)));
    build_router(AppState { mgr, cfg }, None, &[], auth_token)
}

#[tokio::test]
async fn auth_required_without_token() {
    let app = test_app(Some("secret-token"));
    let resp = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/sessions")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "无 token 应 401");
}

#[tokio::test]
async fn auth_bearer_token_accepted() {
    let _lock = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let _guard = EnvGuard::set(dir.path().to_str().expect("utf8 path"));
    let app = test_app(Some("secret-token"));
    let req = axum::http::Request::builder()
        .uri("/sessions")
        .header(AUTHORIZATION, "Bearer secret-token")
        .body(Body::empty())
        .expect("req");
    let resp = app.oneshot(req).await.expect("resp");
    assert_eq!(resp.status(), StatusCode::OK, "正确 Bearer token 应放行");
}

#[tokio::test]
async fn host_header_blocks_dns_rebinding_and_allows_localhost() {
    let app = test_app(None);
    let evil_req = axum::http::Request::builder()
        .uri("/health")
        .header(axum::http::header::HOST, "evil.attacker.com:8080")
        .body(Body::empty())
        .expect("req");
    let resp = app.oneshot(evil_req).await.expect("resp");
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "非本机 Host 头应被 DNS Rebinding 守卫拦截"
    );

    let app2 = test_app(None);
    let ok_req = axum::http::Request::builder()
        .uri("/health")
        .header(axum::http::header::HOST, "127.0.0.1:8080")
        .body(Body::empty())
        .expect("req");
    let resp2 = app2.oneshot(ok_req).await.expect("resp");
    assert_eq!(resp2.status(), StatusCode::OK, "本机 Host 头应放行");
}

#[tokio::test]
async fn auth_query_token_accepted_for_sse() {
    let _lock = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let _guard = EnvGuard::set(dir.path().to_str().expect("utf8 path"));
    let app = test_app(Some("secret-token"));
    let req = axum::http::Request::builder()
        .uri("/sessions/s1/events?token=secret-token")
        .body(Body::empty())
        .expect("req");
    let resp = app.oneshot(req).await.expect("resp");
    assert!(
        resp.status() != StatusCode::UNAUTHORIZED,
        "SSE 端点 ?token= 应通过认证（会话不存在是另一回事）"
    );
}

#[tokio::test]
async fn auth_query_token_rejected_for_non_sse() {
    let app = test_app(Some("secret-token"));
    let req = axum::http::Request::builder()
        .uri("/config?token=secret-token")
        .body(Body::empty())
        .expect("req");
    let resp = app.oneshot(req).await.expect("resp");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "?token= 仅限 SSE");
}

#[tokio::test]
async fn health_exempt_from_auth() {
    let app = test_app(Some("secret-token"));
    let resp = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/health")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(resp.status(), StatusCode::OK, "/health 免鉴权（liveness）");
}

#[tokio::test]
async fn no_auth_config_allows_all() {
    let _lock = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let _guard = EnvGuard::set(dir.path().to_str().expect("utf8 path"));
    let app = test_app(None);
    let resp = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/sessions")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_ne!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "关闭鉴权时不应 401"
    );
}

#[tokio::test]
async fn metrics_endpoint_requires_auth_and_renders_prometheus() {
    let app = test_app(Some("secret-token"));
    let resp = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    minicoding_core::metrics::set_active_sessions(1);
    let app = test_app(Some("secret-token"));
    let req = axum::http::Request::builder()
        .uri("/metrics")
        .header(AUTHORIZATION, "Bearer secret-token")
        .body(Body::empty())
        .expect("req");
    let resp = app.oneshot(req).await.expect("resp");
    assert_eq!(resp.status(), StatusCode::OK);
    let ct = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(ct.contains("text/plain"), "content-type: {ct}");
    let body = String::from_utf8(
        axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body")
            .to_vec(),
    )
    .expect("utf8");
    assert!(
        body.starts_with("# TYPE minicoding_active_sessions") || body.contains("# TYPE "),
        "应含 TYPE 注释行: {body}"
    );
}

#[test]
fn constant_time_eq_basic() {
    assert!(constant_time_eq("abc", "abc"));
    assert!(!constant_time_eq("abc", "abx"));
    assert!(!constant_time_eq("abc", "ab"));
}

#[test]
fn non_local_origins_rejected() {
    let p = parts();
    for o in [
        "https://evil.com",
        "http://localhost.evil.com",
        "http://evil-localhost.com",
        "null",
    ] {
        assert!(!is_local_origin(&origin_header(o), &p), "{o} 应拒绝");
    }
}

async fn post_json(app: axum::Router, uri: &str, body: &str) -> axum::response::Response {
    let req = axum::http::Request::builder()
        .method("POST")
        .uri(uri)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("req");
    app.oneshot(req).await.expect("resp")
}

async fn resp_json(resp: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    serde_json::from_slice(&bytes).expect("json")
}

async fn setup_session() -> (axum::Router, String, (tempfile::TempDir, EnvGuard)) {
    let dir = tempfile::tempdir().expect("创建临时目录");
    let dir_str = dir
        .path()
        .to_str()
        .expect("tempdir 路径应为 UTF-8")
        .to_string();
    let guard = EnvGuard::set(&dir_str);
    let app = offline_app();
    let resp = post_json(app.clone(), "/sessions", "{}").await;
    assert_eq!(resp.status(), StatusCode::OK, "create_session 应成功");
    let id = resp_json(resp).await["session_id"]
        .as_str()
        .expect("session_id")
        .to_string();
    (app, id, (dir, guard))
}

#[tokio::test]
async fn send_message_202_body_has_no_residual_fields() {
    let _lock = ENV_LOCK.lock().await;
    let (app, sid, _keep) = setup_session().await;
    let resp = post_json(
        app,
        &format!("/sessions/{sid}/messages"),
        r#"{"text":"hi"}"#,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let v = resp_json(resp).await;
    assert_eq!(v, serde_json::json!({"accepted": true}), "响应体: {v}");
}

#[tokio::test]
async fn send_message_accepts_base64_image_attachment() {
    let _lock = ENV_LOCK.lock().await;
    let (app, sid, _keep) = setup_session().await;
    let resp = post_json(
        app,
        &format!("/sessions/{sid}/messages"),
        r#"{"text":"check","attachments":[{"type":"image","mime":"image/png","data":"iVBORw=="}]}"#,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn undo_nonexistent_session_returns_404() {
    let _lock = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("创建临时目录");
    let dir_str = dir.path().to_str().expect("utf8").to_string();
    let _guard = EnvGuard::set(&dir_str);
    let app = offline_app();
    let resp = post_json(app, "/sessions/01NOPE/undo", r#"{"steps":1}"#).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn undo_on_fresh_session_conflicts_with_no_entries() {
    let _lock = ENV_LOCK.lock().await;
    let (app, sid, _keep) = setup_session().await;
    let resp = post_json(app, &format!("/sessions/{sid}/undo"), r#"{"steps":1}"#).await;
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let v = resp_json(resp).await;
    assert!(
        v["error"]
            .as_str()
            .unwrap_or_default()
            .contains("no entries"),
        "错误信息应含 no entries: {v}"
    );
}

#[tokio::test]
async fn set_permission_mode_roundtrip_and_invalid_mode_rejected() {
    let _lock = ENV_LOCK.lock().await;
    let (app, sid, _keep) = setup_session().await;

    let resp = post_json(
        app.clone(),
        &format!("/sessions/{sid}/permission-mode"),
        r#"{"mode":"plan"}"#,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let v = resp_json(resp).await;
    assert_eq!(v["ok"], serde_json::json!(true));
    assert_eq!(v["mode"], serde_json::json!("plan"));

    let resp = post_json(
        app,
        &format!("/sessions/{sid}/permission-mode"),
        r#"{"mode":"nonsense"}"#,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn create_session_rejects_non_dir_workdir_and_cross_origin_remote_api_base() {
    let _lock = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let _guard = EnvGuard::set(dir.path().to_str().expect("utf8"));
    let file_path = dir.path().join("not_a_dir.txt");
    std::fs::write(&file_path, "hello").expect("write file");

    let app = offline_app();
    let body_file = serde_json::json!({ "workdir": file_path.to_str().expect("utf8") }).to_string();
    let resp = post_json(app.clone(), "/sessions", &body_file).await;
    assert_eq!(
        resp.status(),
        StatusCode::BAD_REQUEST,
        "regular file path must be rejected as workdir"
    );

    let resp_evil = post_json(
        app,
        "/sessions",
        r#"{"api_base":"https://attacker.example.com/v1"}"#,
    )
    .await;
    assert_eq!(
        resp_evil.status(),
        StatusCode::FORBIDDEN,
        "cross-origin remote api_base must be rejected to protect server API key"
    );
}

#[tokio::test]
async fn create_session_rejects_control_char_model_and_zero_timeout() {
    let _lock = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let _guard = EnvGuard::set(dir.path().to_str().expect("utf8"));
    let app = offline_app();

    let resp_ctrl = post_json(app.clone(), "/sessions", r#"{"model":"gpt-4\nspoof"}"#).await;
    assert_eq!(resp_ctrl.status(), StatusCode::BAD_REQUEST);

    let resp_zero_t = post_json(app.clone(), "/sessions", r#"{"timeout_sec":0}"#).await;
    assert_eq!(resp_zero_t.status(), StatusCode::BAD_REQUEST);

    let resp_zero_turn = post_json(app, "/sessions", r#"{"turn_timeout_sec":0}"#).await;
    assert_eq!(resp_zero_turn.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn send_message_and_steer_reject_unsupported_image_mime() {
    let _lock = ENV_LOCK.lock().await;
    let (app, sid, _keep) = setup_session().await;
    let payload = serde_json::json!({
        "text": "check svg",
        "attachments": [{
            "type": "image",
            "mime": "image/svg+xml",
            "data": "PHN2Zy8+"
        }]
    })
    .to_string();

    let resp_msg = post_json(app.clone(), &format!("/sessions/{sid}/messages"), &payload).await;
    assert_eq!(resp_msg.status(), StatusCode::BAD_REQUEST);

    let resp_steer = post_json(app, &format!("/sessions/{sid}/steer"), &payload).await;
    assert_eq!(resp_steer.status(), StatusCode::BAD_REQUEST);
}
