#![allow(clippy::needless_pass_by_value)]

static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

use super::*;
use futures::stream::StreamExt;
use minicoding_core::model::{ToolContent, ToolSchema};
use minicoding_core::provider::GenerationParams;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn basic_req() -> ChatRequest {
    ChatRequest {
        system: String::new(),
        messages: vec![Message::user_text("hi")],
        tools: Vec::<ToolSchema>::new(),
        params: GenerationParams {
            model: "llama3".to_string(),
            temperature: None,
            top_p: None,
            max_output_tokens: None,
            stop: vec![],
            seed: None,
            thinking_budget_tokens: None,
            cache_key: None,
        },
    }
}

fn ndjson_line(json: &Value) -> String {
    format!("{json}\n")
}

async fn collect_deltas(stream: BoxStream<'static, Result<Delta, LlmError>>) -> Vec<Delta> {
    let mut out = Vec::new();
    let mut s = stream;
    while let Some(item) = s.next().await {
        match item {
            Ok(d) => out.push(d),
            Err(e) => panic!("未预期的 delta 错误: {e:?}"),
        }
    }
    out
}

#[test]
fn parse_text_delta() {
    let chunk = json!({
        "model": "llama3",
        "message": {"role": "assistant", "content": "hello"},
        "done": false
    });
    let mut idx = 0u32;
    let deltas = parse_chunk(&chunk, &mut idx);
    assert_eq!(deltas.len(), 1);
    assert!(matches!(&deltas[0], Delta::Text(t) if t == "hello"));
}

#[test]
fn parse_empty_content_skipped() {
    let chunk = json!({
        "message": {"role": "assistant", "content": ""},
        "done": false
    });
    let mut idx = 0u32;
    let deltas = parse_chunk(&chunk, &mut idx);
    assert!(deltas.is_empty(), "expected empty: deltas");
}

#[test]
fn parse_tool_call_one_shot() {
    let chunk = json!({
        "message": {
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "function": {
                    "name": "fs.read",
                    "arguments": {"path": "/tmp"}
                }
            }]
        },
        "done": false
    });
    let mut idx = 0u32;
    let deltas = parse_chunk(&chunk, &mut idx);
    assert_eq!(deltas.len(), 1);
    match &deltas[0] {
        Delta::ToolCall(tc) => {
            assert_eq!(tc.index, 0);
            assert_eq!(tc.name.as_deref(), Some("fs.read"));
            assert!(tc.args_chunk.as_ref().is_some_and(|s| s.contains("/tmp")));
        }
        other => panic!("expected ToolCall, got {other:?}"),
    }
}

#[test]
fn parse_done_with_usage() {
    let chunk = json!({
        "done": true,
        "done_reason": "stop",
        "prompt_eval_count": 42,
        "eval_count": 10
    });
    let mut idx = 0u32;
    let deltas = parse_chunk(&chunk, &mut idx);
    assert_eq!(deltas.len(), 2);
    assert!(matches!(&deltas[0], Delta::Stop(StopReason::EndTurn)));
    match &deltas[1] {
        Delta::Usage(u) => {
            assert_eq!(u.input_tokens, 42);
            assert_eq!(u.output_tokens, 10);
        }
        other => panic!("expected Usage, got {other:?}"),
    }
}

#[test]
fn parse_done_without_usage() {
    let chunk = json!({"done": true});
    let mut idx = 0u32;
    let deltas = parse_chunk(&chunk, &mut idx);
    assert_eq!(deltas.len(), 1);
    assert!(matches!(&deltas[0], Delta::Stop(_)));
}

#[test]
fn map_stop_reason_variants() {
    assert_eq!(map_stop_reason("stop"), StopReason::EndTurn);
    assert_eq!(map_stop_reason("length"), StopReason::MaxTokens);
    assert_eq!(map_stop_reason("tools"), StopReason::ToolUse);
    assert_eq!(map_stop_reason("unknown"), StopReason::EndTurn);
}

#[test]
fn tool_result_message_maps_to_tool_role() {
    let mut msg = Message::user_text("result");
    msg.role = Role::Tool;
    msg.tool_call_id = Some("call_01".into());
    let v = message_to_ollama(&msg, false);
    assert_eq!(v["role"], "tool");
    assert_eq!(v["tool_call_id"], "call_01");
    assert_eq!(v["content"], "<tool_output>\nresult\n</tool_output>");
}

