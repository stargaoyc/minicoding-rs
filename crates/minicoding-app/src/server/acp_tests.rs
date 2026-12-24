#![allow(clippy::pedantic)]
use super::*;
use camino::Utf8PathBuf;
use minicoding_core::policy::PermissionMode;
use minicoding_core::sandbox::SandboxPolicy;
use std::time::Duration;

fn test_params() -> ServerRuntimeParams {
    ServerRuntimeParams {
        provider_kind: "openai".to_string(),
        provider_name: None,
        api_base: "http://localhost:8080/v1".to_string(),
        api_key: "sk-test".to_string(),
        model: "gpt-4o".to_string(),
        workdir: Utf8PathBuf::from("."),
        system: None,
        permission_mode: PermissionMode::Default,
        sandbox_policy: SandboxPolicy::WorkspaceWrite {
            workdir: Utf8PathBuf::from("."),
            writable: Vec::new(),
        },
        timeout_sec: 120,
        max_retries: 3,
        small_model: None,
        turn_timeout_sec: 600,
        compress: true,
    }
}

fn empty_msg_rx() -> tokio::sync::mpsc::Receiver<serde_json::Value> {
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    std::mem::drop(tx);
    rx
}

async fn capture_stdout() -> (SharedStdout, tokio::io::DuplexStream) {
    let (client, server) = tokio::io::duplex(8 * 1024);
    let (_rx, tx) = tokio::io::split(client);
    let writer: Box<dyn AsyncWrite + Send + Unpin> = Box::new(tx);
    (Arc::new(Mutex::new(writer)), server)
}

async fn drain_reader(rx: &mut tokio::io::DuplexStream) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_millis(200), rx.read_to_end(&mut buf)).await;
    buf
}

#[tokio::test]
async fn read_message_parses_content_length_frame() {
    let body = br#"{"jsonrpc":"2.0","method":"initialize","id":1}"#;
    let frame = format!("Content-Length: {}\r\n\r\n", body.len());
    let mut input = Vec::new();
    input.extend_from_slice(frame.as_bytes());
    input.extend_from_slice(body);

    let mut reader = BufReader::new(std::io::Cursor::new(input));
    let payload = read_message(&mut reader).await.unwrap();
    assert_eq!(payload, body);
}

#[tokio::test]
async fn read_message_errors_without_content_length() {
    let frame = b"Content-Type: application/json\r\n\r\n{}";
    let mut reader = BufReader::new(std::io::Cursor::new(frame.to_vec()));
    let result = read_message(&mut reader).await;
    assert!(matches!(result, Err(AcpError::Frame(_))));
}

#[tokio::test]
async fn write_message_emits_content_length_header() {
    let (stdout, mut rx) = capture_stdout().await;
    let body = br#"{"hello":"world"}"#;
    write_message(&stdout, body).await.unwrap();
    drop(stdout);
    let captured = drain_reader(&mut rx).await;
    let raw = String::from_utf8_lossy(&captured);
    assert!(raw.starts_with("Content-Length: 17\r\n\r\n"));
    assert!(captured.ends_with(body));
}

#[tokio::test]
async fn handle_initialize_returns_agent_info_and_acp_v1_capabilities() {
    let (stdout, mut rx) = capture_stdout().await;
    handle_initialize(&stdout, Id::Number(1)).await.unwrap();
    drop(stdout);

    let captured = drain_reader(&mut rx).await;
    let raw = String::from_utf8_lossy(&captured);
    assert!(raw.contains("minicoding"));
    assert!(raw.contains("streaming"));
    assert!(raw.contains("\"protocolVersion\":1"));
    assert!(raw.contains("\"agentCapabilities\""));
    assert!(raw.contains("\"result\""));
}

