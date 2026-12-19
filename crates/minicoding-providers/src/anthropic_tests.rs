#![allow(clippy::pedantic)]

use super::*;
use minicoding_core::model::ToolSchema;
use minicoding_core::provider::GenerationParams;

/// 构造最小 `ChatRequest`（无 system、无 tools、无生成参数）。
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

#[test]
fn parse_message_start_emits_usage() {
    let ev = json!({
        "type": "message_start",
        "message": {"usage": {"input_tokens": 10, "output_tokens": 1}}
    });
    let deltas = parse_event(&ev);
    assert_eq!(deltas.len(), 1);
    match &deltas[0] {
        Delta::Usage(u) => {
            assert_eq!(u.input_tokens, 10);
            assert_eq!(u.output_tokens, 1);
        }
        other => panic!("期望 Usage，得到 {other:?}"),
    }
}

#[test]
fn parse_text_delta_emits_text() {
    let ev = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "text_delta", "text": "Hello"}
    });
    let deltas = parse_event(&ev);
    assert_eq!(deltas.len(), 1);
    match &deltas[0] {
        Delta::Text(t) => assert_eq!(t, "Hello"),
        other => panic!("期望 Text，得到 {other:?}"),
    }
}

#[test]
fn parse_tool_use_start_emits_toolcall_id_name() {
    let ev = json!({
        "type": "content_block_start",
        "index": 1,
        "content_block": {"type": "tool_use", "id": "toolu_01", "name": "fs.read", "input": {}}
    });
    let deltas = parse_event(&ev);
    assert_eq!(deltas.len(), 1);
    match &deltas[0] {
        Delta::ToolCall(tc) => {
            assert_eq!(tc.index, 1);
            assert_eq!(tc.id.as_deref(), Some("toolu_01"));
            assert_eq!(tc.name.as_deref(), Some("fs.read"));
            assert!(tc.args_chunk.is_none());
        }
        other => panic!("期望 ToolCall，得到 {other:?}"),
    }
}

#[test]
fn parse_input_json_delta_emits_args_chunk() {
    let ev = json!({
        "type": "content_block_delta",
        "index": 1,
        "delta": {"type": "input_json_delta", "partial_json": "{\"path\":"}
    });
    let deltas = parse_event(&ev);
    assert_eq!(deltas.len(), 1);
    match &deltas[0] {
        Delta::ToolCall(tc) => {
            assert_eq!(tc.index, 1);
            assert_eq!(tc.args_chunk.as_deref(), Some("{\"path\":"));
        }
        other => panic!("期望 ToolCall，得到 {other:?}"),
    }
}

#[test]
fn parse_message_delta_emits_stop_and_usage() {
    let ev = json!({
        "type": "message_delta",
        "delta": {"stop_reason": "tool_use"},
        "usage": {"output_tokens": 42}
    });
    let deltas = parse_event(&ev);
    assert_eq!(deltas.len(), 2);
    assert!(matches!(deltas[0], Delta::Stop(StopReason::ToolUse)));
    assert!(matches!(deltas[1], Delta::Usage(_)));
}

#[test]
fn parse_message_stop_and_ping_skipped() {
    assert!(parse_event(&json!({"type": "message_stop"})).is_empty());
    assert!(parse_event(&json!({"type": "ping"})).is_empty());
    assert!(parse_event(&json!({"type": "content_block_stop", "index": 0})).is_empty());
}

#[test]
fn map_stop_reason_variants() {
    assert_eq!(map_stop_reason("end_turn"), StopReason::EndTurn);
    assert_eq!(map_stop_reason("max_tokens"), StopReason::MaxTokens);
    assert_eq!(map_stop_reason("tool_use"), StopReason::ToolUse);
    assert_eq!(map_stop_reason("stop_sequence"), StopReason::Stopped);
    assert_eq!(map_stop_reason("unknown"), StopReason::Stopped);
}

#[test]
fn tool_result_message_maps_to_user_tool_result() {
    let mut msg = Message::user_text("result");
    msg.role = Role::Tool;
    msg.tool_call_id = Some("toolu_01".into());
    let v = message_to_anthropic(&msg);
    assert_eq!(v["role"], "user");
    assert_eq!(v["content"][0]["type"], "tool_result");
    assert_eq!(v["content"][0]["tool_use_id"], "toolu_01");
    assert_eq!(
        v["content"][0]["content"],
        "<tool_output>\nresult\n</tool_output>"
    );
}