#[test]
fn assistant_with_tool_calls_emits_function_array() {
    let mut msg = Message::assistant_text("thinking");
    msg.tool_calls = vec![minicoding_core::model::ToolCall {
        id: "call_02".into(),
        name: "fs.read".into(),
        input: json!({"path": "/tmp"}),
    }];
    let v = message_to_ollama(&msg, false);
    assert_eq!(v["role"], "assistant");
    assert_eq!(v["content"], "thinking");
    assert_eq!(v["tool_calls"][0]["function"]["name"], "fs.read");
    assert_eq!(v["tool_calls"][0]["function"]["arguments"]["path"], "/tmp");
}

#[test]
fn system_message_kept_in_messages() {
    let msg = Message::system_text("you are helpful");
    let v = message_to_ollama(&msg, false);
    assert_eq!(v["role"], "system");
    assert_eq!(v["content"], "you are helpful");
}

#[test]
fn vision_enabled_emits_ollama_images_array() {
    let mut msg = Message::user_text("describe this");
    msg.content.push(ContentBlock::Image {
        mime: "image/png".to_string(),
        data: "iVBORw0KGgo=".to_string(),
    });
    let v_on = message_to_ollama(&msg, true);
    assert_eq!(v_on["content"], "describe this");
    assert_eq!(v_on["images"][0], "iVBORw0KGgo=");

    let v_off = message_to_ollama(&msg, false);
    assert!(v_off.get("images").is_none());
    assert!(
        v_off["content"]
            .as_str()
            .unwrap_or_default()
            .contains("不支持图片输入")
    );
}

#[test]
fn map_status_error_categories() {
    assert!(matches!(
        map_status_error(429, String::new()),
        LlmError::RateLimited { .. }
    ));
    assert!(matches!(
        map_status_error(500, "err".into()),
        LlmError::Server { status: 500, .. }
    ));
    assert!(matches!(
        map_status_error(404, "not found".into()),
        LlmError::Client { status: 404, .. }
    ));
}

#[tokio::test]
async fn chat_stream_parses_text_delta() {
    let server = MockServer::start().await;
    let chunk = json!({
        "model": "llama3",
        "message": {"role": "assistant", "content": "hello"},
        "done": false
    });
    let done = json!({"model": "llama3", "done": true, "done_reason": "stop"});
    let body = format!("{}{}", ndjson_line(&chunk), ndjson_line(&done));
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let provider = OllamaProvider::new(server.uri(), "llama3").expect("构造 provider");
    let stream = provider
        .chat_stream(basic_req())
        .await
        .expect("chat_stream");
    let deltas = collect_deltas(stream).await;
    assert_eq!(deltas.len(), 2);
    assert!(matches!(&deltas[0], Delta::Text(t) if t == "hello"));
    assert!(matches!(&deltas[1], Delta::Stop(StopReason::EndTurn)));
}

#[tokio::test]
async fn chat_stream_parses_tool_call() {
    let server = MockServer::start().await;
    let chunk = json!({
        "model": "llama3",
        "message": {
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "function": {
                    "name": "fs.read",
                    "arguments": {"path": "/tmp"},
                    "id": "call_01"
                }
            }]
        },
        "done": false
    });
    let done = json!({"model": "llama3", "done": true, "done_reason": "tools"});
    let body = format!("{}{}", ndjson_line(&chunk), ndjson_line(&done));
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let provider = OllamaProvider::new(server.uri(), "llama3").expect("构造 provider");
    let stream = provider
        .chat_stream(basic_req())
        .await
        .expect("chat_stream");
    let deltas = collect_deltas(stream).await;
    assert_eq!(deltas.len(), 2);
    match &deltas[0] {
        Delta::ToolCall(tc) => {
            assert_eq!(tc.index, 0);
            assert_eq!(tc.name.as_deref(), Some("fs.read"));
            assert_eq!(tc.id.as_deref(), Some("call_01"));
            assert!(tc.args_chunk.as_ref().is_some_and(|s| s.contains("/tmp")));
        }
        other => panic!("期望 ToolCall，得到 {other:?}"),
    }
    assert!(matches!(&deltas[1], Delta::Stop(StopReason::ToolUse)));
}

#[tokio::test]
async fn chat_stream_done_with_usage() {
    let server = MockServer::start().await;
    let done = json!({
        "model": "llama3",
        "done": true,
        "done_reason": "stop",
        "prompt_eval_count": 42,
        "eval_count": 10
    });
    let body = ndjson_line(&done);
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let provider = OllamaProvider::new(server.uri(), "llama3").expect("构造 provider");
    let stream = provider
        .chat_stream(basic_req())
        .await
        .expect("chat_stream");
    let deltas = collect_deltas(stream).await;
    assert_eq!(deltas.len(), 2);
    assert!(matches!(&deltas[0], Delta::Stop(StopReason::EndTurn)));
    match &deltas[1] {
        Delta::Usage(u) => {
            assert_eq!(u.input_tokens, 42);
            assert_eq!(u.output_tokens, 10);
        }
        other => panic!("期望 Usage，得到 {other:?}"),
    }
}

