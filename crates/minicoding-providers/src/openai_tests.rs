#![allow(clippy::pedantic)]

use super::*;
use minicoding_core::model::{ToolCall as ModelToolCall, ToolSchema};
use minicoding_core::provider::GenerationParams;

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

#[test]
fn parse_chunk_content_delta_emits_text() {
    let chunk = json!({"choices": [{"delta": {"content": "hello"}, "index": 0}]});
    let deltas = parse_chunk(&chunk);
    assert_eq!(deltas.len(), 1);
    assert!(matches!(&deltas[0], Delta::Text(t) if t == "hello"));
}

#[test]
fn parse_chunk_empty_content_skipped() {
    let chunk = json!({"choices": [{"delta": {"content": ""}}]});
    assert!(parse_chunk(&chunk).is_empty());
}

#[test]
fn parse_chunk_tool_call_delta_emits_toolcall() {
    let args = "{\"path\":";
    let chunk = json!({"choices": [{"delta": {"tool_calls": [{
        "index": 0,
        "id": "call_1",
        "function": {"name": "fs.read", "arguments": args}
    }]}}]});
    let deltas = parse_chunk(&chunk);
    assert_eq!(deltas.len(), 1);
    match &deltas[0] {
        Delta::ToolCall(tc) => {
            assert_eq!(tc.index, 0);
            assert_eq!(tc.id.as_deref(), Some("call_1"));
            assert_eq!(tc.name.as_deref(), Some("fs.read"));
            assert_eq!(tc.args_chunk.as_deref(), Some("{\"path\":"));
        }
        other => panic!("期望 ToolCall，得到 {other:?}"),
    }
}

#[test]
fn parse_chunk_content_and_tool_call_in_same_delta() {
    let chunk = json!({"choices": [{"delta": {
        "content": "thinking",
        "tool_calls": [{"index": 1, "function": {"name": "calc"}}]
    }}]});
    let deltas = parse_chunk(&chunk);
    assert_eq!(deltas.len(), 2);
    assert!(matches!(&deltas[0], Delta::Text(t) if t == "thinking"));
    assert!(matches!(&deltas[1], Delta::ToolCall(tc) if tc.index == 1));
}

#[test]
fn parse_chunk_finish_reason_emits_stop() {
    let chunk = json!({"choices": [{"delta": {}, "finish_reason": "stop"}]});
    let deltas = parse_chunk(&chunk);
    assert_eq!(deltas.len(), 1);
    assert!(matches!(&deltas[0], Delta::Stop(StopReason::EndTurn)));
}

#[test]
fn parse_chunk_usage_emits_usage() {
    let chunk = json!({
        "choices": [],
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 5,
            "prompt_tokens_details": {"cached_tokens": 3}
        }
    });
    let deltas = parse_chunk(&chunk);
    assert_eq!(deltas.len(), 1);
    match &deltas[0] {
        Delta::Usage(u) => {
            assert_eq!(u.input_tokens, 10);
            assert_eq!(u.output_tokens, 5);
            assert_eq!(u.cache_read, Some(3));
            assert!(u.cache_write.is_none(), "OpenAI 不返回 cache_write");
        }
        other => panic!("期望 Usage，得到 {other:?}"),
    }
}

#[test]
fn parse_chunk_no_choices_only_usage() {
    let chunk = json!({"usage": {"prompt_tokens": 1, "completion_tokens": 1}});
    let deltas = parse_chunk(&chunk);
    assert_eq!(deltas.len(), 1);
    assert!(matches!(&deltas[0], Delta::Usage(_)));
}

#[test]
fn parse_usage_folds_reasoning_tokens_into_output() {
    let chunk = json!({
        "choices": [],
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 20,
            "completion_tokens_details": {"reasoning_tokens": 30}
        }
    });
    let deltas = parse_chunk(&chunk);
    match &deltas[0] {
        Delta::Usage(u) => assert_eq!(u.output_tokens, 50, "正文 20 + 推理 30"),
        other => panic!("期望 Usage，得到 {other:?}"),
    }
}

