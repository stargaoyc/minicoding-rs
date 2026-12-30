#![allow(clippy::pedantic)]

use super::*;
use crate::model::{SideEffect, ToolCall};
use crate::tool::{ToolContext, ToolPipeline};
use std::sync::Arc;

#[tokio::test]
async fn spills_large_text_output_to_private_file_and_returns_preview() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf8");
    let mw = ToolOutputSpillMiddleware::new(1024, 300).with_base_dir(base.clone());
    let pipe = ToolPipeline::new().with_middleware(Arc::new(mw));

    let big_body = format!(
        "HEADER_LINE\n{}\nFOOTER_DIAGNOSTIC",
        "middle log line\n".repeat(200)
    );
    let call = ToolCall {
        id: "call_01".into(),
        name: "shell.run".into(),
        input: serde_json::json!({"command": "cargo test"}),
    };
    let ctx = ToolContext::new(base.clone(), "sess_abc".into());
    let big_clone = big_body.clone();
    let res = pipe
        .execute_with(
            ToolCallRequest::new(call, ctx, SideEffect::Command),
            move |_| Box::pin(async move { Ok(ToolResult::ok_text(big_clone)) }),
        )
        .await
        .expect("pipeline ok");

    assert!(res.metadata.truncated);
    let ToolContent::Text(ref out) = res.content else {
        panic!("expected text");
    };
    assert!(out.contains("HEADER_LINE"));
    assert!(out.contains("FOOTER_DIAGNOSTIC"));
    assert!(out.contains("[output spilled:"));
    assert!(out.contains("spill.read"));
    assert!(!out.contains("fs.read"));

    let spilled_file = base.join("sess_abc").join("call_01.log");
    assert!(spilled_file.exists());
    assert_eq!(std::fs::read_to_string(&spilled_file).unwrap(), big_body);
}

#[tokio::test]
async fn spill_read_paginates_and_isolates_sessions_and_traversal() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf8");
    let mw = ToolOutputSpillMiddleware::new(1024, 300).with_base_dir(base.clone());
    let pipe = ToolPipeline::new().with_middleware(Arc::new(mw));

    let big_body = (1..=120)
        .map(|i| format!("line-{i:03} payload content padding"))
        .collect::<Vec<_>>()
        .join("\n");
    let call = ToolCall {
        id: "call_page".into(),
        name: "shell.run".into(),
        input: json!({}),
    };
    let ctx = ToolContext::new(base.clone(), "sess_owner".into());
    let _ = pipe
        .execute_with(
            ToolCallRequest::new(call, ctx.clone(), SideEffect::Command),
            move |_| Box::pin(async move { Ok(ToolResult::ok_text(big_body)) }),
        )
        .await
        .expect("spill ok");

    let reader = SpillRead::new().with_base_dir(base.clone());
    let page = reader
        .execute(
            json!({"call_id": "call_page", "offset": 50, "limit": 5}),
            &ctx,
        )
        .await
        .expect("spill.read ok");
    let ToolContent::Text(ref page_text) = page.content else {
        panic!("expected text");
    };
    assert!(page_text.contains("L50: line-050"));
    assert!(page_text.contains("L54: line-054"));
    assert!(!page_text.contains("L55:"));
    assert!(page_text.contains("lines 50-54 of 120"));

    // Cross-session read must fail with NotFound
    let other_ctx = ToolContext::new(base.clone(), "sess_other".into());
    let cross = reader
        .execute(json!({"call_id": "call_page"}), &other_ctx)
        .await;
    assert!(matches!(cross, Err(ToolError::NotFound(_))));

    // Traversal attempt in call_id is sanitized and cannot escape session dir
    let trav = reader
        .execute(json!({"call_id": "../sess_owner/call_page"}), &other_ctx)
        .await;
    assert!(matches!(trav, Err(ToolError::NotFound(_))));
}

#[tokio::test]
async fn skips_fs_read_and_small_outputs() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf8");
    let mw = ToolOutputSpillMiddleware::new(1024, 300).with_base_dir(base.clone());
    let pipe = ToolPipeline::new().with_middleware(Arc::new(mw));

    let big_body = "x".repeat(2048);
    let call = ToolCall {
        id: "call_read".into(),
        name: "fs.read".into(),
        input: serde_json::json!({}),
    };
    let ctx = ToolContext::new(base.clone(), "sess_abc".into());
    let big_clone = big_body.clone();
    let res = pipe
        .execute_with(
            ToolCallRequest::new(call, ctx, SideEffect::None),
            move |_| Box::pin(async move { Ok(ToolResult::ok_text(big_clone)) }),
        )
        .await
        .expect("pipeline ok");

    assert!(!res.metadata.truncated);
    assert!(matches!(res.content, ToolContent::Text(t) if t == big_body));
}

