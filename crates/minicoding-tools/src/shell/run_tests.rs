#![allow(clippy::pedantic)]
use super::*;
#[cfg(unix)]
use minicoding_core::model::ToolContent;
use minicoding_core::model::{SideEffect, ToolError};
use minicoding_core::tool::Tool;
use tempfile::TempDir;

/// 创建临时 workdir 并返回 `(TempDir, 规范化后的 workdir 路径)`。
fn make_workdir() -> (TempDir, camino::Utf8PathBuf) {
    let tmp = TempDir::new().expect("create tempdir");
    let canon =
        camino::Utf8PathBuf::from_path_buf(tmp.path().canonicalize().expect("canonicalize"))
            .expect("utf-8 path");
    (tmp, canon)
}

/// 从 `ToolResult` 提取文本内容。
#[cfg(unix)]
fn text_of(result: &ToolResult) -> &str {
    match &result.content {
        ToolContent::Text(t) => t,
        _ => panic!("expected text content"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn run_echo_outputs_text() {
    let (_tmp, workdir) = make_workdir();
    let ctx = ToolContext::new(workdir, "test".to_string());
    let tool = ShellRun::new();
    let result = tool
        .execute(json!({"command": "echo hello"}), &ctx)
        .await
        .expect("run ok");
    assert!(!result.is_error);
    assert!(text_of(&result).contains("hello"));
}

#[cfg(unix)]
#[tokio::test]
async fn run_nonexistent_command_exits_nonzero() {
    let (_tmp, workdir) = make_workdir();
    let ctx = ToolContext::new(workdir, "test".to_string());
    let tool = ShellRun::new();
    let result = tool
        .execute(json!({"command": "this_cmd_does_not_exist_xyz123"}), &ctx)
        .await
        .expect("run returns ok with nonzero exit");
    assert!(result.is_error, "non-zero exit code must set is_error=true");
    assert!(text_of(&result).contains("[exit code:"));
}

#[cfg(unix)]
#[tokio::test]
async fn run_timeout_returns_timeout_error() {
    let (_tmp, workdir) = make_workdir();
    let ctx = ToolContext::new(workdir, "test".to_string());
    let tool = ShellRun::new();
    let err = tool
        .execute(json!({"command": "sleep 2", "timeout_ms": 100}), &ctx)
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::Timeout(_)));
}

#[cfg(unix)]
#[tokio::test]
async fn run_long_output_truncated() {
    let (_tmp, workdir) = make_workdir();
    let ctx = ToolContext::new(workdir, "test".to_string());
    let tool = ShellRun::new();
    let result = tool
        .execute(json!({"command": "seq 1 20000"}), &ctx)
        .await
        .expect("run ok");
    assert!(result.metadata.truncated, "output should be truncated");
    assert!(text_of(&result).contains("... [output truncated]"));
}

#[cfg(unix)]
#[tokio::test]
async fn timeout_clamped_to_context_limit() {
    let (_tmp, workdir) = make_workdir();
    let mut ctx = ToolContext::new(workdir, "test".to_string());
    ctx.timeout = std::time::Duration::from_millis(300);
    let tool = ShellRun::new();
    let started = std::time::Instant::now();
    let err = tool
        .execute(
            json!({"command": "sleep 5", "timeout_ms": 18446744073709551615u64}),
            &ctx,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, ToolError::Timeout(_)),
        "应返回 Timeout: {err:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "clamp 生效"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn timeout_zero_clamped_to_nonzero() {
    let (_tmp, workdir) = make_workdir();
    let mut ctx = ToolContext::new(workdir, "test".to_string());
    ctx.timeout = std::time::Duration::from_millis(500);
    let tool = ShellRun::new();
    let result = tool
        .execute(json!({"command": "echo ok", "timeout_ms": 0}), &ctx)
        .await;
    assert!(
        result.is_ok(),
        "timeout_ms=0 应被钳位而非立即超时: {result:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn background_orphans_killed_on_timeout() {
    let (_tmp, workdir) = make_workdir();
    let mut ctx = ToolContext::new(workdir.clone(), "test".to_string());
    ctx.timeout = std::time::Duration::from_millis(400);
    let tool = ShellRun::new();
    let err = tool
        .execute(json!({"command": "sleep 60 & sleep 30"}), &ctx)
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::Timeout(_)));
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg("ps -eo pid,cmd | grep 'sleep 60' | grep -v grep | wc -l")
        .output()
        .expect("ps");
    let count = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert_eq!(count, "0", "后台孤儿应被 killpg 清理，实际残留 {count}");
}

#[cfg(unix)]
#[tokio::test]
async fn output_capped_at_max_output_bytes() {
    let (_tmp, workdir) = make_workdir();
    let mut ctx = ToolContext::new(workdir, "test".to_string());
    ctx.max_output_bytes = 4096;
    let tool = ShellRun::new();
    let result = tool
        .execute(json!({"command": "seq 1 500000"}), &ctx)
        .await
        .expect("run ok");
    assert!(result.metadata.truncated);
    assert!(
        result.metadata.bytes < 8192,
        "保留字节数应在 cap 附近而非全量: {}",
        result.metadata.bytes
    );
}

#[cfg(unix)]
#[tokio::test]
async fn run_stderr_captured_in_output() {
    let (_tmp, workdir) = make_workdir();
    let ctx = ToolContext::new(workdir, "test".to_string());
    let tool = ShellRun::new();
    let result = tool
        .execute(json!({"command": "echo out_msg; echo err_msg >&2"}), &ctx)
        .await
        .expect("run ok");
    let text = text_of(&result);
    assert!(text.contains("out_msg"));
    assert!(text.contains("err_msg"));
    assert!(text.contains("--- stderr ---"));
}