#[test]
fn assistant_with_tool_calls_emits_tool_use_blocks() {
    let mut msg = Message::assistant_text("thinking");
    msg.tool_calls = vec![minicoding_core::model::ToolCall {
        id: "toolu_02".into(),
        name: "fs.read".into(),
        input: json!({"path": "/tmp"}),
    }];
    let v = message_to_anthropic(&msg);
    assert_eq!(v["role"], "assistant");
    assert_eq!(v["content"][0]["type"], "text");
    assert_eq!(v["content"][0]["text"], "thinking");
    assert_eq!(v["content"][1]["type"], "tool_use");
    assert_eq!(v["content"][1]["id"], "toolu_02");
    assert_eq!(v["content"][1]["input"]["path"], "/tmp");
}

#[test]
fn image_content_maps_to_base64_source() {
    let blocks = content_to_blocks(&[ContentBlock::Image {
        mime: "image/png".into(),
        data: "iVBOR...".into(),
    }]);
    assert_eq!(blocks[0]["type"], "image");
    assert_eq!(blocks[0]["source"]["type"], "base64");
    assert_eq!(blocks[0]["source"]["media_type"], "image/png");
    assert_eq!(blocks[0]["source"]["data"], "iVBOR...");
}

#[test]
fn build_request_body_prompt_caching_breakpoints() {
    let provider =
        AnthropicProvider::new("https://api.anthropic.com", "sk-test", "claude-3-5-sonnet")
            .expect("构造");
    let req = ChatRequest {
        system: "rules".into(),
        messages: vec![],
        tools: vec![
            ToolSchema {
                name: "a".into(),
                description: String::new(),
                input_schema: serde_json::json!({"type":"object"}),
            },
            ToolSchema {
                name: "b".into(),
                description: String::new(),
                input_schema: serde_json::json!({"type":"object"}),
            },
        ],
        params: minicoding_core::provider::GenerationParams {
            model: "claude-3-5-sonnet".into(),
            temperature: None,
            top_p: None,
            max_output_tokens: Some(1_024),
            stop: vec![],
            seed: None,
            thinking_budget_tokens: None,
            cache_key: None,
        },
    };
    let body = provider.build_request_body(&req);
    assert_eq!(
        body["system"][0]["cache_control"]["type"],
        json!("ephemeral"),
        "system 尾块应打缓存断点"
    );
    assert!(body["tools"][0].get("cache_control").is_none());
    assert_eq!(
        body["tools"][1]["cache_control"]["type"],
        json!("ephemeral")
    );

    let mut split_req = req;
    split_req.system = format!(
        "stable rules{}<hook_context>\nper-turn reminder\n</hook_context>",
        minicoding_core::prompt::EPHEMERAL_SYSTEM_DELIMITER
    );
    let split_body = provider.build_request_body(&split_req);
    let sys_blocks = split_body["system"].as_array().expect("system blocks");
    assert_eq!(sys_blocks.len(), 2);
    assert_eq!(sys_blocks[0]["text"], json!("stable rules"));
    assert_eq!(sys_blocks[0]["cache_control"]["type"], json!("ephemeral"));
    assert!(sys_blocks[1].get("cache_control").is_none());
    assert!(
        sys_blocks[1]["text"]
            .as_str()
            .unwrap()
            .contains("per-turn reminder")
    );
}

#[test]
fn build_request_body_thinking_disables_temperature() {
    let provider =
        AnthropicProvider::new("https://api.anthropic.com", "sk-test", "claude-3-5-sonnet")
            .expect("构造");
    let req = ChatRequest {
        system: String::new(),
        messages: vec![],
        tools: vec![],
        params: minicoding_core::provider::GenerationParams {
            model: "claude-3-5-sonnet".into(),
            temperature: Some(0.7),
            top_p: None,
            max_output_tokens: Some(2_000),
            stop: vec![],
            seed: None,
            thinking_budget_tokens: Some(1_500),
            cache_key: None,
        },
    };
    let body = provider.build_request_body(&req);
    assert_eq!(body["thinking"]["type"], json!("enabled"));
    assert_eq!(body["thinking"]["budget_tokens"], 1_500);
    assert!(
        body.get("temperature").is_none(),
        "thinking 启用时应省略 temperature"
    );
    assert_eq!(body["max_tokens"], 3_500);
}