#[tokio::test]
async fn compacts_verbose_passing_test_output_and_keeps_failures_verbose() {
    use std::fmt::Write as _;
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf8");
    let mw = ToolOutputSpillMiddleware::new(64 * 1024, 300).with_base_dir(base.clone());
    let pipe = ToolPipeline::new().with_middleware(Arc::new(mw));

    let mut pass_log = String::from("running 40 tests\n");
    for i in 0..40 {
        let _ = writeln!(pass_log, "test suite::case_{i} ... ok");
    }
    pass_log.push_str("\ntest result: ok. 40 passed; 0 failed; 0 ignored\n");

    let call = ToolCall {
        id: "call_test_ok".into(),
        name: "shell.run".into(),
        input: json!({"command": "cargo test"}),
    };
    let ctx = ToolContext::new(base.clone(), "sess_test".into());
    let pass_clone = pass_log.clone();
    let res = pipe
        .execute_with(
            ToolCallRequest::new(call, ctx, SideEffect::Command),
            move |_| Box::pin(async move { Ok(ToolResult::ok_text(pass_clone)) }),
        )
        .await
        .expect("pipeline ok");
    assert!(res.metadata.truncated);
    let ToolContent::Text(txt) = res.content else {
        panic!("expected text");
    };
    assert!(txt.contains("test result: ok. 40 passed"));
    assert!(txt.contains("omitted 40 individual passing test lines"));
    assert!(!txt.contains("suite::case_15"));

    // Failure output must NEVER be compacted by silent-success path
    let fail_log = format!("{pass_log}test suite::bad ... FAILED\n");
    let call2 = ToolCall {
        id: "call_test_fail".into(),
        name: "shell.run".into(),
        input: json!({"command": "cargo test"}),
    };
    let ctx2 = ToolContext::new(base, "sess_test".into());
    let fail_clone = fail_log.clone();
    let res2 = pipe
        .execute_with(
            ToolCallRequest::new(call2, ctx2, SideEffect::Command),
            move |_| Box::pin(async move { Ok(ToolResult::err_text(fail_clone)) }),
        )
        .await
        .expect("pipeline ok");
    assert!(!res2.metadata.truncated);
    assert!(matches!(res2.content, ToolContent::Text(t) if t.contains("suite::bad ... FAILED")));

    // Non-zero exit code prefix from shell.run (`is_error == false`) must NEVER be compacted
    let nonzero_log = format!("[exit code: 1]\n{pass_log}");
    assert!(try_compact_passing_test_output(&nonzero_log).is_none());
}

#[tokio::test]
async fn spill_read_emits_bounded_prefix_for_single_oversized_line() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf8");
    let mw = ToolOutputSpillMiddleware::new(1024, 300).with_base_dir(base.clone());
    let pipe = ToolPipeline::new().with_middleware(Arc::new(mw));

    let single_huge_line = format!("{{\"head\":\"ok\",\"pad\":\"{}\"}}", "x".repeat(4096));
    let call = ToolCall {
        id: "call_huge_line".into(),
        name: "shell.run".into(),
        input: json!({}),
    };
    let mut ctx = ToolContext::new(base.clone(), "sess_huge".into());
    ctx.max_output_bytes = 256;
    ctx.max_read_bytes = 256;
    let body_clone = single_huge_line.clone();
    let _ = pipe
        .execute_with(
            ToolCallRequest::new(call, ctx.clone(), SideEffect::Command),
            move |_| Box::pin(async move { Ok(ToolResult::ok_text(body_clone)) }),
        )
        .await
        .expect("spill ok");

    let reader = SpillRead::new().with_base_dir(base);
    let page = reader
        .execute(
            json!({"call_id": "call_huge_line", "offset": 1, "limit": 5}),
            &ctx,
        )
        .await
        .expect("spill.read ok");
    assert!(page.metadata.truncated);
    let ToolContent::Text(txt) = page.content else {
        panic!("expected text");
    };
    assert!(txt.contains("L1: {\"head\":\"ok\""), "{txt}");
    assert!(txt.contains("[line truncated]"), "{txt}");
    assert!(txt.contains("lines 1-1 of 1 (byte limit reached)"), "{txt}");
}

#[tokio::test]
async fn spill_write_rejects_non_dir_base_and_large_read_stops_early() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base_file = tmp.path().join("not_a_dir");
    std::fs::write(&base_file, "x").expect("write");
    let mw = ToolOutputSpillMiddleware::new(1024, 256)
        .with_base_dir(Utf8PathBuf::from_path_buf(base_file).expect("utf8"));
    assert!(
        mw.resolve_spill_path("sess1", "call1").is_err(),
        "write path must reject non-directory base"
    );

    let log_path = tmp.path().join("big.log");
    let mut body = String::new();
    for i in 1..=20 {
        body.push_str(&format!("line-{i}\n"));
    }
    std::fs::write(&log_path, &body).expect("write log");
    let file = tokio::fs::File::open(&log_path).await.expect("open");
    let res =
        read_spilled_page_streaming(file, "call_big", 1, 3, 4096, EXACT_LINE_COUNT_MAX_BYTES + 1)
            .await
            .expect("stream ok");
    let ToolContent::Text(txt) = res.content else {
        panic!("expected text");
    };
    assert!(txt.contains("L1: line-1") && txt.contains("L3: line-3"));
    assert!(!txt.contains("L4: line-4"));
    assert!(
        txt.contains("(large file:"),
        "large spill read must stop early without scanning to EOF: {txt}"
    );
}