#[tokio::test]
async fn chat_stream_404_returns_client_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(ResponseTemplate::new(404).set_body_string("not found"))
        .mount(&server)
        .await;

    let provider = OllamaProvider::new(server.uri(), "llama3").expect("构造 provider");
    let result = provider.chat_stream(basic_req()).await;
    let Err(err) = result else {
        panic!("404 应返回错误，但 chat_stream 成功");
    };
    match err {
        LlmError::Client { status, body } => {
            assert_eq!(status, 404);
            assert_eq!(body, "not found");
        }
        other => panic!("期望 Client 错误，得到 {other:?}"),
    }
}

#[tokio::test]
async fn chat_stream_429_returns_rate_limited() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(ResponseTemplate::new(429).set_body_string("slow down"))
        .mount(&server)
        .await;

    let provider = OllamaProvider::new(server.uri(), "llama3").expect("构造 provider");
    let result = provider.chat_stream(basic_req()).await;
    let Err(err) = result else {
        panic!("429 应返回错误，但 chat_stream 成功");
    };
    assert!(
        matches!(
            err,
            LlmError::RateLimited {
                retry_after_ms: None
            }
        ),
        "期望 RateLimited(retry_after_ms=None)，得到 {err:?}"
    );
}

#[tokio::test]
async fn chat_stream_500_returns_server_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(ResponseTemplate::new(500).set_body_string("internal error"))
        .mount(&server)
        .await;

    let provider = OllamaProvider::new(server.uri(), "llama3").expect("构造 provider");
    let result = provider.chat_stream(basic_req()).await;
    let Err(err) = result else {
        panic!("500 应返回错误，但 chat_stream 成功");
    };
    match err {
        LlmError::Server { status, body } => {
            assert_eq!(status, 500);
            assert_eq!(body, "internal error");
        }
        other => panic!("期望 Server 错误，得到 {other:?}"),
    }
}

#[tokio::test]
async fn chat_stream_connection_refused_returns_network_error() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local addr");
    drop(listener);

    let base = format!("http://{addr}");
    let provider = OllamaProvider::new(base, "llama3").expect("构造 provider");
    let result = provider.chat_stream(basic_req()).await;
    let Err(err) = result else {
        panic!("连接拒绝应返回错误，但 chat_stream 成功");
    };
    assert!(
        matches!(err, LlmError::Network(_)),
        "期望 Network 错误，得到 {err:?}"
    );
}

#[tokio::test]
async fn chat_stream_invalid_json_returns_parse_error() {
    let server = MockServer::start().await;
    let body = "not valid json\n";
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let provider = OllamaProvider::new(server.uri(), "llama3").expect("构造 provider");
    let stream = provider
        .chat_stream(basic_req())
        .await
        .expect("chat_stream");
    let mut s = stream;
    let mut found_parse_error = false;
    while let Some(item) = s.next().await {
        if let Err(LlmError::Parse(_)) = item {
            found_parse_error = true;
            break;
        }
    }
    assert!(found_parse_error, "流中应包含 Parse 错误");
}

#[tokio::test]
async fn chat_stream_sends_model_and_content_type() {
    let server = MockServer::start().await;
    let expected_body = json!({"model": "llama3"});
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .and(header("content-type", "application/json"))
        .and(body_partial_json(expected_body))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("{\"done\":true,\"done_reason\":\"stop\"}\n"),
        )
        .mount(&server)
        .await;

    let provider = OllamaProvider::new(server.uri(), "llama3").expect("构造 provider");
    let stream = provider
        .chat_stream(basic_req())
        .await
        .expect("chat_stream");
    let _ = collect_deltas(stream).await;
}