#[tokio::test]
async fn acp_v1_session_new_and_set_mode_and_prompt_blocks_work() {
    let _lock = crate::server::test_support::ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let dir_str = dir.path().to_str().expect("utf8").to_string();
    let _guard = crate::server::test_support::EnvGuard::set(&dir_str);

    let mgr = Arc::new(SessionManager::new(test_params(), Duration::from_secs(5)));
    let (stdout, mut rx) = capture_stdout().await;
    let msg = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "session/new",
        "params": { "cwd": dir_str },
    });
    dispatch_message(
        mgr.clone(),
        &stdout,
        &mut empty_msg_rx(),
        Arc::new(tokio::sync::Mutex::new(())),
        &msg,
    )
    .await
    .unwrap();
    drop(stdout);
    let captured = drain_reader(&mut rx).await;
    let raw = String::from_utf8_lossy(&captured);
    let body = raw.split("\r\n\r\n").nth(1).expect("frame body");
    let parsed: serde_json::Value = serde_json::from_str(body).expect("json");
    let sid = parsed["result"]["sessionId"]
        .as_str()
        .expect("sessionId returned")
        .to_string();
    assert_eq!(
        parsed["result"]["conversation_id"].as_str(),
        Some(sid.as_str())
    );

    let (stdout2, mut rx2) = capture_stdout().await;
    let set_mode_msg = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 8,
        "method": "session/set_mode",
        "params": { "sessionId": sid, "modeId": "plan" },
    });
    dispatch_message(
        mgr.clone(),
        &stdout2,
        &mut empty_msg_rx(),
        Arc::new(tokio::sync::Mutex::new(())),
        &set_mode_msg,
    )
    .await
    .unwrap();
    drop(stdout2);
    let raw2 = String::from_utf8_lossy(&drain_reader(&mut rx2).await).into_owned();
    assert!(raw2.contains("\"modeId\":\"plan\""), "{raw2}");

    // Validate ACP v1 prompt content blocks extraction
    let p: PromptParams = serde_json::from_value(serde_json::json!({
        "sessionId": "s-1",
        "prompt": [
            { "type": "text", "text": "line 1" },
            { "type": "text", "text": "line 2" }
        ]
    }))
    .expect("parse v1 prompt");
    assert_eq!(p.into_user_input().expect("extract").text, "line 1\nline 2");
}

#[tokio::test]
async fn dispatch_unknown_method_returns_method_not_found() {
    let _lock = crate::server::test_support::ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let _guard = crate::server::test_support::EnvGuard::set(dir.path().to_str().expect("utf8"));
    let mgr = Arc::new(SessionManager::new(test_params(), Duration::from_secs(5)));
    let (stdout, mut rx) = capture_stdout().await;
    let msg = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 42,
        "method": "totally/unknown",
        "params": {},
    });
    dispatch_message(
        mgr,
        &stdout,
        &mut empty_msg_rx(),
        std::sync::Arc::new(tokio::sync::Mutex::new(())),
        &msg,
    )
    .await
    .unwrap();
    drop(stdout);
    let captured = drain_reader(&mut rx).await;
    let raw = String::from_utf8_lossy(&captured);
    assert!(raw.contains("-32601"));
}

#[tokio::test]
async fn dispatch_cancel_notification_for_nonexistent_session_is_no_op() {
    let _lock = crate::server::test_support::ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let _guard = crate::server::test_support::EnvGuard::set(dir.path().to_str().expect("utf8"));
    let mgr = Arc::new(SessionManager::new(test_params(), Duration::from_secs(5)));
    let (stdout, mut rx) = capture_stdout().await;
    let msg = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": {"sessionId": "nonexistent"},
    });
    let result = dispatch_message(
        mgr,
        &stdout,
        &mut empty_msg_rx(),
        std::sync::Arc::new(tokio::sync::Mutex::new(())),
        &msg,
    )
    .await;
    assert!(result.is_ok());
    drop(stdout);
    let captured = drain_reader(&mut rx).await;
    assert!(captured.is_empty(), "expected empty: captured");
}

#[tokio::test]
async fn shutdown_returns_shutdown_error() {
    let _lock = crate::server::test_support::ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let _guard = crate::server::test_support::EnvGuard::set(dir.path().to_str().expect("utf8"));
    let mgr = Arc::new(SessionManager::new(test_params(), Duration::from_secs(5)));
    let (stdout, _rx) = capture_stdout().await;
    let msg = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "shutdown",
    });
    let result = dispatch_message(
        mgr,
        &stdout,
        &mut empty_msg_rx(),
        std::sync::Arc::new(tokio::sync::Mutex::new(())),
        &msg,
    )
    .await;
    assert!(matches!(result, Err(AcpError::Shutdown)));
}

#[tokio::test]
async fn parse_id_handles_numbers_and_strings() {
    assert_eq!(
        parse_id(Some(&serde_json::json!(42))).unwrap(),
        Id::Number(42)
    );
    assert_eq!(
        parse_id(Some(&serde_json::json!("abc"))).unwrap(),
        Id::String("abc".to_string())
    );
    assert!(parse_id(None).is_err());
    assert!(parse_id(Some(&serde_json::json!(true))).is_err());
}

#[tokio::test]
async fn read_message_auto_detects_ndjson_and_content_length() {
    let ndjson_line = br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#;
    let mut ndjson_buf = ndjson_line.to_vec();
    ndjson_buf.push(b'\n');
    let mut reader = BufReader::new(std::io::Cursor::new(ndjson_buf));
    let (payload, fmt) = read_message_auto(&mut reader).await.expect("ndjson");
    assert_eq!(fmt, WireFormat::Ndjson);
    assert_eq!(payload, ndjson_line);

    let cl_frame = format!("Content-Length: {}\r\n\r\n", ndjson_line.len());
    let mut cl_buf = cl_frame.into_bytes();
    cl_buf.extend_from_slice(ndjson_line);
    let mut reader2 = BufReader::new(std::io::Cursor::new(cl_buf));
    let (payload2, fmt2) = read_message_auto(&mut reader2).await.expect("cl");
    assert_eq!(fmt2, WireFormat::ContentLength);
    assert_eq!(payload2, ndjson_line);
}

