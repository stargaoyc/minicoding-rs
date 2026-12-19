#![allow(clippy::pedantic)]

use super::*;
use futures::stream::StreamExt;
use minicoding_core::model::ToolSchema;
use minicoding_core::provider::GenerationParams;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn basic_req() -> ChatRequest {
    ChatRequest {
        system: String::new(),
        messages: vec![Message::user_text("hi")],
        tools: Vec::<ToolSchema>::new(),
        params: GenerationParams {
            model: "claude-3-5-sonnet".to_string(),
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

fn sse_event(json: &Value) -> String {
    format!("data: {json}\n\n")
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

#[tokio::test]
async fn chat_stream_parses_text_delta() {
    let server = MockServer::start().await;
    let event = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "text_delta", "text": "hello"}
    });
    let sse_body = sse_event(&event);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(sse_body)
                .insert_header("content-type", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let provider = AnthropicProvider::new(server.uri(), "sk-test", "claude-3-5-sonnet")
        .expect("构造 provider");
    let stream = provider
        .chat_stream(basic_req())
        .await
        .expect("chat_stream");
    let deltas = collect_deltas(stream).await;
    assert_eq!(deltas.len(), 1);
    assert!(matches!(&deltas[0], Delta::Text(t) if t == "hello"));
}

#[tokio::test]
async fn chat_stream_parses_tool_use_and_input_json_delta() {
    let server = MockServer::start().await;
    let start = json!({
        "type": "content_block_start",
        "index": 0,
        "content_block": {"type": "tool_use", "id": "toolu_01", "name": "fs.read", "input": {}}
    });
    let delta = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "input_json_delta", "partial_json": "{\"path\":\"/tmp\"}"}
    });
    let sse_body = format!("{}{}", sse_event(&start), sse_event(&delta));
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(sse_body)
                .insert_header("content-type", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let provider = AnthropicProvider::new(server.uri(), "sk-test", "claude-3-5-sonnet")
        .expect("构造 provider");
    let stream = provider
        .chat_stream(basic_req())
        .await
        .expect("chat_stream");
    let deltas = collect_deltas(stream).await;
    assert_eq!(deltas.len(), 2);
    match &deltas[0] {
        Delta::ToolCall(tc) => {
            assert_eq!(tc.index, 0);
            assert_eq!(tc.id.as_deref(), Some("toolu_01"));
            assert_eq!(tc.name.as_deref(), Some("fs.read"));
        }
        other => panic!("期望 ToolCall，得到 {other:?}"),
    }
    match &deltas[1] {
        Delta::ToolCall(tc) => {
            assert_eq!(tc.args_chunk.as_deref(), Some("{\"path\":\"/tmp\"}"));
        }
        other => panic!("期望 ToolCall(args)，得到 {other:?}"),
    }
}

#[tokio::test]
async fn chat_stream_emits_stop_and_usage() {
    let server = MockServer::start().await;
    let text_chunk = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "text_delta", "text": "ok"}
    });
    let stop_chunk = json!({
        "type": "message_delta",
        "delta": {"stop_reason": "end_turn"},
        "usage": {"output_tokens": 5}
    });
    let sse_body = format!("{}{}", sse_event(&text_chunk), sse_event(&stop_chunk));
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(sse_body)
                .insert_header("content-type", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let provider = AnthropicProvider::new(server.uri(), "sk-test", "claude-3-5-sonnet")
        .expect("构造 provider");
    let stream = provider
        .chat_stream(basic_req())
        .await
        .expect("chat_stream");
    let deltas = collect_deltas(stream).await;
    assert_eq!(deltas.len(), 3);
    assert!(matches!(&deltas[0], Delta::Text(t) if t == "ok"));
    assert!(matches!(&deltas[1], Delta::Stop(StopReason::EndTurn)));
    assert!(matches!(&deltas[2], Delta::Usage(_)));
}

#[tokio::test]
async fn chat_stream_message_stop_terminates_cleanly() {
    let server = MockServer::start().await;
    let sse_body = sse_event(&json!({"type": "message_stop"}));
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(sse_body)
                .insert_header("content-type", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let provider = AnthropicProvider::new(server.uri(), "sk-test", "claude-3-5-sonnet")
        .expect("构造 provider");
    let stream = provider
        .chat_stream(basic_req())
        .await
        .expect("chat_stream");
    let deltas = collect_deltas(stream).await;
    assert!(deltas.is_empty(), "expected empty: deltas");
}

#[tokio::test]
async fn chat_stream_401_returns_client_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(401).set_body_string("unauthorized"))
        .mount(&server)
        .await;

    let provider = AnthropicProvider::new(server.uri(), "sk-test", "claude-3-5-sonnet")
        .expect("构造 provider");
    let result = provider.chat_stream(basic_req()).await;
    let Err(err) = result else {
        panic!("401 应返回错误，但 chat_stream 成功");
    };
    match err {
        LlmError::AuthInvalid(body) => {
            assert_eq!(body, "unauthorized");
        }
        other => panic!("期望 AuthInvalid 错误，得到 {other:?}"),
    }
}

#[tokio::test]
async fn chat_stream_429_returns_rate_limited_with_retry_after() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(429)
                .set_body_string("slow down")
                .insert_header("retry-after", "3"),
        )
        .mount(&server)
        .await;

    let provider = AnthropicProvider::new(server.uri(), "sk-test", "claude-3-5-sonnet")
        .expect("构造 provider");
    let result = provider.chat_stream(basic_req()).await;
    let Err(err) = result else {
        panic!("429 应返回错误，但 chat_stream 成功");
    };
    match err {
        LlmError::RateLimited { retry_after_ms } => {
            assert_eq!(retry_after_ms, Some(3000));
        }
        other => panic!("期望 RateLimited 错误，得到 {other:?}"),
    }
}

#[tokio::test]
async fn chat_stream_500_returns_server_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(500).set_body_string("internal error"))
        .mount(&server)
        .await;

    let provider = AnthropicProvider::new(server.uri(), "sk-test", "claude-3-5-sonnet")
        .expect("构造 provider");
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
    let provider =
        AnthropicProvider::new(base, "sk-test", "claude-3-5-sonnet").expect("构造 provider");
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
    let sse_body = "data: not valid json\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(sse_body)
                .insert_header("content-type", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let provider = AnthropicProvider::new(server.uri(), "sk-test", "claude-3-5-sonnet")
        .expect("构造 provider");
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
async fn chat_stream_sends_x_api_key_and_anthropic_version() {
    let server = MockServer::start().await;
    let expected_body = json!({"model": "claude-3-5-sonnet"});
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "sk-test"))
        .and(header("anthropic-version", "2023-06-01"))
        .and(body_partial_json(expected_body))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("data: {\"type\":\"message_stop\"}\n\n")
                .insert_header("content-type", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let provider = AnthropicProvider::new(server.uri(), "sk-test", "claude-3-5-sonnet")
        .expect("构造 provider");
    let stream = provider
        .chat_stream(basic_req())
        .await
        .expect("chat_stream");
    let _ = collect_deltas(stream).await;
}