#[test]
fn build_request_body_thinking_gates_top_p() {
    let provider =
        AnthropicProvider::new("https://api.anthropic.com", "sk-test", "claude-3-5-sonnet")
            .expect("构造");
    let req = ChatRequest {
        system: String::new(),
        messages: vec![],
        tools: vec![],
        params: minicoding_core::provider::GenerationParams {
            model: "claude-3-5-sonnet".into(),
            temperature: None,
            top_p: Some(0.9),
            max_output_tokens: Some(2_000),
            stop: vec![],
            seed: None,
            thinking_budget_tokens: Some(1_000),
            cache_key: None,
        },
    };
    let body = provider.build_request_body(&req);
    assert_eq!(body["thinking"]["type"], json!("enabled"));
    assert!(body.get("top_p").is_none(), "thinking 启用时应省略 top_p");
    let mut req2 = req.clone();
    req2.params.thinking_budget_tokens = None;
    let body2 = provider.build_request_body(&req2);
    assert_eq!(body2["top_p"], json!(0.9_f32));
}

#[test]
fn compute_max_tokens_matrix() {
    assert_eq!(compute_max_tokens(None, None), 4_096);
    assert_eq!(compute_max_tokens(Some(512), None), 512);
    assert_eq!(compute_max_tokens(Some(9_999), None), 9_999);
    assert_eq!(compute_max_tokens(Some(99_999), None), MAX_OUTPUT_LIMIT);
    assert_eq!(compute_max_tokens(None, Some(1_000)), 5_096);
    assert_eq!(compute_max_tokens(Some(100), Some(500)), 1_524);
    assert_eq!(compute_max_tokens(Some(8_192), Some(8_000)), 8_000 + 8_192);
    assert_eq!(
        compute_max_tokens(None, Some(9_000)),
        9_000 + 4_096,
        "budget+缺省余量，低于 64K 上限不 clamp"
    );
    let over_budget: u32 =
        u32::try_from(THINKING_MAX_OUTPUT_LIMIT + 1_000).expect("fits in u32 on 64-bit");
    assert_eq!(
        compute_max_tokens(None, Some(over_budget)),
        THINKING_MAX_OUTPUT_LIMIT + 1_001
    );
    assert_eq!(
        compute_max_tokens(None, Some(63_000)),
        THINKING_MAX_OUTPUT_LIMIT,
        "budget < 上限：clamp 后仍严格大于 budget"
    );
}

#[test]
fn build_request_body_separates_system() {
    let provider =
        AnthropicProvider::new("https://api.anthropic.com", "sk-test", "claude-3-5-sonnet")
            .expect("构造");
    let req = ChatRequest {
        system: "You are helpful.".into(),
        messages: vec![Message::user_text("hi")],
        tools: vec![],
        params: minicoding_core::provider::GenerationParams {
            model: "claude-3-5-sonnet".into(),
            temperature: None,
            top_p: None,
            max_output_tokens: Some(1_024),
            stop: vec![],
            seed: None,
            thinking_budget_tokens: None,
            cache_key: None,
        },
    };
    let body = provider.build_request_body(&req);
    assert_eq!(body["system"][0]["text"], "You are helpful.");
    assert_eq!(body["messages"][0]["role"], "user");
    assert!(body["messages"][0].get("system").is_none());
    assert_eq!(body["max_tokens"], 1_024);
    assert_eq!(body["stream"], true);
}

#[test]
fn approx_tokenizer_counts_chars_divided_by_4() {
    let tok = ApproxTokenizer;
    assert_eq!(tok.count("abcdefgh"), 2);
    assert_eq!(tok.count("abc"), 1);
    assert_eq!(tok.id(), "anthropic-approx");
}

#[test]
fn build_request_body_with_tools_and_params() {
    let provider =
        AnthropicProvider::new("https://api.anthropic.com", "sk-test", "claude-3-5-sonnet")
            .expect("构造");
    let req = ChatRequest {
        system: "rules".to_string(),
        messages: vec![Message::user_text("hi")],
        tools: vec![ToolSchema {
            name: "fs.read".to_string(),
            description: "read a file".to_string(),
            input_schema: json!({"type": "object"}),
        }],
        params: GenerationParams {
            model: "claude-3-5-sonnet".to_string(),
            temperature: Some(0.7),
            top_p: Some(0.9),
            max_output_tokens: Some(512),
            stop: vec!["END".to_string()],
            seed: None,
            thinking_budget_tokens: None,
            cache_key: None,
        },
    };
    let body = provider.build_request_body(&req);
    assert_eq!(body["model"], "claude-3-5-sonnet");
    assert_eq!(body["stream"], true);
    assert_eq!(body["max_tokens"], 512);
    assert_eq!(body["system"][0]["text"], "rules");
    assert_eq!(body["tools"][0]["name"], "fs.read");
    assert_eq!(body["tools"][0]["description"], "read a file");
    assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
    assert_eq!(body["temperature"], json!(0.7_f32));
    assert_eq!(body["top_p"], json!(0.9_f32));
    assert_eq!(body["stop_sequences"], json!(["END"]));
    assert!(body.get("seed").is_none());
}