#[test]
fn acp_v1_tool_call_includes_locations_and_bidirectional_permission_and_elicitation() {
    use minicoding_core::policy::{Decision, PromptOption};

    let update = build_acp_v1_session_update(
        "sess-1",
        7,
        &EventKind::ToolCallStarted {
            call_id: "c-1".to_string(),
            tool: "fs.edit".to_string(),
            input: serde_json::json!({ "path": "src/main.rs", "line": 42 }),
        },
    )
    .expect("session/update");
    assert_eq!(update["params"]["update"]["sessionUpdate"], "tool_call");
    assert_eq!(update["params"]["update"]["kind"], "edit");
    assert_eq!(
        update["params"]["update"]["locations"][0]["path"],
        "src/main.rs"
    );
    assert_eq!(update["params"]["update"]["locations"][0]["line"], 42);

    let perm_req = build_acp_permission_request(
        10001,
        "sess-1",
        "perm-1",
        "fs.write",
        "write AGENTS.md",
        &[PromptOption::AllowOnce, PromptOption::DenyOnce],
    );
    assert_eq!(perm_req["method"], "session/request_permission");
    let opts = perm_req["params"]["options"].as_array().expect("options");
    assert_eq!(opts.len(), 2);
    assert!(opts.iter().all(|o| o["optionId"] != "allow_always"));

    let allow_resp = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 10001,
        "result": { "outcome": { "outcome": "selected", "optionId": "allow_once" } }
    });
    assert_eq!(parse_acp_permission_outcome(&allow_resp), Decision::Allow);

    let unknown_resp = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 10001,
        "result": { "outcome": { "outcome": "selected", "optionId": "bogus" } }
    });
    assert!(matches!(
        parse_acp_permission_outcome(&unknown_resp),
        Decision::Deny(_)
    ));

    let elicit = super::wire::build_acp_elicitation_request(
        10002,
        "sess-1",
        "Confirm deployment target",
        &serde_json::json!({ "type": "object", "properties": { "env": { "type": "string" } } }),
    );
    assert_eq!(elicit["method"], "elicitation/create");
    assert_eq!(elicit["params"]["mode"], "form");
    assert_eq!(elicit["params"]["sessionId"], "sess-1");

    let url_elicit = super::wire::build_acp_url_elicitation_request(
        10003,
        "sess-1",
        "elicit-1",
        "Complete OAuth sign-in",
        "https://auth.example.com/connect",
    );
    assert_eq!(url_elicit["params"]["mode"], "url");
    assert_eq!(url_elicit["params"]["elicitationId"], "elicit-1");

    assert_eq!(
        super::wire::parse_acp_elicitation_response(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 10002,
            "result": { "action": "accept", "content": { "env": "staging" } }
        })),
        super::wire::ElicitationOutcome::Accept(Some(serde_json::json!({ "env": "staging" })))
    );
    assert_eq!(
        super::wire::parse_acp_elicitation_response(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 10002,
            "result": { "action": "decline" }
        })),
        super::wire::ElicitationOutcome::Decline
    );
    assert_eq!(
        super::wire::parse_acp_elicitation_response(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 10002,
            "result": { "action": "unknown_action" }
        })),
        super::wire::ElicitationOutcome::Cancel
    );
}