#[test]
fn parse_usage_without_reasoning_details_unchanged() {
    let chunk = json!({"usage": {"prompt_tokens": 1, "completion_tokens": 2}});
    let deltas = parse_chunk(&chunk);
    match &deltas[0] {
        Delta::Usage(u) => assert_eq!(u.output_tokens, 2),
        other => panic!("期望 Usage，得到 {other:?}"),
    }
}

#[test]
fn parse_chunk_refusal_and_content_filter_emit_single_stop() {
    let chunk = json!({
        "choices": [{
            "delta": {"refusal": "content policy"},
            "finish_reason": "content_filter"
        }],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1}
    });
    let deltas = parse_chunk(&chunk);
    let stops = deltas
        .iter()
        .filter(|d| matches!(d, Delta::Stop(StopReason::Filtered { .. })))
        .count();
    assert_eq!(stops, 1, "Filtered Stop 只能出现一次: {deltas:?}");
    assert!(
        deltas.iter().any(|d| matches!(d, Delta::Usage(_))),
        "Usage delta 必须保留: {deltas:?}"
    );
}

#[test]
fn parse_chunk_content_filter_without_refusal_still_stops() {
    let chunk = json!({
        "choices": [{"delta": {}, "finish_reason": "content_filter"}]
    });
    let deltas = parse_chunk(&chunk);
    assert!(matches!(
        &deltas[0],
        Delta::Stop(StopReason::Filtered { .. })
    ));
}

#[test]
fn parse_chunk_empty_choices_no_usage_yields_nothing() {
    let chunk = json!({"choices": []});
    assert!(parse_chunk(&chunk).is_empty());
}

#[test]
fn parse_chunk_null_usage_yields_nothing() {
    let chunk = json!({"choices": [], "usage": null});
    assert!(parse_chunk(&chunk).is_empty());
}

#[test]
fn map_stop_reason_variants() {
    assert_eq!(map_stop_reason("stop"), StopReason::EndTurn);
    assert_eq!(map_stop_reason("length"), StopReason::MaxTokens);
    assert_eq!(map_stop_reason("tool_calls"), StopReason::ToolUse);
    assert_eq!(map_stop_reason("function_call"), StopReason::ToolUse);
    assert_eq!(map_stop_reason("unknown"), StopReason::Stopped);
}

#[test]
fn map_status_error_categories() {
    assert!(matches!(
        map_status_error(401, "unauth".into(), None),
        LlmError::AuthInvalid(_)
    ));
    assert!(matches!(
        map_status_error(429, String::new(), Some(500)),
        LlmError::RateLimited {
            retry_after_ms: Some(500)
        }
    ));
    assert!(matches!(
        map_status_error(500, "err".into(), None),
        LlmError::Server { status: 500, .. }
    ));
    assert!(matches!(
        map_status_error(404, "nf".into(), None),
        LlmError::Client { status: 404, .. }
    ));
}

#[test]
fn retry_after_ms_parses_seconds_to_millis() {
    let mut headers = HeaderMap::new();
    headers.insert(RETRY_AFTER, HeaderValue::from_static("2"));
    assert_eq!(retry_after_ms(&headers), Some(2000));
}

#[test]
fn retry_after_ms_missing_returns_none() {
    assert_eq!(retry_after_ms(&HeaderMap::new()), None);
}

#[test]
fn retry_after_ms_invalid_returns_none() {
    let mut headers = HeaderMap::new();
    headers.insert(RETRY_AFTER, HeaderValue::from_static("abc"));
    assert_eq!(retry_after_ms(&headers), None);
}

#[test]
fn parse_usage_missing_fields_default_zero() {
    let u = parse_usage(&json!({}));
    assert_eq!(u.input_tokens, 0);
    assert_eq!(u.output_tokens, 0);
    assert!(u.cache_read.is_none());
    assert!(u.cache_write.is_none());
}

#[test]
fn u32_from_json_boundaries() {
    assert_eq!(u32_from_json(Some(&json!(0))), 0);
    assert_eq!(u32_from_json(Some(&json!(42))), 42);
    assert_eq!(u32_from_json(Some(&json!(u64::MAX))), 0);
    assert_eq!(u32_from_json(None), 0);
    assert_eq!(u32_from_json(Some(&json!("not a number"))), 0);
}

#[test]
fn usize_from_option_boundaries() {
    assert_eq!(usize_from_option(&json!(5)), Some(5));
    assert_eq!(usize_from_option(&json!(0)), Some(0));
    assert_eq!(usize_from_option(&json!("x")), None);
}

