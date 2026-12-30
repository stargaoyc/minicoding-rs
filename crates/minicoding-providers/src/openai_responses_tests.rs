#![allow(clippy::pedantic)]

use super::*;
use minicoding_core::model::{ToolCall, ToolSchema};
use minicoding_core::provider::GenerationParams;

#[test]
fn responses_body_maps_instructions_tools_and_function_items() {
    let provider = OpenAiResponsesProvider::new("https://api.openai.com/v1", "sk-test", "gpt-5")
        .expect("init");
    assert!(provider.supports_remote_compaction());

    let mut asst = Message::assistant_text("checking");
    asst.tool_calls.push(ToolCall {
        id: "call_1".into(),
        name: "fs.read".into(),
        input: json!({"path": "Cargo.toml"}),
    });
    let mut tool = Message::user_text("ok");
    tool.role = Role::Tool;
    tool.tool_call_id = Some("call_1".into());

    let req = ChatRequest {
        system: "be concise".into(),
        messages: vec![Message::user_text("hi"), asst, tool],
        tools: vec![ToolSchema {
            name: "fs.read".into(),
            description: "read".into(),
            input_schema: json!({"type": "object"}),
        }],
        params: GenerationParams {
            model: "gpt-5".into(),
            temperature: Some(0.7),
            top_p: None,
            max_output_tokens: Some(1024),
            stop: Vec::new(),
            seed: None,
            thinking_budget_tokens: None,
            cache_key: Some("sess-1".into()),
        },
    };
    let body = provider.build_request_body(&req);
    assert_eq!(body["instructions"], "be concise");
    assert_eq!(body["prompt_cache_key"], "sess-1");
    assert_eq!(body["truncation"], "auto");
    assert_eq!(body["tools"][0]["name"], "fs.read");
    assert!(body.get("temperature").is_none());
    let input = body["input"].as_array().expect("input array");
    assert!(input.iter().any(|i| i["type"] == "function_call"));
    assert!(input.iter().any(|i| i["type"] == "function_call_output"));
}

#[test]
fn responses_sse_parser_handles_text_reasoning_tool_and_usage() {
    let mut parser = ResponsesSseParser::default();

    let d1 = parser.parse(&json!({
        "type": "response.reasoning_summary_text.delta",
        "delta": "thinking..."
    }));
    assert!(matches!(&d1[0], Delta::Reasoning(t) if t == "thinking..."));

    let d2 = parser.parse(&json!({
        "type": "response.output_text.delta",
        "delta": "hello"
    }));
    assert!(matches!(&d2[0], Delta::Text(t) if t == "hello"));

    let d3 = parser.parse(&json!({
        "type": "response.output_item.added",
        "item": { "type": "function_call", "id": "fc_1", "call_id": "call_9", "name": "fs.read" }
    }));
    assert!(
        matches!(&d3[0], Delta::ToolCall(tc) if tc.index == 0 && tc.id.as_deref() == Some("call_9"))
    );

    let d4 = parser.parse(&json!({
        "type": "response.function_call_arguments.delta",
        "item_id": "fc_1",
        "delta": "{\"path\":\"a.rs\"}"
    }));
    assert!(
        matches!(&d4[0], Delta::ToolCall(tc) if tc.index == 0 && tc.args_chunk.as_deref() == Some("{\"path\":\"a.rs\"}"))
    );

    let d5 = parser.parse(&json!({
        "type": "response.completed",
        "response": {
            "usage": {
                "input_tokens": 100,
                "output_tokens": 25,
                "input_tokens_details": { "cached_tokens": 80 }
            }
        }
    }));
    assert!(matches!(&d5[0], Delta::Usage(u) if u.input_tokens == 100 && u.cache_read == Some(80)));
    assert!(matches!(&d5[1], Delta::Stop(StopReason::ToolUse)));

    let failed = parser.parse_fallible(&json!({
        "type": "response.failed",
        "response": {
            "error": { "code": "context_length_exceeded", "message": "context_length exceeded" }
        }
    }));
    assert!(matches!(
        failed.as_slice(),
        [Err(LlmError::ContextLength(_))]
    ));

    let rate_err = parser.parse_fallible(&json!({
        "type": "error",
        "error": { "code": "rate_limit_exceeded", "message": "too many requests" }
    }));
    assert!(matches!(
        rate_err.as_slice(),
        [Err(LlmError::RateLimited { .. })]
    ));
}