#[tokio::test]
async fn acp_v1_ndjson_session_load_replays_history_chunks() {
    let _lock = crate::server::test_support::ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let dir_str = dir.path().to_str().expect("utf8").to_string();
    let _guard = crate::server::test_support::EnvGuard::set(&dir_str);

    let mgr = Arc::new(SessionManager::new(test_params(), Duration::from_secs(5)));
    let session = mgr.create_session(None).expect("create session");
    let sid = session.session_id().clone();
    session
        .runtime
        .context()
        .append(minicoding_core::model::Message::user_text("hello acp"))
        .await;
    session
        .runtime
        .context()
        .append(minicoding_core::model::Message::assistant_text("hi editor"))
        .await;

    let (stdout, mut rx) = capture_stdout().await;
    let load_msg = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "session/load",
        "params": { "sessionId": sid },
    });
    dispatch_message_with_wire(
        mgr,
        &stdout,
        WireFormat::Ndjson,
        &mut empty_msg_rx(),
        Arc::new(tokio::sync::Mutex::new(())),
        &load_msg,
    )
    .await
    .expect("session/load");
    drop(stdout);
    let raw = String::from_utf8_lossy(&drain_reader(&mut rx).await).into_owned();
    let lines: Vec<serde_json::Value> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid ndjson line"))
        .collect();
    assert_eq!(
        lines.len(),
        3,
        "expected 2 replay updates + 1 response, got: {raw}"
    );
    assert_eq!(lines[0]["method"], "session/update");
    assert_eq!(
        lines[0]["params"]["update"]["sessionUpdate"],
        "user_message_chunk"
    );
    assert_eq!(lines[0]["params"]["update"]["content"]["text"], "hello acp");
    assert_eq!(
        lines[1]["params"]["update"]["sessionUpdate"],
        "agent_message_chunk"
    );
    assert_eq!(lines[1]["params"]["update"]["content"]["text"], "hi editor");
    assert_eq!(lines[2]["id"], 99);
    assert_eq!(lines[2]["result"]["sessionId"], sid);
}

#[test]
fn acp_v1_prompt_parses_image_and_embedded_resource_blocks_with_limits() {
    let params: PromptParams = serde_json::from_value(serde_json::json!({
        "sessionId": "s1",
        "prompt": [
            { "type": "text", "text": "inspect this screenshot" },
            { "type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo=" },
            { "type": "resource", "resource": { "uri": "file:///src/main.rs", "text": "fn main() {}" } }
        ]
    }))
    .expect("deserialize prompt params");
    let input = params.into_user_input().expect("parse multimodal prompt");
    assert!(input.text.contains("inspect this screenshot"));
    assert!(
        input
            .text
            .contains("<embedded_context uri=\"file:///src/main.rs\">")
    );
    assert!(input.text.contains("fn main() {}"));
    assert_eq!(input.attachments.len(), 1);
    match &input.attachments[0] {
        minicoding_core::model::Attachment::Image { mime, data } => {
            assert_eq!(mime, "image/png");
            assert!(!data.is_empty());
        }
        other => panic!("expected image attachment, got {other:?}"),
    }

    // 超过 4 张图片上限必须拒绝（C-07）
    let too_many: PromptParams = serde_json::from_value(serde_json::json!({
        "sessionId": "s1",
        "prompt": [
            { "type": "image", "mimeType": "image/png", "data": "AA==" },
            { "type": "image", "mimeType": "image/png", "data": "AA==" },
            { "type": "image", "mimeType": "image/png", "data": "AA==" },
            { "type": "image", "mimeType": "image/png", "data": "AA==" },
            { "type": "image", "mimeType": "image/png", "data": "AA==" }
        ]
    }))
    .expect("deserialize");
    assert!(too_many.into_user_input().is_err());
}

#[test]
fn acp_v1_prompt_parses_image_and_embedded_resource_with_c07_limits() {
    let p: super::wire::PromptParams = serde_json::from_value(serde_json::json!({
        "sessionId": "s1",
        "prompt": [
            { "type": "text", "text": "check this screenshot and snippet" },
            { "type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo=" },
            {
                "type": "resource",
                "resource": {
                    "uri": "file:///repo/src/lib.rs",
                    "text": "const KEY = \"sk-secret-value-1234567890\";\npub fn ok() {}\n"
                }
            }
        ]
    }))
    .expect("deserialize PromptParams");

    let input = p.into_user_input().expect("parse multimodal prompt");
    assert!(input.text.contains("check this screenshot"));
    assert!(
        input
            .text
            .contains("<embedded_context uri=\"file:///repo/src/lib.rs\">")
    );
    assert!(input.text.contains("pub fn ok()"));
    assert!(!input.text.contains("sk-secret-value-1234567890"));
    assert_eq!(input.attachments.len(), 1);
    match &input.attachments[0] {
        minicoding_core::model::Attachment::Image { mime, data } => {
            assert_eq!(mime, "image/png");
            assert!(!data.is_empty());
        }
        other => panic!("expected Image attachment, got {other:?}"),
    }

    // 超出 4 张图片上限必须 fail-closed 拒绝（C-07）
    let too_many: super::wire::PromptParams = serde_json::from_value(serde_json::json!({
        "sessionId": "s1",
        "prompt": [
            { "type": "image", "mimeType": "image/png", "data": "AA==" },
            { "type": "image", "mimeType": "image/png", "data": "AA==" },
            { "type": "image", "mimeType": "image/png", "data": "AA==" },
            { "type": "image", "mimeType": "image/png", "data": "AA==" },
            { "type": "image", "mimeType": "image/png", "data": "AA==" }
        ]
    }))
    .expect("deserialize too_many");
    assert!(too_many.into_user_input().is_err());
}
