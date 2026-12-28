#![allow(clippy::pedantic)]
// 本模块全部测试均被 not(windows)/unix gate（占位符展开禁用 + sh 语法），
// Windows 上无任何测试编译——import 一并 gate 防 unused 警告。
#[cfg(not(windows))]
use super::*;
#[cfg(not(windows))]
use camino::Utf8PathBuf;
#[cfg(not(windows))]
use minicoding_core::hooks::HookEvent;
#[cfg(not(windows))]
use minicoding_core::model::ToolCall;
#[cfg(not(windows))]
use serde_json::json;

/// 仅被占位符展开纯函数测试使用（Windows 禁用占位符展开）。
#[cfg(not(windows))]
fn make_input_with_tool(tool_input: serde_json::Value) -> HookInput {
    let mut input = HookInput::new(
        HookEvent::PreToolUse,
        "test-session",
        1,
        Utf8PathBuf::from("."),
    );
    input.tool = Some(ToolCall {
        id: "call-1".to_string(),
        name: "fs.write".to_string(),
        input: tool_input,
    });
    input
}

// 占位符展开纯函数测试：仅非 Windows 编译（Windows 禁用占位符展开）。
#[cfg(not(windows))]
#[test]
fn shell_escape_plain() {
    assert_eq!(shell_escape("hello"), "'hello'");
}

#[cfg(not(windows))]
#[test]
fn shell_escape_with_single_quote() {
    // 含单引号：'...'\''...' 形式
    assert_eq!(shell_escape("a'b"), "'a'\\''b'");
}

#[cfg(not(windows))]
#[test]
fn shell_escape_empty() {
    assert_eq!(shell_escape(""), "''");
}

#[cfg(not(windows))]
#[test]
fn shell_escape_special_chars() {
    // $ ` ; & | 等特殊字符在单引号内无含义
    assert_eq!(shell_escape("$HOME;rm -rf /"), "'$HOME;rm -rf /'");
}

#[cfg(not(windows))]
#[test]
fn expand_placeholders_no_placeholders() {
    let input = make_input_with_tool(json!({"path": "/tmp/test.rs"}));
    let result = expand_placeholders("cargo fmt", &input);
    assert_eq!(result, "cargo fmt");
}

#[cfg(not(windows))]
#[test]
fn expand_placeholders_string_value() {
    let input = make_input_with_tool(json!({"path": "/tmp/test.rs"}));
    // 占位符 key 与 JSON key 大小写一致（这里都是小写 `path`）
    let result = expand_placeholders("prettier --write ${TOOL_INPUT_path}", &input);
    assert_eq!(result, "prettier --write '/tmp/test.rs'");
}

#[cfg(not(windows))]
#[test]
fn expand_placeholders_missing_key_replaced_with_empty() {
    let input = make_input_with_tool(json!({"path": "/tmp/test.rs"}));
    let result = expand_placeholders("cmd ${TOOL_INPUT_MISSING}", &input);
    assert_eq!(result, "cmd ''");
}

#[cfg(not(windows))]
#[test]
fn expand_placeholders_no_tool_input() {
    // 非工具事件（无 tool）→ 占位符替换为空
    let input = HookInput::new(HookEvent::SessionStart, "s", 1, Utf8PathBuf::from("."));
    let result = expand_placeholders("git status ${TOOL_INPUT_path}", &input);
    assert_eq!(result, "git status ''");
}

#[cfg(not(windows))]
#[test]
fn expand_placeholders_injection_attempt_escaped() {
    // 尝试注入：路径中含 ; rm -rf /，应被单引号包裹
    let input = make_input_with_tool(json!({"path": "foo; rm -rf /"}));
    let result = expand_placeholders("cat ${TOOL_INPUT_path}", &input);
    assert_eq!(result, "cat 'foo; rm -rf /'");
}

#[cfg(not(windows))]
#[test]
fn expand_placeholders_non_string_value() {
    // 非字符串值（数字/布尔）JSON 序列化后转义。
    // 注意：占位符外不要再加单引号，否则与转义的单引号叠加产生 `''42''`。
    let input = make_input_with_tool(json!({"line": 42, "flag": true}));
    let result = expand_placeholders("echo ${TOOL_INPUT_line}", &input);
    assert_eq!(result, "echo '42'");
}

#[cfg(not(windows))]
#[test]
fn expand_placeholders_unclosed_placeholder_preserved() {
    let input = make_input_with_tool(json!({"path": "/tmp"}));
    let result = expand_placeholders("cmd ${TOOL_INPUT_PATH", &input);
    assert_eq!(result, "cmd ${TOOL_INPUT_PATH");
}

// 以下测试使用 sh 语法（echo '...' / read / sed / ${VAR:-default} / true / exit N），
// Windows cmd /C 不支持，仅在 Unix 上运行。
#[cfg(unix)]
#[tokio::test]
async fn script_hook_echoes_continue_output() {
    // 简单脚本：echo 一行 JSON 到 stdout，退出码 0
    let hook = ScriptHook::new(
        "test-continue",
        HookMatcher::for_events(vec![HookEvent::PreToolUse]),
        r#"echo '{"decision":"continue"}'"#,
        Duration::from_secs(5),
    );
    let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("."));
    let output = hook.run(input).await.expect("hook should succeed");
    assert_eq!(
        output.decision,
        minicoding_core::hooks::HookDecision::Continue
    );
}