#[test]
fn responses_sse_parser_handles_refusal_content_filter_and_inline_args() {
    let mut p1 = ResponsesSseParser::default();
    assert!(
        p1.parse(&json!({ "type": "response.refusal.delta", "delta": "cannot comply" }))
            .is_empty()
    );
    let done = p1.parse(&json!({ "type": "response.refusal.done", "refusal": "cannot comply" }));
    assert!(matches!(
        done.as_slice(),
        [Delta::Stop(StopReason::Filtered { reason })] if reason == "cannot comply"
    ));
    // Completed after refusal must not emit a second conflicting Stop
    let after = p1.parse(&json!({ "type": "response.completed", "response": {} }));
    assert!(after.is_empty());

    let mut p2 = ResponsesSseParser::default();
    let filtered_incomplete = p2.parse(&json!({
        "type": "response.incomplete",
        "response": { "incomplete_details": { "reason": "content_filter" } }
    }));
    assert!(matches!(
        filtered_incomplete.as_slice(),
        [Delta::Stop(StopReason::Filtered { reason })] if reason == "content_filter"
    ));

    let mut p3 = ResponsesSseParser::default();
    let inline = p3.parse(&json!({
        "type": "response.output_item.added",
        "item": {
            "type": "function_call",
            "id": "fc_inline",
            "call_id": "call_inline",
            "name": "fs.read",
            "arguments": "{\"path\":\"README.md\"}"
        }
    }));
    assert!(matches!(
        inline.as_slice(),
        [Delta::ToolCall(tc)] if tc.args_chunk.as_deref() == Some("{\"path\":\"README.md\"}")
    ));

    assert!(matches!(
        map_status_error(400, "Prompt is too long for model".to_string(), None),
        LlmError::ContextLength(_)
    ));

    // Gateways that omit arguments.delta and only send function_call_arguments.done must still work
    let mut p4 = ResponsesSseParser::default();
    let _ = p4.parse(&json!({
        "type": "response.output_item.added",
        "item": { "type": "function_call", "id": "fc_done", "call_id": "call_done", "name": "fs.list", "arguments": "" }
    }));
    let from_done = p4.parse(&json!({
        "type": "response.function_call_arguments.done",
        "item_id": "fc_done",
        "arguments": "{\"path\":\".\"}"
    }));
    assert!(matches!(
        from_done.as_slice(),
        [Delta::ToolCall(tc)] if tc.args_chunk.as_deref() == Some("{\"path\":\".\"}")
    ));
    // Subsequent output_item.done must NOT duplicate already-emitted arguments
    let dup = p4.parse(&json!({
        "type": "response.output_item.done",
        "item": { "type": "function_call", "id": "fc_done", "arguments": "{\"path\":\".\"}" }
    }));
    assert!(dup.is_empty(), "must not duplicate arguments on item.done");
}

#[test]
fn responses_sse_parser_allocates_distinct_indices_when_item_added_missing() {
    let mut p_delta = ResponsesSseParser::default();
    let d1 = p_delta.parse(&json!({
        "type": "response.function_call_arguments.delta",
        "item_id": "fc_a",
        "delta": "{\"a\":1}"
    }));
    let d2 = p_delta.parse(&json!({
        "type": "response.function_call_arguments.delta",
        "item_id": "fc_b",
        "delta": "{\"b\":2}"
    }));
    let d1_more = p_delta.parse(&json!({
        "type": "response.function_call_arguments.delta",
        "item_id": "fc_a",
        "delta": " "
    }));
    assert!(matches!(d1.as_slice(), [Delta::ToolCall(tc)] if tc.index == 0));
    assert!(matches!(d2.as_slice(), [Delta::ToolCall(tc)] if tc.index == 1));
    assert!(matches!(d1_more.as_slice(), [Delta::ToolCall(tc)] if tc.index == 0));

    let mut p_done = ResponsesSseParser::default();
    let done1 = p_done.parse(&json!({
        "type": "response.output_item.done",
        "item": { "type": "function_call", "id": "fc_x", "call_id": "call_x", "name": "fs.read", "arguments": "{\"path\":\"a.rs\"}" }
    }));
    let done2 = p_done.parse(&json!({
        "type": "response.output_item.done",
        "item": { "type": "function_call", "id": "fc_y", "call_id": "call_y", "name": "fs.list", "arguments": "{\"path\":\".\"}" }
    }));
    assert!(
        matches!(done1.as_slice(), [Delta::ToolCall(tc)] if tc.index == 0 && tc.name.as_deref() == Some("fs.read"))
    );
    assert!(
        matches!(done2.as_slice(), [Delta::ToolCall(tc)] if tc.index == 1 && tc.name.as_deref() == Some("fs.list"))
    );

    // 网关省略 output_item.added，先推 arguments.delta 再推 output_item.done：
    // 必须补齐 call_id/name，同时不重复拼接 arguments；无参工具的 output_item.done 也不能丢失 name/call_id。
    let mut p_mixed = ResponsesSseParser::default();
    let delta_first = p_mixed.parse(&json!({
        "type": "response.function_call_arguments.delta",
        "item_id": "fc_m1",
        "delta": "{\"path\":\"lib.rs\"}"
    }));
    assert!(matches!(
        delta_first.as_slice(),
        [Delta::ToolCall(tc)] if tc.index == 0 && tc.name.is_none() && tc.args_chunk.as_deref() == Some("{\"path\":\"lib.rs\"}")
    ));
    let done_meta = p_mixed.parse(&json!({
        "type": "response.output_item.done",
        "item": { "type": "function_call", "id": "fc_m1", "call_id": "call_m1", "name": "fs.read", "arguments": "{\"path\":\"lib.rs\"}" }
    }));
    assert!(matches!(
        done_meta.as_slice(),
        [Delta::ToolCall(tc)] if tc.index == 0
            && tc.id.as_deref() == Some("call_m1")
            && tc.name.as_deref() == Some("fs.read")
            && tc.args_chunk.is_none()
    ));

    let empty_args_done = p_mixed.parse(&json!({
        "type": "response.output_item.done",
        "item": { "type": "function_call", "id": "fc_m2", "call_id": "call_m2", "name": "task.list", "arguments": "" }
    }));
    assert!(matches!(
        empty_args_done.as_slice(),
        [Delta::ToolCall(tc)] if tc.index == 1
            && tc.id.as_deref() == Some("call_m2")
            && tc.name.as_deref() == Some("task.list")
            && tc.args_chunk.is_none()
    ));
}