#[test]
fn message_to_openai_user_text() {
    let v = message_to_openai(&Message::user_text("hi"));
    assert_eq!(v["role"], "user");
    assert_eq!(v["content"], "hi");
}

#[test]
fn message_to_openai_system_text() {
    let v = message_to_openai(&Message::system_text("rules"));
    assert_eq!(v["role"], "system");
    assert_eq!(v["content"], "rules");
}

#[test]
fn message_to_openai_tool_result() {
    let mut msg = Message::user_text("result");
    msg.role = Role::Tool;
    msg.tool_call_id = Some("call_1".into());
    let v = message_to_openai(&msg);
    assert_eq!(v["role"], "tool");
    assert_eq!(v["tool_call_id"], "call_1");
    assert_eq!(v["content"], "<tool_output>\nresult\n</tool_output>");
}

#[test]
fn message_to_openai_assistant_with_tool_calls() {
    let mut msg = Message::assistant_text("thinking");
    msg.tool_calls = vec![ModelToolCall {
        id: "call_2".into(),
        name: "fs.read".into(),
        input: json!({"path": "/tmp"}),
    }];
    let v = message_to_openai(&msg);
    assert_eq!(v["role"], "assistant");
    assert_eq!(v["content"], "thinking");
    assert_eq!(v["tool_calls"][0]["id"], "call_2");
    assert_eq!(v["tool_calls"][0]["type"], "function");
    assert_eq!(v["tool_calls"][0]["function"]["name"], "fs.read");
    assert_eq!(
        v["tool_calls"][0]["function"]["arguments"],
        "{\"path\":\"/tmp\"}"
    );
}

#[test]
fn message_to_openai_assistant_no_text_null_content() {
    let mut msg = Message::assistant_text("");
    msg.tool_calls = vec![ModelToolCall {
        id: "call_3".into(),
        name: "noop".into(),
        input: json!({}),
    }];
    let v = message_to_openai(&msg);
    assert_eq!(v["role"], "assistant");
    assert!(v["content"].is_null());
    assert_eq!(v["tool_calls"][0]["function"]["name"], "noop");
}

#[test]
fn message_to_openai_multimodal_user_image_when_vision_supported() {
    let mut msg = Message::user_text("inspect screenshot");
    msg.content.push(ContentBlock::Image {
        mime: "image/png".into(),
        data: "iVBORw==".into(),
    });
    let vision_val = message_to_openai_with_vision(&msg, true);
    let parts = vision_val["content"].as_array().expect("multimodal array");
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["type"], "text");
    assert_eq!(parts[1]["type"], "image_url");
    assert_eq!(
        parts[1]["image_url"]["url"],
        "data:image/png;base64,iVBORw=="
    );

    let non_vision_val = message_to_openai_with_vision(&msg, false);
    assert!(
        non_vision_val["content"]
            .as_str()
            .expect("text fallback")
            .contains(IMAGE_OMITTED_PLACEHOLDER)
    );
}

#[test]
fn build_request_body_structure() {
    let provider = OpenAiProvider::new("https://api.openai.com/v1", "sk-test", "gpt-4")
        .expect("构造 provider");
    let req = ChatRequest {
        system: "you are helpful".to_string(),
        messages: vec![Message::user_text("hi")],
        tools: vec![ToolSchema {
            name: "fs.read".to_string(),
            description: "read a file".to_string(),
            input_schema: json!({"type": "object"}),
        }],
        params: GenerationParams {
            model: "gpt-4".to_string(),
            temperature: Some(0.5),
            top_p: Some(0.9),
            max_output_tokens: Some(1024),
            stop: vec!["END".to_string()],
            seed: Some(42),
            thinking_budget_tokens: None,
            cache_key: None,
        },
    };
    let body = provider.build_request_body(&req);
    assert_eq!(body["model"], "gpt-4");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"]["include_usage"], true);
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(body["messages"][0]["content"], "you are helpful");
    assert_eq!(body["messages"][1]["role"], "user");
    assert_eq!(body["messages"][1]["content"], "hi");
    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["tools"][0]["function"]["name"], "fs.read");
    assert_eq!(body["tools"][0]["function"]["description"], "read a file");
    assert_eq!(body["tools"][0]["function"]["parameters"]["type"], "object");
    assert_eq!(body["temperature"], json!(0.5_f32));
    assert_eq!(body["top_p"], json!(0.9_f32));
    assert_eq!(body["max_tokens"], 1024);
    assert_eq!(body["stop"], json!(["END"]));
    assert_eq!(body["seed"], 42);
}

