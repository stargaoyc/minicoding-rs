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
            model: "gpt-4".to_string(),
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
async fn chat_stream_parses_sse_content_to_text_delta() {
    let server = MockServer::start().await;
    let chunk = json!({"choices": [{"delta": {"content": "hello"}, "index": 0}]});
    let sse_body = format!("{}data: [DONE]\n\n", sse_event(&chunk));
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(sse_body)
                .insert_header("content-type", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let provider = OpenAiProvider::new(server.uri(), "sk-test", "gpt-4").expect("构造 provider");
    let stream = provider
        .chat_stream(basic_req())
        .await
        .expect("chat_stream");
    let deltas = collect_deltas(stream).await;
    assert_eq!(deltas.len(), 1);
    assert!(matches!(&deltas[0], Delta::Text(t) if t == "hello"));
}

#[tokio::test]
async fn chat_stream_parses_tool_call_delta() {
    let server = MockServer::start().await;
    let args = "{\"path\":\"/tmp\"}";
    let chunk = json!({"choices": [{"delta": {"tool_calls": [{
        "index": 0,
        "id": "call_1",
        "function": {"name": "fs.read", "arguments": args}
    }]}}]});
    let sse_body = format!("{}data: [DONE]\n\n", sse_event(&chunk));
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(sse_body)
                .insert_header("content-type", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let provider = OpenAiProvider::new(server.uri(), "sk-test", "gpt-4").expect("构造 provider");
    let stream = provider
        .chat_stream(basic_req())
        .await
        .expect("chat_stream");
    let deltas = collect_deltas(stream).await;
    assert_eq!(deltas.len(), 1);
    match &deltas[0] {
        Delta::ToolCall(tc) => {
            assert_eq!(tc.index, 0);
            assert_eq!(tc.id.as_deref(), Some("call_1"));
            assert_eq!(tc.name.as_deref(), Some("fs.read"));
            assert_eq!(tc.args_chunk.as_deref(), Some(args));
        }
        other => panic!("期望 ToolCall，得到 {other:?}"),
    }
}

#[tokio::test]
async fn chat_stream_done_sentinel_terminates_cleanly() {
    let server = MockServer::start().await;
    let sse_body = "data: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(sse_body)
                .insert_header("content-type", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let provider = OpenAiProvider::new(server.uri(), "sk-test", "gpt-4").expect("构造 provider");
    let stream = provider
        .chat_stream(basic_req())
        .await
        .expect("chat_stream");
    let deltas = collect_deltas(stream).await;
    assert!(deltas.is_empty(), "expected empty: deltas");
}

#[tokio::test]
async fn chat_stream_emits_stop_and_usage() {
    let server = MockServer::start().await;
    let text_chunk = json!({"choices": [{"delta": {"content": "ok"}, "index": 0}]});
    let stop_chunk = json!({
        "choices": [{"delta": {}, "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens": 8, "completion_tokens": 2}
    });
    let sse_body = format!(
        "{}{}data: [DONE]\n\n",
        sse_event(&text_chunk),
        sse_event(&stop_chunk)
    );
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(sse_body)
                .insert_header("content-type", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let provider = OpenAiProvider::new(server.uri(), "sk-test", "gpt-4").expect("构造 provider");
    let stream = provider
        .chat_stream(basic_req())
        .await
        .expect("chat_stream");
    let deltas = collect_deltas(stream).await;
    assert_eq!(deltas.len(), 3);
    assert!(matches!(&deltas[0], Delta::Text(t) if t == "ok"));
    assert!(matches!(&deltas[1], Delta::Stop(StopReason::ToolUse)));
    match &deltas[2] {
        Delta::Usage(u) => {
            assert_eq!(u.input_tokens, 8);
            assert_eq!(u.output_tokens, 2);
        }
        other => panic!("期望 Usage，得到 {other:?}"),
    }
}

#[tokio::test]
async fn chat_stream_401_returns_client_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(401).set_body_string("unauthorized"))
        .mount(&server)
        .await;

    let provider = OpenAiProvider::new(server.uri(), "sk-test", "gpt-4").expect("构造 provider");
    let result = provider.chat_stream(basic_req()).await;
    let Err(err) = result else {
        panic!("401 应返回错误，但 chat_stream 成功");
    };
    match err {
        LlmError::AuthInvalid(body) => {
            assert_eq!(body, "unauthorized");
        }
        other => panic!("期望 Client 错误，得到 {other:?}"),
    }
}

#[tokio::test]
async fn chat_stream_429_returns_rate_limited_with_retry_after() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429)
                .set_body_string("slow down")
                .insert_header("retry-after", "5"),
        )
        .mount(&server)
        .await;

    let provider = OpenAiProvider::new(server.uri(), "sk-test", "gpt-4").expect("构造 provider");
    let result = provider.chat_stream(basic_req()).await;
    let Err(err) = result else {
        panic!("429 应返回错误，但 chat_stream 成功");
    };
    match err {
        LlmError::RateLimited { retry_after_ms } => {
            assert_eq!(retry_after_ms, Some(5000));
        }
        other => panic!("期望 RateLimited 错误，得到 {other:?}"),
    }
}

