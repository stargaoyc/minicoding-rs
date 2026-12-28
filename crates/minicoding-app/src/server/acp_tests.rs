#![allow(clippy::pedantic)]
use super::*;
use crate::server::runtime_builder::ServerRuntimeParams;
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
async fn read_ndjson_message_parses_line_and_rejects_legacy_content_length() {
    let body = br#"{"jsonrpc":"2.0","method":"initialize","id":1}"#;
    let mut input = body.to_vec();
    input.push(b'\n');

    let mut reader = BufReader::new(std::io::Cursor::new(input));
    let payload = read_ndjson_message(&mut reader).await.unwrap();
    assert_eq!(payload, body);

    // 旧版 Content-Length 帧必须 fail-closed 拒绝（纯标准 ACP v1 NDJSON）
    let legacy = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    let mut legacy_reader = BufReader::new(std::io::Cursor::new(legacy));
    let result = read_ndjson_message(&mut legacy_reader).await;
    assert!(matches!(result, Err(AcpError::Frame(_))));
}

#[tokio::test]
async fn write_ndjson_line_emits_single_newline_terminated_json() {
    let (stdout, mut rx) = capture_stdout().await;
    let body = br#"{"hello":"world"}"#;
    write_ndjson_line(&stdout, body).await.unwrap();
    drop(stdout);
    let captured = drain_reader(&mut rx).await;
    let raw = String::from_utf8_lossy(&captured);
    assert_eq!(raw, "{\"hello\":\"world\"}\n");
}