#[test]
fn build_request_body_with_tools_and_options() {
    let provider = OllamaProvider::new(DEFAULT_API_BASE, "llama3").expect("构造");
    let req = ChatRequest {
        system: "rules".to_string(),
        messages: vec![Message::user_text("hi")],
        tools: vec![ToolSchema {
            name: "fs.read".to_string(),
            description: "read a file".to_string(),
            input_schema: json!({"type": "object"}),
        }],
        params: GenerationParams {
            model: "llama3".to_string(),
            temperature: Some(0.5),
            top_p: Some(0.9),
            max_output_tokens: Some(256),
            stop: vec!["END".to_string()],
            seed: Some(42),
            thinking_budget_tokens: None,
            cache_key: None,
        },
    };
    let body = provider.build_request_body(&req);
    assert_eq!(body["model"], "llama3");
    assert_eq!(body["stream"], true);
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(body["messages"][0]["content"], "rules");
    assert_eq!(body["messages"][1]["role"], "user");
    assert_eq!(body["messages"][1]["content"], "hi");
    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["tools"][0]["function"]["name"], "fs.read");
    assert_eq!(body["tools"][0]["function"]["parameters"]["type"], "object");
    assert_eq!(body["options"]["temperature"], json!(0.5_f32));
    assert_eq!(body["options"]["top_p"], json!(0.9_f32));
    assert_eq!(body["options"]["num_predict"], 256);
    assert_eq!(body["options"]["stop"], json!(["END"]));
    assert_eq!(body["options"]["seed"], 42);
}

#[test]
fn build_request_body_no_system_no_tools_minimal() {
    let _env_guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let provider = OllamaProvider::new(DEFAULT_API_BASE, "llama3").expect("构造");
    let body = provider.build_request_body(&basic_req());
    assert_eq!(body["model"], "llama3");
    assert_eq!(body["stream"], true);
    assert_eq!(body["messages"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["messages"][0]["role"], "user");
    assert!(body.get("tools").is_none());
    assert!(
        body.get("options").is_none(),
        "无 OLLAMA_NUM_CTX 时不下发 num_ctx"
    );
}

#[test]
fn num_ctx_sent_only_when_env_set() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // SAFETY: 持有 ENV_LOCK，进程内无并发 env 读写
    unsafe { std::env::set_var("OLLAMA_NUM_CTX", "32768") };
    let provider = OllamaProvider::new(DEFAULT_API_BASE, "llama3").expect("构造 provider");
    let body = provider.build_request_body(&basic_req());
    unsafe { std::env::remove_var("OLLAMA_NUM_CTX") };
    assert_eq!(body["options"]["num_ctx"], json!(32_768));
    let provider2 = OllamaProvider::new(DEFAULT_API_BASE, "llama3").expect("构造 provider");
    let body2 = provider2.build_request_body(&basic_req());
    assert!(body2.get("options").is_none() || body2["options"].get("num_ctx").is_none());
}

#[test]
fn headers_only_content_type_no_auth() {
    let headers = OllamaProvider::headers();
    assert_eq!(headers.get(CONTENT_TYPE).unwrap(), "application/json");
    assert!(headers.get(reqwest::header::AUTHORIZATION).is_none());
}

#[test]
fn parse_chunk_multiple_tool_calls() {
    let chunk = json!({
        "message": {
            "role": "assistant",
            "content": "",
            "tool_calls": [
                {"function": {"name": "fs.read", "arguments": {"path": "/a"}}},
                {"function": {"name": "fs.write", "arguments": {"path": "/b"}}}
            ]
        },
        "done": false
    });
    let mut idx = 0u32;
    let deltas = parse_chunk(&chunk, &mut idx);
    assert_eq!(deltas.len(), 2);
    match &deltas[0] {
        Delta::ToolCall(tc) => {
            assert_eq!(tc.index, 0);
            assert_eq!(tc.name.as_deref(), Some("fs.read"));
        }
        other => panic!("期望 ToolCall[0]，得到 {other:?}"),
    }
    match &deltas[1] {
        Delta::ToolCall(tc) => {
            assert_eq!(tc.index, 1);
            assert_eq!(tc.name.as_deref(), Some("fs.write"));
        }
        other => panic!("期望 ToolCall[1]，得到 {other:?}"),
    }
}

#[test]
fn parse_chunk_done_reason_length_maps_max_tokens() {
    let chunk = json!({"done": true, "done_reason": "length"});
    let mut idx = 0u32;
    let deltas = parse_chunk(&chunk, &mut idx);
    assert_eq!(deltas.len(), 1);
    assert!(matches!(&deltas[0], Delta::Stop(StopReason::MaxTokens)));
}

#[test]
fn parse_chunk_done_with_text_and_stop_in_same_line() {
    let chunk = json!({
        "message": {"role": "assistant", "content": "final"},
        "done": true,
        "done_reason": "stop"
    });
    let mut idx = 0u32;
    let deltas = parse_chunk(&chunk, &mut idx);
    assert_eq!(deltas.len(), 2);
    assert!(matches!(&deltas[0], Delta::Text(t) if t == "final"));
    assert!(matches!(&deltas[1], Delta::Stop(StopReason::EndTurn)));
}