#[test]
fn build_request_body_default_max_tokens_when_absent() {
    let provider =
        AnthropicProvider::new("https://api.anthropic.com", "sk-test", "claude-3-5-sonnet")
            .expect("构造");
    let body = provider.build_request_body(&basic_req());
    assert_eq!(body["max_tokens"], 4_096);
}

#[test]
fn build_request_body_no_system_no_tools_minimal() {
    let provider =
        AnthropicProvider::new("https://api.anthropic.com", "sk-test", "claude-3-5-sonnet")
            .expect("构造");
    let body = provider.build_request_body(&basic_req());
    assert_eq!(body["model"], "claude-3-5-sonnet");
    assert_eq!(body["stream"], true);
    assert!(body.get("system").is_none());
    assert!(body.get("tools").is_none());
    assert_eq!(body["messages"].as_array().map(Vec::len), Some(1));
}

#[test]
fn auth_headers_includes_x_api_key_and_version() {
    let provider = AnthropicProvider::new(
        "https://api.anthropic.com",
        "sk-test-key",
        "claude-3-5-sonnet",
    )
    .expect("构造");
    let headers = provider.auth_headers().expect("构造 headers");
    assert_eq!(headers.get(CONTENT_TYPE).unwrap(), "application/json");
    assert_eq!(headers.get("x-api-key").unwrap(), "sk-test-key");
    assert_eq!(headers.get("anthropic-version").unwrap(), "2023-06-01");
}

#[test]
fn auth_headers_invalid_api_key_returns_network_error() {
    let provider = AnthropicProvider::new(
        "https://api.anthropic.com",
        "sk-bad\nkey",
        "claude-3-5-sonnet",
    )
    .expect("构造");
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
fn parse_usage_with_cache_fields() {
    let u = parse_usage(&json!({
        "input_tokens": 100,
        "output_tokens": 50,
        "cache_read_input_tokens": 30,
        "cache_creation_input_tokens": 10
    }));
    assert_eq!(u.input_tokens, 140);
    assert_eq!(u.output_tokens, 50);
    assert_eq!(u.cache_read, Some(30));
    assert_eq!(u.cache_write, Some(10));
}

#[test]
fn parse_event_fallible_maps_stream_error_events() {
    let overloaded = json!({
        "type": "error",
        "error": { "type": "overloaded_error", "message": "Overloaded" }
    });
    let res = parse_event_fallible(&overloaded);
    assert!(matches!(
        res.as_slice(),
        [Err(LlmError::RateLimited { .. })]
    ));

    let ctx_err = json!({
        "type": "error",
        "error": { "type": "invalid_request_error", "message": "prompt is too long: 210000 tokens" }
    });
    let res2 = parse_event_fallible(&ctx_err);
    assert!(matches!(res2.as_slice(), [Err(LlmError::ContextLength(_))]));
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
fn parse_content_block_start_non_tool_use_skipped() {
    let ev = json!({
        "type": "content_block_start",
        "index": 0,
        "content_block": {"type": "text", "text": ""}
    });
    assert!(parse_event(&ev).is_empty());
}

#[test]
fn parse_text_delta_missing_text_skipped() {
    let ev = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "text_delta"}
    });
    assert!(parse_event(&ev).is_empty());
}

#[test]
fn parse_thinking_delta_emits_reasoning() {
    let ev = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "thinking_delta", "thinking": "先分析需求"}
    });
    let deltas = parse_event(&ev);
    assert_eq!(deltas.len(), 1);
    assert!(matches!(&deltas[0], Delta::Reasoning(t) if t == "先分析需求"));

    let sig_event = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "signature_delta", "signature": "sig_123"}
    });
    let sig_deltas = parse_event(&sig_event);
    assert!(matches!(&sig_deltas[0], Delta::ThinkingSignature(s) if s == "sig_123"));

    let mut msg = Message::assistant_text("calling tool");
    msg.content.insert(
        0,
        ContentBlock::Thinking {
            thinking: "reasoning".into(),
            signature: Some("sig_123".into()),
        },
    );
    msg.tool_calls.push(minicoding_core::model::ToolCall {
        id: "toolu_1".into(),
        name: "fs.read".into(),
        input: json!({"path": "a.rs"}),
    });
    let serialized = message_to_anthropic(&msg);
    assert_eq!(serialized["content"][0]["type"], "thinking");
    assert_eq!(serialized["content"][0]["signature"], "sig_123");
    assert_eq!(serialized["content"][2]["type"], "tool_use");
}