#[tokio::test]
async fn chat_stream_connection_refused_returns_network_error() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local addr");
    drop(listener);

    let base = format!("http://{addr}");
    let provider = OpenAiProvider::new(base, "sk-test", "gpt-4").expect("构造 provider");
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
async fn chat_stream_sends_bearer_auth_and_model() {
    let server = MockServer::start().await;
    let expected_body = json!({"model": "gpt-4"});
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer sk-test"))
        .and(body_partial_json(expected_body))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("data: [DONE]\n\n")
                .insert_header("content-type", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let provider = OpenAiProvider::new(server.uri(), "sk-test", "gpt-4").expect("构造 provider");
    let stream = provider
        .chat_stream(basic_req())
        .await
        .expect("chat_stream");
    let _ = collect_deltas(stream).await;
}

#[test]
fn provider_id_and_capabilities() {
    let provider = OpenAiProvider::new("https://api.openai.com/v1", "sk-test", "gpt-4")
        .expect("构造 provider");
    assert_eq!(provider.id(), PROVIDER_ID);
    let caps = provider.capabilities();
    assert!(caps.supports_tool_call);
    assert!(caps.supports_streaming);
    assert!(caps.supports_json_mode);
    assert!(!caps.supports_vision);
}

#[tokio::test]
async fn count_tokens_delegates_to_tokenizer() {
    let provider = OpenAiProvider::new("https://api.openai.com/v1", "sk-test", "gpt-4")
        .expect("构造 provider");
    let n = provider
        .count_tokens(&[Message::user_text("hello world")])
        .await;
    assert!(n > 0, "count_tokens 应返回正数: {n}");
}

#[test]
fn debug_does_not_leak_api_key() {
    let provider = OpenAiProvider::new("https://api.openai.com/v1", "sk-secret-12345", "gpt-4")
        .expect("构造 provider");
    let s = format!("{provider:?}");
    assert!(
        !s.contains("sk-secret"),
        "Debug 不应泄漏 api_key 前缀（resolver 隐藏）: {s}"
    );
    assert!(
        !s.contains("secret-12345"),
        "Debug 不应泄漏完整 api_key: {s}"
    );
}

#[tokio::test]
async fn chat_stream_500_returns_server_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string("internal error"))
        .mount(&server)
        .await;

    let provider = OpenAiProvider::new(server.uri(), "sk-test", "gpt-4").expect("构造 provider");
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
async fn chat_stream_invalid_json_returns_parse_error() {
    let server = MockServer::start().await;
    let sse_body = "data: not valid json\n\ndata: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(sse_body)
                .insert_header("content-type", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let provider = OpenAiProvider::new(server.uri(), "sk-test", "gpt-4").expect("构造 provider");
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
async fn chat_stream_multiple_tool_calls_in_single_chunk() {
    let server = MockServer::start().await;
    let chunk = json!({"choices": [{"delta": {"tool_calls": [
        {"index": 0, "id": "call_1", "function": {"name": "fs.read", "arguments": "{}"}},
        {"index": 1, "id": "call_2", "function": {"name": "fs.write", "arguments": "{}"}}
    ]}}]});
    let sse_body = format!("{}data: [DONE]\n\n", sse_event(&chunk));
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(sse_body)
                .insert_header("content-type", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let provider = OpenAiProvider::new(server.uri(), "sk-test", "gpt-4").expect("构造 provider");
    let stream = provider
        .chat_stream(basic_req())
        .await
        .expect("chat_stream");
    let deltas = collect_deltas(stream).await;
    assert_eq!(deltas.len(), 2);
    match &deltas[0] {
        Delta::ToolCall(tc) => {
            assert_eq!(tc.index, 0);
            assert_eq!(tc.id.as_deref(), Some("call_1"));
            assert_eq!(tc.name.as_deref(), Some("fs.read"));
        }
        other => panic!("期望 ToolCall[0]，得到 {other:?}"),
    }
    match &deltas[1] {
        Delta::ToolCall(tc) => {
            assert_eq!(tc.index, 1);
            assert_eq!(tc.id.as_deref(), Some("call_2"));
            assert_eq!(tc.name.as_deref(), Some("fs.write"));
        }
        other => panic!("期望 ToolCall[1]，得到 {other:?}"),
    }
}

#[tokio::test]
async fn chat_stream_trailing_slash_in_api_base_normalized() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("data: [DONE]\n\n")
                .insert_header("content-type", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let base = format!("{}/", server.uri());
    let provider = OpenAiProvider::new(base, "sk-test", "gpt-4").expect("构造 provider");
    let stream = provider
        .chat_stream(basic_req())
        .await
        .expect("chat_stream");
    let deltas = collect_deltas(stream).await;
    assert!(deltas.is_empty(), "expected empty: deltas");
}

#[tokio::test]
async fn chat_stream_surfaces_in_stream_json_error_as_llm_error() {
    use futures::StreamExt;
    let server = MockServer::start().await;
    let sse_body = "data: {\"error\":{\"message\":\"maximum context length exceeded\",\"code\":\"context_length_exceeded\"}}\n\n";
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(sse_body)
                .insert_header("content-type", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let provider = OpenAiProvider::new(server.uri(), "sk-test", "openai/o3-mini").expect("构造");
    assert!(uses_max_completion_tokens("openai/o3-mini"));
    let mut stream = provider
        .chat_stream(basic_req())
        .await
        .expect("chat_stream");
    let first = stream.next().await.expect("error item");
    assert!(matches!(first, Err(LlmError::ContextLength(_))));
}