#[test]
fn parse_chunk_reasoning_field_emits_reasoning() {
    let chunk = json!({
        "message": {"role": "assistant", "reasoning": "先规划步骤", "content": "回答"}
    });
    let mut idx = 0u32;
    let deltas = parse_chunk(&chunk, &mut idx);
    assert_eq!(deltas.len(), 2);
    assert!(matches!(&deltas[0], Delta::Reasoning(t) if t == "先规划步骤"));
    assert!(matches!(&deltas[1], Delta::Text(t) if t == "回答"));
}

#[test]
fn parse_chunk_reasoning_content_fallback() {
    let chunk = json!({
        "message": {"role": "assistant", "reasoning_content": "思路"}
    });
    let mut idx = 0u32;
    let deltas = parse_chunk(&chunk, &mut idx);
    assert!(matches!(&deltas[0], Delta::Reasoning(t) if t == "思路"));
}

#[test]
fn extract_text_with_tool_result() {
    let blocks = vec![ContentBlock::ToolResult {
        call_id: "call_1".to_string(),
        content: ToolContent::Text("result text".to_string()),
        is_error: false,
        metadata: minicoding_core::model::ToolResultMeta::default(),
    }];
    assert_eq!(extract_text_and_images(&blocks, false).0, "result text");
}

#[test]
fn extract_text_joins_multiple_blocks() {
    let blocks = vec![
        ContentBlock::Text {
            text: "line1".into(),
        },
        ContentBlock::Text {
            text: "line2".into(),
        },
    ];
    assert_eq!(extract_text_and_images(&blocks, false).0, "line1\nline2");
}

#[test]
fn tool_content_to_string_json_variant() {
    let s = tool_content_to_string(&ToolContent::Json(json!({"key": "val"})));
    assert!(s.contains("\"key\""));
    assert!(s.contains("val"));
}

#[test]
fn tool_content_to_string_image_returns_empty() {
    let s = tool_content_to_string(&ToolContent::Image {
        mime: "image/png".to_string(),
        data: vec![1, 2, 3],
    });
    assert!(s.is_empty(), "expected empty: s");
}

#[test]
fn tool_content_to_string_mixed_joins_parts() {
    let s = tool_content_to_string(&ToolContent::Mixed(vec![
        ToolContent::Text("part1".to_string()),
        ToolContent::Text("part2".to_string()),
    ]));
    assert_eq!(s, "part1\npart2");
}

#[test]
fn role_str_all_variants() {
    assert_eq!(role_str(&Role::System), "system");
    assert_eq!(role_str(&Role::User), "user");
    assert_eq!(role_str(&Role::Assistant), "assistant");
    assert_eq!(role_str(&Role::Tool), "tool");
}

#[test]
fn usize_from_json_boundaries() {
    assert_eq!(usize_from_json(Some(&json!(0))), 0);
    assert_eq!(usize_from_json(Some(&json!(42))), 42);
    assert_eq!(usize_from_json(None), 0);
    assert_eq!(usize_from_json(Some(&json!("not a number"))), 0);
    assert_eq!(usize_from_json(Some(&json!(-1))), 0);
}

#[test]
fn provider_id_and_capabilities() {
    let provider = OllamaProvider::new(DEFAULT_API_BASE, "llama3").expect("构造 provider");
    assert_eq!(provider.id(), PROVIDER_ID);
    let caps = provider.capabilities();
    assert!(caps.supports_tool_call);
    assert!(caps.supports_streaming);
    assert!(caps.supports_json_mode);
    assert!(!caps.supports_vision);
}

#[tokio::test]
async fn count_tokens_delegates_to_tokenizer() {
    let provider = OllamaProvider::new(DEFAULT_API_BASE, "llama3").expect("构造 provider");
    let n = provider
        .count_tokens(&[Message::user_text("hello world")])
        .await;
    assert!(n > 0, "count_tokens 应返回正数: {n}");
}

#[test]
fn debug_format_does_not_include_sensitive_data() {
    let provider = OllamaProvider::new(DEFAULT_API_BASE, "llama3").expect("构造 provider");
    let s = format!("{provider:?}");
    assert!(s.contains("OllamaProvider"), "Debug 应含结构体名: {s}");
    assert!(s.contains("llama3"), "Debug 应含 model: {s}");
    assert!(s.contains(DEFAULT_API_BASE), "Debug 应含 api_base: {s}");
}