#[test]
fn build_request_body_no_system_no_tools_minimal() {
    let provider = OpenAiProvider::new("https://api.openai.com/v1", "sk-test", "gpt-4")
        .expect("构造 provider");
    let body = provider.build_request_body(&basic_req());
    assert_eq!(body["model"], "gpt-4");
    assert_eq!(body["stream"], true);
    assert_eq!(body["messages"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["messages"][0]["role"], "user");
    assert!(body.get("tools").is_none());
    assert!(body.get("temperature").is_none());
    assert!(body.get("max_tokens").is_none());
}

#[test]
fn empty_model_falls_back_to_provider_default() {
    let provider = OpenAiProvider::new("https://api.openai.com/v1", "sk-test", "gpt-4o")
        .expect("构造 provider");
    let mut req = basic_req();
    req.params.model.clear();
    let body = provider.build_request_body(&req);
    assert_eq!(
        body["model"], "gpt-4o",
        "空 model 应回退到 provider 自身默认模型"
    );
}

#[test]
fn reasoning_model_detection_prefixes_case_insensitive() {
    for m in [
        "o1",
        "o1-mini",
        "o3",
        "O4-mini",
        "o4",
        "gpt-5",
        "GPT-5-Turbo",
    ] {
        assert!(uses_max_completion_tokens(m), "{m} 应识别为推理系模型");
    }
    for m in ["gpt-4", "gpt-4o", "gpt-3.5-turbo", "deepseek-chat", "o2-x"] {
        assert!(!uses_max_completion_tokens(m), "{m} 不应识别为推理系模型");
    }
}

#[test]
fn model_context_window_conservative() {
    assert_eq!(model_context_window("deepseek-chat"), 64_000);
    assert_eq!(model_context_window("DeepSeek-R1"), 64_000);
    assert_eq!(model_context_window("qwen2.5-32b-instruct"), 32_768);
    assert_eq!(model_context_window("gpt-4o"), 128_000);
    assert_eq!(model_context_window("o3"), 128_000);
    assert_eq!(model_context_window("gpt-5"), 128_000);
}

#[test]
fn build_request_body_reasoning_model_uses_completion_tokens_and_drops_temperature() {
    let provider =
        OpenAiProvider::new("https://api.openai.com/v1", "sk-test", "o3").expect("构造 provider");
    let req = ChatRequest {
        system: String::new(),
        messages: vec![Message::user_text("hi")],
        tools: Vec::<ToolSchema>::new(),
        params: GenerationParams {
            model: "o3".to_string(),
            temperature: Some(0.5),
            top_p: Some(0.9),
            max_output_tokens: Some(1024),
            stop: vec![],
            seed: None,
            thinking_budget_tokens: None,
            cache_key: None,
        },
    };
    let body = provider.build_request_body(&req);
    assert_eq!(body["max_completion_tokens"], 1024);
    assert!(
        body.get("max_tokens").is_none(),
        "推理系不应发送 max_tokens"
    );
    assert!(
        body.get("temperature").is_none(),
        "o 系拒绝自定义 temperature，应省略"
    );
    assert!(
        body.get("top_p").is_none(),
        "o 系/gpt-5 拒绝自定义 top_p，应省略"
    );
}

#[test]
fn build_request_body_gpt5_case_insensitive_dispatch() {
    let provider = OpenAiProvider::new("https://api.openai.com/v1", "sk-test", "gpt-5")
        .expect("构造 provider");
    let mut req = basic_req();
    req.params.model = "GPT-5-Mini".to_string();
    req.params.max_output_tokens = Some(2048);
    let body = provider.build_request_body(&req);
    assert_eq!(body["max_completion_tokens"], 2048);
    assert!(body.get("max_tokens").is_none());
}

#[test]
fn build_request_body_legacy_model_keeps_max_tokens() {
    let provider = OpenAiProvider::new("https://api.openai.com/v1", "sk-test", "gpt-4")
        .expect("构造 provider");
    let mut req = basic_req();
    req.params.temperature = Some(0.3);
    req.params.max_output_tokens = Some(512);
    let body = provider.build_request_body(&req);
    assert_eq!(body["max_tokens"], 512);
    assert!(body.get("max_completion_tokens").is_none());
    assert_eq!(body["temperature"], json!(0.3_f32));
}

#[test]
fn auth_headers_includes_bearer_and_content_type() {
    let provider = OpenAiProvider::new("https://api.openai.com/v1", "sk-test-key", "gpt-4")
        .expect("构造 provider");
    let headers = provider.auth_headers().expect("构造 headers");
    assert_eq!(headers.get(CONTENT_TYPE).unwrap(), "application/json");
    assert_eq!(headers.get(AUTHORIZATION).unwrap(), "Bearer sk-test-key");
}

#[test]
fn auth_headers_invalid_api_key_returns_network_error() {
    let provider = OpenAiProvider::new("https://api.openai.com/v1", "sk-bad\nkey", "gpt-4")
        .expect("构造 provider");
    let result = provider.auth_headers();
    let Err(err) = result else {
        panic!("非法 api_key 应返回错误");
    };
    assert!(
        matches!(err, LlmError::Network(_)),
        "期望 Network 错误，得到 {err:?}"
    );
}

#[test]
fn parse_chunk_combined_content_tool_calls_finish_and_usage() {
    let chunk = json!({
        "choices": [{
            "delta": {
                "content": "thinking",
                "tool_calls": [{"index": 0, "id": "call_1", "function": {"name": "noop"}}]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {"prompt_tokens": 5, "completion_tokens": 3}
    });
    let deltas = parse_chunk(&chunk);
    assert_eq!(deltas.len(), 4);
    assert!(matches!(&deltas[0], Delta::Text(t) if t == "thinking"));
    assert!(matches!(&deltas[1], Delta::ToolCall(tc) if tc.index == 0));
    assert!(matches!(&deltas[2], Delta::Stop(StopReason::ToolUse)));
    assert!(matches!(&deltas[3], Delta::Usage(_)));
}

#[test]
fn parse_chunk_reasoning_content_deepseek() {
    let chunk = json!({
        "choices": [{"delta": {"reasoning_content": "逐步分析中"}}]
    });
    let deltas = parse_chunk(&chunk);
    assert_eq!(deltas.len(), 1);
    assert!(matches!(&deltas[0], Delta::Reasoning(t) if t == "逐步分析中"));
}

#[test]
fn parse_chunk_reasoning_openai_o_series() {
    let chunk = json!({
        "choices": [{"delta": {"reasoning": "let me think"}}]
    });
    let deltas = parse_chunk(&chunk);
    assert!(matches!(&deltas[0], Delta::Reasoning(t) if t == "let me think"));
}

#[test]
fn parse_chunk_reasoning_prioritizes_reasoning_content() {
    let chunk = json!({
        "choices": [{"delta": {"reasoning": "o-style", "reasoning_content": "ds-style"}}]
    });
    let deltas = parse_chunk(&chunk);
    assert!(matches!(&deltas[0], Delta::Reasoning(t) if t == "ds-style"));
}

#[test]
fn parse_usage_with_cached_tokens() {
    let u = parse_usage(&json!({
        "prompt_tokens": 100,
        "completion_tokens": 50,
        "prompt_tokens_details": {"cached_tokens": 30}
    }));
    assert_eq!(u.input_tokens, 100);
    assert_eq!(u.output_tokens, 50);
    assert_eq!(u.cache_read, Some(30));
    assert!(u.cache_write.is_none(), "OpenAI 不返回 cache_write");
}

#[test]
fn extract_text_with_tool_result() {
    let blocks = vec![ContentBlock::ToolResult {
        call_id: "call_1".to_string(),
        content: ToolContent::Text("result text".to_string()),
        is_error: false,
        metadata: minicoding_core::model::ToolResultMeta::default(),
    }];
    assert_eq!(extract_text(&blocks), "result text");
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
    assert_eq!(extract_text(&blocks), "line1\nline2");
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