#[cfg(unix)]
#[tokio::test]
async fn script_hook_exit_two_is_deny() {
    // 退出码 2 → deny，reason 取 stderr
    let hook = ScriptHook::new(
        "test-deny",
        HookMatcher::for_events(vec![HookEvent::PreToolUse]),
        "echo 'blocked by policy' >&2; exit 2",
        Duration::from_secs(5),
    );
    let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("."));
    let output = hook.run(input).await.expect("exit 2 is Ok(Deny)");
    assert_eq!(output.decision, minicoding_core::hooks::HookDecision::Deny);
    assert_eq!(output.reason.as_deref(), Some("blocked by policy"));
}

#[cfg(unix)]
#[tokio::test]
async fn script_hook_exit_one_is_error() {
    // 退出码 1 → HookError::ExitCode
    let hook = ScriptHook::new(
        "test-error",
        HookMatcher::for_events(vec![HookEvent::PreToolUse]),
        "echo 'crashed' >&2; exit 1",
        Duration::from_secs(5),
    );
    let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("."));
    let result = hook.run(input).await;
    let err = result.expect_err("exit 1 should error");
    match err {
        HookError::ExitCode { name, code, stderr } => {
            assert_eq!(name, "test-error");
            assert_eq!(code, 1);
            assert_eq!(stderr.trim(), "crashed");
        }
        _ => panic!("expected ExitCode error, got {err:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn script_hook_empty_stdout_is_continue() {
    // 空输出 → Continue（默认）
    let hook = ScriptHook::new(
        "test-empty",
        HookMatcher::for_events(vec![HookEvent::PreToolUse]),
        "true",
        Duration::from_secs(5),
    );
    let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("."));
    let output = hook.run(input).await.expect("true should succeed");
    assert_eq!(
        output.decision,
        minicoding_core::hooks::HookDecision::Continue
    );
}

#[cfg(unix)]
#[tokio::test]
async fn script_hook_timeout() {
    // 超时：sleep 10s，timeout=100ms
    let hook = ScriptHook::new(
        "test-timeout",
        HookMatcher::for_events(vec![HookEvent::PreToolUse]),
        "sleep 10",
        Duration::from_millis(100),
    );
    let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("."));
    let result = hook.run(input).await;
    let err = result.expect_err("should timeout");
    assert!(matches!(err, HookError::Timeout { .. }));
}

#[cfg(unix)]
#[tokio::test]
async fn script_hook_reads_stdin_json() {
    // 脚本读 stdin JSON，提取 turn 字段 echo 到 stdout。
    // 用 shell 内置工具（read/sed）避免依赖 python3/jq。
    let hook = ScriptHook::new(
        "test-stdin",
        HookMatcher::for_events(vec![HookEvent::PreToolUse]),
        "read line; turn=$(echo \"$line\" | sed -n 's/.*\"turn\":\\([0-9]*\\).*/\\1/p'); echo \"{\\\"decision\\\":\\\"allow\\\",\\\"reason\\\":\\\"turn=$turn\\\"}\"",
        Duration::from_secs(5),
    );
    let input = HookInput::new(HookEvent::PreToolUse, "s", 42, Utf8PathBuf::from("."));
    let output = hook.run(input).await.expect("should succeed");
    assert_eq!(output.decision, minicoding_core::hooks::HookDecision::Allow);
    assert_eq!(output.reason.as_deref(), Some("turn=42"));
}

#[cfg(unix)]
#[tokio::test]
async fn script_hook_env_isolation() {
    // 验证 C-04：凭证不下传子进程
    // 设置一个伪凭证环境变量，脚本应读不到
    // 注：std::env::set_var 在 Rust 2024 是 unsafe
    unsafe {
        std::env::set_var("OPENAI_API_KEY", "sk-test-secret-do-not-leak");
    }
    let hook = ScriptHook::new(
        "test-env-iso",
        HookMatcher::for_events(vec![HookEvent::PreToolUse]),
        // 打印 OPENAI_API_KEY（应为空）
        r#"echo "{\"decision\":\"continue\",\"reason\":\"${OPENAI_API_KEY:-empty}\"}""#,
        Duration::from_secs(5),
    );
    let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("."));
    let output = hook.run(input).await.expect("should succeed");
    // 凭证不应出现在 stdout
    assert_eq!(
        output.decision,
        minicoding_core::hooks::HookDecision::Continue
    );
    // reason 应为 "empty"（env_clear 后 OPENAI_API_KEY 不存在）
    assert_eq!(output.reason.as_deref(), Some("empty"));
    // 清理
    unsafe {
        std::env::remove_var("OPENAI_API_KEY");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn script_hook_placeholder_expansion_with_real_command() {
    // 集成测试：占位符展开 + 命令执行。
    // 用 shell 变量中转：`var=${TOOL_INPUT_path}` 让单引号转义值被 shell 正确解析。
    let mut input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("."));
    input.tool = Some(ToolCall {
        id: "c1".to_string(),
        name: "fs.write".to_string(),
        input: json!({"path": "hello.txt"}),
    });
    let hook = ScriptHook::new(
        "test-expand",
        HookMatcher::for_events(vec![HookEvent::PreToolUse]),
        // 1) path=${TOOL_INPUT_path} → path='hello.txt'（shell 赋值去掉单引号）
        // 2) echo JSON，$path 展开为 hello.txt
        r#"path=${TOOL_INPUT_path}; echo "{\"decision\":\"continue\",\"reason\":\"got $path\"}""#,
        Duration::from_secs(5),
    );
    let output = hook.run(input).await.expect("should succeed");
    assert_eq!(
        output.decision,
        minicoding_core::hooks::HookDecision::Continue
    );
    assert_eq!(output.reason.as_deref(), Some("got hello.txt"));
}