#[test]
fn parse_thinking_delta_missing_thinking_skipped() {
    let ev = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "thinking_delta"}
    });
    assert!(parse_event(&ev).is_empty());
}

#[test]
fn parse_message_delta_empty_stop_reason_skipped() {
    let ev = json!({
        "type": "message_delta",
        "delta": {"stop_reason": ""},
        "usage": {"output_tokens": 3}
    });
    let deltas = parse_event(&ev);
    assert_eq!(deltas.len(), 1);
    assert!(matches!(&deltas[0], Delta::Usage(_)));
}

#[test]
fn parse_unknown_event_type_skipped() {
    let ev = json!({"type": "some_unknown_type", "data": "irrelevant"});
    assert!(parse_event(&ev).is_empty());
}

#[test]
fn parse_event_missing_type_skipped() {
    let ev = json!({"data": "irrelevant"});
    assert!(parse_event(&ev).is_empty());
}

#[test]
fn content_to_blocks_empty_returns_default_text() {
    let blocks = content_to_blocks(&[]);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[0]["text"], "");
}

#[test]
fn content_to_blocks_text_and_image() {
    let blocks = content_to_blocks(&[
        ContentBlock::Text {
            text: "hello".into(),
        },
        ContentBlock::Image {
            mime: "image/png".into(),
            data: "base64data".into(),
        },
    ]);
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[0]["text"], "hello");
    assert_eq!(blocks[1]["type"], "image");
    assert_eq!(blocks[1]["source"]["media_type"], "image/png");
    assert_eq!(blocks[1]["source"]["data"], "base64data");
}

#[test]
fn content_to_blocks_ignores_tool_use_and_fills_default() {
    let blocks = content_to_blocks(&[ContentBlock::ToolUse(minicoding_core::model::ToolCall {
        id: "call_1".into(),
        name: "noop".into(),
        input: json!({}),
    })]);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0]["type"], "text");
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
fn approx_tokenizer_count_messages_includes_overhead() {
    let tok = ApproxTokenizer;
    let n = tok.count_messages(&[Message::user_text("abcdefgh")]);
    assert_eq!(n, 6);
}

#[test]
fn approx_tokenizer_cjk_weighting() {
    let tok = ApproxTokenizer;
    assert_eq!(tok.count("你好世界"), 4);
    assert_eq!(tok.count("你好abcdefgh"), 4);
    let n = tok.count_messages(&[Message::user_text("你好世界")]);
    assert_eq!(n, 4 + 4);
}

#[test]
fn approx_tokenizer_json_escaped_unicode_weighted_by_decoded_char() {
    let tok = ApproxTokenizer;
    assert_eq!(tok.count(r"\u4f60\u597d"), 2, "转义 CJK 应按解码后逐字计");
    assert_eq!(tok.count(r"\u4f60\u597d abcdef"), 2 + 2);
    assert_eq!(tok.count(r"\u0041"), 1);
}

#[test]
fn approx_tokenizer_non_bmp_emoji_conservative_weighting() {
    let tok = ApproxTokenizer;
    assert_eq!(tok.count("😀😀😀😀😀"), 20);
    assert_eq!(tok.count("😀😀😀😀 abcdefgh"), 19);
}

#[test]
fn provider_id_and_capabilities() {
    let provider =
        AnthropicProvider::new("https://api.anthropic.com", "sk-test", "claude-3-5-sonnet")
            .expect("构造 provider");
    assert_eq!(provider.id(), PROVIDER_ID);
    let caps = provider.capabilities();
    assert!(caps.supports_tool_call);
    assert!(caps.supports_streaming);
    assert!(caps.supports_vision);
    assert!(!caps.supports_json_mode);
}

#[tokio::test]
async fn count_tokens_delegates_to_tokenizer() {
    let provider =
        AnthropicProvider::new("https://api.anthropic.com", "sk-test", "claude-3-5-sonnet")
            .expect("构造 provider");
    let n = provider
        .count_tokens(&[Message::user_text("hello world")])
        .await;
    assert!(n > 0, "count_tokens 应返回正数: {n}");
}

#[test]
fn debug_does_not_leak_api_key() {
    let provider = AnthropicProvider::new(
        "https://api.anthropic.com",
        "sk-secret-12345",
        "claude-3-5-sonnet",
    )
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