#[tokio::test]
async fn handle_initialize_returns_standard_acp_v1_capabilities() {
    let (stdout, mut rx) = capture_stdout().await;
    let caps = Arc::new(std::sync::Mutex::new(AcpClientCapabilities::default()));
    let init_params = serde_json::json!({
        "clientCapabilities": {
            "elicitation": { "form": {}, "url": {} }
        }
    });
    handle_initialize(&stdout, Id::Number(1), &init_params, &caps)
        .await
        .unwrap();
    drop(stdout);

    let negotiated = *caps.lock().unwrap();
    assert!(negotiated.elicitation_form);
    assert!(negotiated.elicitation_url);

    let captured = drain_reader(&mut rx).await;
    let raw = String::from_utf8_lossy(&captured);
    let parsed: serde_json::Value = serde_json::from_str(raw.trim()).expect("valid ndjson");
    assert_eq!(parsed["result"]["protocolVersion"], 1);
    assert_eq!(parsed["result"]["agentInfo"]["name"], "minicoding");
    assert_eq!(parsed["result"]["agentCapabilities"]["loadSession"], true);
    assert_eq!(
        parsed["result"]["agentCapabilities"]["promptCapabilities"]["image"],
        true
    );
    assert_eq!(
        parsed["result"]["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
        true
    );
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
    let parsed: serde_json::Value = serde_json::from_str(raw.trim()).expect("json");
    let sid = parsed["result"]["sessionId"]
        .as_str()
        .expect("sessionId returned")
        .to_string();
    assert!(parsed["result"].get("conversation_id").is_none());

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
async fn dispatch_unknown_and_legacy_methods_return_method_not_found() {
    let _lock = crate::server::test_support::ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let _guard = crate::server::test_support::EnvGuard::set(dir.path().to_str().expect("utf8"));
    let mgr = Arc::new(SessionManager::new(test_params(), Duration::from_secs(5)));
    for method in ["totally/unknown", "newConversation", "resolvePermission"] {
        let (stdout, mut rx) = capture_stdout().await;
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": method,
            "params": {},
        });
        dispatch_message(
            mgr.clone(),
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
        assert!(
            raw.contains("-32601"),
            "method {method} should return -32601: {raw}"
        );
    }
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

#[test]
fn acp_v1_tool_call_includes_locations_and_bidirectional_permission_and_elicitation() {
    use minicoding_core::policy::{Decision, PromptOption};

    let wd = camino::Utf8Path::new("/repo");
    let update = build_acp_v1_session_update(
        "sess-1",
        7,
        &EventKind::ToolCallStarted {
            call_id: "c-1".to_string(),
            tool: "fs.edit".to_string(),
            input: serde_json::json!({ "path": "src/main.rs", "line": 42 }),
        },
        Some(wd),
    )
    .expect("session/update");
    assert_eq!(update["params"]["update"]["sessionUpdate"], "tool_call");
    assert_eq!(update["params"]["update"]["kind"], "edit");
    assert_eq!(
        update["params"]["update"]["locations"][0]["path"],
        wd.join("src/main.rs").as_str()
    );
    assert_eq!(update["params"]["update"]["locations"][0]["line"], 42);

    // ACP 1.0: 0-based `fs.read` offset must map to 1-based line (`offset: 0 -> line: 1`)
    let read_update = build_acp_v1_session_update(
        "sess-1",
        8,
        &EventKind::ToolCallStarted {
            call_id: "c-2".to_string(),
            tool: "fs.read".to_string(),
            input: serde_json::json!({ "path": "src/lib.rs", "offset": 0 }),
        },
        Some(wd),
    )
    .expect("session/update");
    assert_eq!(
        read_update["params"]["update"]["locations"][0]["path"],
        wd.join("src/lib.rs").as_str()
    );
    assert_eq!(read_update["params"]["update"]["locations"][0]["line"], 1);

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
    dispatch_message(
        mgr,
        &stdout,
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
        4,
        "expected 2 replay updates + 1 usage_update + 1 response, got: {raw}"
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
    assert_eq!(lines[2]["method"], "session/update");
    assert_eq!(
        lines[2]["params"]["update"]["sessionUpdate"],
        "usage_update"
    );
    assert_eq!(lines[3]["id"], 99);
    assert_eq!(lines[3]["result"]["sessionId"], sid);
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

#[tokio::test]
async fn ui_ask_bridges_to_acp_elicitation_form_and_url_with_strict_capability_gating() {
    use crate::server::prompter::PendingPermissionEntry;
    use minicoding_core::policy::{Decision, PromptOption, Risk};

    // 1. 空 elicitation: {} 绝不隐式启用 form/url（遵循 ACP 规范）
    let empty_caps = super::wire::parse_client_capabilities(&serde_json::json!({
        "clientCapabilities": { "elicitation": {} }
    }));
    assert!(!empty_caps.elicitation_form);
    assert!(!empty_caps.elicitation_url);

    // 2. 支持 form 时，ui.ask 路由为 `elicitation/create` (mode: "form")
    let (stdout, mut rx) = capture_stdout().await;
    let pending: PendingPermissions = Arc::new(Mutex::new(HashMap::new()));
    let (tx, _perm_rx) = tokio::sync::oneshot::channel::<Decision>();
    pending.lock().await.insert(
        "ask-1".to_string(),
        PendingPermissionEntry {
            id: "ask-1".to_string(),
            tool: "ui.ask".to_string(),
            summary: "Deploy to staging?".to_string(),
            risk: Risk::Low,
            options: vec![PromptOption::AllowOnce, PromptOption::DenyOnce],
            preview: None,
            tx,
        },
    );
    let mut in_flight: HashMap<u64, PendingAcpRequest> = HashMap::new();
    forward_event_as_update(
        &stdout,
        AcpClientCapabilities {
            elicitation_form: true,
            elicitation_url: false,
        },
        "sess-elicit",
        None,
        1,
        &EventKind::PermissionRequested {
            id: "ask-1".to_string(),
            tool: "ui.ask".to_string(),
            summary: "Deploy to staging?".to_string(),
            risk: Risk::Low,
            options: vec![PromptOption::AllowOnce, PromptOption::DenyOnce],
        },
        &pending,
        &mut in_flight,
    )
    .await
    .expect("forward form elicitation");
    drop(stdout);
    let raw = String::from_utf8_lossy(&drain_reader(&mut rx).await).into_owned();
    let msg: serde_json::Value = serde_json::from_str(raw.trim()).expect("valid ndjson");
    assert_eq!(msg["method"], "elicitation/create");
    assert_eq!(msg["params"]["mode"], "form");
    assert_eq!(msg["params"]["message"], "Deploy to staging?");
    assert_eq!(in_flight.len(), 1);

    // 3. URL 交互当客户端仅声明 form 未声明 url 时，绝不降级为 form（安全回退至 session/request_permission）
    let (stdout2, mut rx2) = capture_stdout().await;
    let (tx2, _perm_rx2) = tokio::sync::oneshot::channel::<Decision>();
    pending.lock().await.insert(
        "ask-url".to_string(),
        PendingPermissionEntry {
            id: "ask-url".to_string(),
            tool: "ui.ask".to_string(),
            summary: "Authorize GitHub OAuth".to_string(),
            risk: Risk::Low,
            options: vec![PromptOption::AllowOnce, PromptOption::DenyOnce],
            preview: Some("https://github.com/login/oauth/authorize".to_string()),
            tx: tx2,
        },
    );
    let mut in_flight2: HashMap<u64, PendingAcpRequest> = HashMap::new();
    forward_event_as_update(
        &stdout2,
        AcpClientCapabilities {
            elicitation_form: true,
            elicitation_url: false,
        },
        "sess-elicit",
        None,
        2,
        &EventKind::PermissionRequested {
            id: "ask-url".to_string(),
            tool: "ui.ask".to_string(),
            summary: "Authorize GitHub OAuth".to_string(),
            risk: Risk::Low,
            options: vec![PromptOption::AllowOnce, PromptOption::DenyOnce],
        },
        &pending,
        &mut in_flight2,
    )
    .await
    .expect("no downgrade to form");
    drop(stdout2);
    let raw2 = String::from_utf8_lossy(&drain_reader(&mut rx2).await).into_owned();
    let msg2: serde_json::Value = serde_json::from_str(raw2.trim()).expect("valid ndjson");
    assert_eq!(
        msg2["method"], "session/request_permission",
        "URL elicitation must never downgrade to form when client lacks elicitation.url"
    );

    // 4. 客户端支持 elicitation.url 时正确发送 mode: "url"
    let (stdout3, mut rx3) = capture_stdout().await;
    let mut in_flight3: HashMap<u64, PendingAcpRequest> = HashMap::new();
    forward_event_as_update(
        &stdout3,
        AcpClientCapabilities {
            elicitation_form: true,
            elicitation_url: true,
        },
        "sess-elicit",
        None,
        3,
        &EventKind::PermissionRequested {
            id: "ask-url".to_string(),
            tool: "ui.ask".to_string(),
            summary: "Authorize GitHub OAuth".to_string(),
            risk: Risk::Low,
            options: vec![PromptOption::AllowOnce, PromptOption::DenyOnce],
        },
        &pending,
        &mut in_flight3,
    )
    .await
    .expect("forward url elicitation");
    drop(stdout3);
    let raw3 = String::from_utf8_lossy(&drain_reader(&mut rx3).await).into_owned();
    let msg3: serde_json::Value = serde_json::from_str(raw3.trim()).expect("valid ndjson");
    assert_eq!(msg3["method"], "elicitation/create");
    assert_eq!(msg3["params"]["mode"], "url");
    assert_eq!(
        msg3["params"]["url"],
        "https://github.com/login/oauth/authorize"
    );

    // 5. Elicitation 响应映射校验（confirm=true -> Allow, confirm=false -> Deny(note), decline/cancel -> Deny）
    assert_eq!(
        super::wire::elicitation_outcome_to_decision(super::wire::ElicitationOutcome::Accept(
            Some(serde_json::json!({ "confirm": true }))
        )),
        Decision::Allow
    );
    assert_eq!(
        super::wire::elicitation_outcome_to_decision(super::wire::ElicitationOutcome::Accept(
            Some(serde_json::json!({ "confirm": false, "note": "wait for QA" }))
        )),
        Decision::Deny("wait for QA".to_string())
    );
    assert!(matches!(
        super::wire::elicitation_outcome_to_decision(super::wire::ElicitationOutcome::Cancel),
        Decision::Deny(_)
    ));
}

#[test]
fn acp_embedded_resource_escapes_closing_tag_and_xml_attrs() {
    let params: super::wire::PromptParams = serde_json::from_value(serde_json::json!({
        "sessionId": "sess-res",
        "prompt": [
            {
                "type": "resource",
                "resource": {
                    "uri": "file:///a\"b\n<tag>",
                    "text": "hello </EMBEDDED_CONTEXT> world </embedded_context>"
                }
            }
        ]
    }))
    .expect("parse prompt");
    let input = params.into_user_input().expect("user input");
    assert!(
        input.text.contains("uri=\"file:///a&quot;b&lt;tag&gt;\""),
        "{}",
        input.text
    );
    assert!(
        !input
            .text
            .to_ascii_lowercase()
            .contains("hello </embedded_context>"),
        "{}",
        input.text
    );
    assert!(
        input.text.ends_with("</embedded_context>"),
        "{}",
        input.text
    );
}

#[tokio::test]
async fn acp_session_set_title_normalizes_persists_and_rejects_empty() {
    let _lock = crate::server::test_support::ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let dir_str = dir.path().to_str().expect("utf8").to_string();
    let _guard = crate::server::test_support::EnvGuard::set(&dir_str);

    let mgr = Arc::new(SessionManager::new(test_params(), Duration::from_secs(5)));
    let session = mgr.create_session(None).expect("create session");
    let sid = session.session_id().clone();

    // 1. Valid title is whitespace-normalized and returned
    let (stdout1, mut rx1) = capture_stdout().await;
    dispatch_message(
        mgr.clone(),
        &stdout1,
        &mut empty_msg_rx(),
        Arc::new(Mutex::new(())),
        &serde_json::json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "session/set_title",
            "params": {
                "sessionId": sid,
                "title": "  Fix\n  login   race \t bug  ",
            }
        }),
    )
    .await
    .expect("set_title ok");
    drop(stdout1);
    let raw1 = String::from_utf8_lossy(&drain_reader(&mut rx1).await).into_owned();
    let lines1: Vec<serde_json::Value> = raw1
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid ndjson"))
        .collect();
    assert!(
        lines1.iter().any(|v| v["method"] == "session/update"
            && v["params"]["update"]["sessionUpdate"] == "session_info_update"
            && v["params"]["update"]["title"] == "Fix login race bug"),
        "set_title must emit session_info_update notification: {lines1:?}"
    );
    let resp1 = lines1
        .iter()
        .find(|v| v.get("id") == Some(&serde_json::json!(10)))
        .expect("rpc response");
    assert_eq!(resp1["result"]["title"], "Fix login race bug");

    // 2. Empty / whitespace-only title returns -32602 Invalid params
    let (stdout2, mut rx2) = capture_stdout().await;
    dispatch_message(
        mgr.clone(),
        &stdout2,
        &mut empty_msg_rx(),
        Arc::new(Mutex::new(())),
        &serde_json::json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "session/set_title",
            "params": {
                "sessionId": sid,
                "title": "   \n\t  ",
            }
        }),
    )
    .await
    .expect("empty title returns rpc error");
    drop(stdout2);
    let raw2 = String::from_utf8_lossy(&drain_reader(&mut rx2).await).into_owned();
    let resp2: serde_json::Value = serde_json::from_str(raw2.trim()).expect("valid json");
    assert_eq!(resp2["error"]["code"], -32602);

    // 3. usage_update builder produces spec-compliant notification payload & skips zero-size windows
    assert!(super::wire::build_acp_usage_update("sess-u", 0, 0, 0.0).is_none());
    let usage = super::wire::build_acp_usage_update("sess-u", 12_345, 128_000, 0.0123456)
        .expect("usage_update");
    assert_eq!(usage["method"], "session/update");
    assert_eq!(usage["params"]["sessionId"], "sess-u");
    assert_eq!(usage["params"]["update"]["sessionUpdate"], "usage_update");
    assert_eq!(usage["params"]["update"]["used"], 12_345);
    assert_eq!(usage["params"]["update"]["size"], 128_000);
    assert_eq!(usage["params"]["update"]["cost"]["currency"], "USD");
}