#[cfg(unix)]
#[tokio::test]
async fn run_stderr_only_no_separator() {
    let (_tmp, workdir) = make_workdir();
    let ctx = ToolContext::new(workdir, "test".to_string());
    let tool = ShellRun::new();
    let result = tool
        .execute(json!({"command": "echo err_only >&2"}), &ctx)
        .await
        .expect("run ok");
    let text = text_of(&result);
    assert!(text.contains("err_only"));
    assert!(!text.contains("--- stderr ---"));
}

#[cfg(unix)]
#[tokio::test]
async fn run_exit_code_zero_no_prefix() {
    let (_tmp, workdir) = make_workdir();
    let ctx = ToolContext::new(workdir, "test".to_string());
    let tool = ShellRun::new();
    let result = tool
        .execute(json!({"command": "true"}), &ctx)
        .await
        .expect("run ok");
    assert!(!result.is_error);
    assert!(!text_of(&result).contains("[exit code:"));
}

#[tokio::test]
async fn run_missing_command_returns_invalid_input() {
    let (_tmp, workdir) = make_workdir();
    let ctx = ToolContext::new(workdir, "test".to_string());
    let tool = ShellRun::new();
    let err = tool.execute(json!({}), &ctx).await.unwrap_err();
    assert!(matches!(err, ToolError::InvalidInput(_)));
}

#[test]
fn run_side_effect_is_command() {
    let tool = ShellRun::new();
    assert_eq!(tool.side_effect(), SideEffect::Command);
    assert!(!tool.is_read_only());
}

#[test]
fn run_schema_name_correct() {
    let tool = ShellRun::new();
    assert_eq!(tool.name(), "shell.run");
    assert_eq!(tool.schema().name, "shell.run");
}

#[test]
fn truncate_chars_short_text_not_truncated() {
    let (result, truncated) = truncate_chars("hello".to_string(), 100);
    assert_eq!(result, "hello");
    assert!(!truncated);
}

#[test]
fn truncate_chars_exact_length_not_truncated() {
    let text = "hello".to_string();
    let (result, truncated) = truncate_chars(text.clone(), text.chars().count());
    assert_eq!(result, text);
    assert!(!truncated);
}

#[test]
fn truncate_chars_long_text_truncated_with_indicator() {
    let text = format!("{}{}{}", "H".repeat(20), "m".repeat(60), "T".repeat(20));
    let (result, truncated) = truncate_chars(text, 50);
    assert!(truncated);
    assert!(result.starts_with("HHHHHHHH"));
    assert!(result.contains("[output truncated]"));
    assert!(result.ends_with("TTTTTTTTTTTT"));
    assert!(result.chars().count() <= 50);
}

#[test]
fn truncate_chars_multibyte_at_char_boundary() {
    let text = "中".repeat(60);
    let (result, truncated) = truncate_chars(text, 50);
    assert!(truncated);
    assert!(result.contains("[output truncated]"));
    assert!(result.chars().count() <= 50);
}

#[test]
fn truncate_chars_empty_text_not_truncated() {
    let (result, truncated) = truncate_chars(String::new(), 10);
    assert_eq!(result, "");
    assert!(!truncated);
}

#[cfg(unix)]
#[tokio::test]
async fn shell_output_redacts_api_keys() {
    let (_tmp, workdir) = make_workdir();
    let ctx = ToolContext::new(workdir, "test".to_string());
    let tool = ShellRun::new();
    let result = tool
        .execute(json!({"command": "echo sk-test-key-12345"}), &ctx)
        .await
        .expect("run ok");
    let text = text_of(&result);
    assert!(text.contains("***"), "API key 应被脱敏: {text}");
    assert!(!text.contains("sk-test-key-12345"), "原始 key 不应出现");
}

#[test]
fn finalize_shell_output_sets_is_error_on_nonzero_and_signal() {
    let ok = finalize_shell_output(b"all passed\n", b"", 1024, Some(0));
    assert!(!ok.is_error);

    let fail = finalize_shell_output(b"1 failed\n", b"", 1024, Some(101));
    assert!(fail.is_error, "exit code 101 must set is_error=true");

    let sig = finalize_shell_output(b"", b"", 1024, None);
    assert!(sig.is_error, "terminated by signal must set is_error=true");
}

#[test]
fn unified_core_redact_masks_shell_secrets() {
    let out = minicoding_core::policy::redact("export API_KEY=sk-secret-value-xyz");
    assert!(!out.contains("sk-secret-value-xyz"), "{out}");
    assert!(out.contains("***"), "{out}");

    let ghp = minicoding_core::policy::redact("token ghp_abcdef123456789012 served 200 OK");
    assert!(!ghp.contains("ghp_abcdef123456789012"), "{ghp}");
    assert!(ghp.contains("served 200 OK"), "{ghp}");
}

#[cfg(unix)]
#[tokio::test]
async fn background_holding_pipe_does_not_hang() {
    let (_tmp, workdir) = make_workdir();
    let ctx = ToolContext::new(workdir, "test".to_string());
    let tool = ShellRun::new();
    let started = std::time::Instant::now();
    let result = tool
        .execute(json!({"command": "sleep 30 & echo done"}), &ctx)
        .await
        .expect("run ok");
    assert!(
        text_of(&result).contains("done"),
        "前台输出应已捕获: {}",
        text_of(&result)
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "后台持管不应阻塞工具返回，实际耗时 {:?}",
        started.elapsed()
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg("ps -eo pid,cmd | grep 'sleep 30' | grep -v grep | wc -l")
        .output()
        .expect("ps");
    let count = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert_eq!(count, "0", "后台持管进程应被清理，实际残留 {count}");
}
