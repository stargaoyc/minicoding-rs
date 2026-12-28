#![allow(clippy::pedantic)]
use super::*;
use std::collections::HashMap;

fn test_workdir() -> String {
    std::env::temp_dir().to_string_lossy().into_owned()
}

fn test_env() -> HashMap<String, String> {
    minicoding_core::tool::sanitized_env()
}

#[tokio::test]
async fn store_spawn_and_output_basic() {
    let store = InMemoryBackgroundShellStore::new();
    let env = test_env();

    let shell_id = store
        .spawn(
            "echo hello".to_string(),
            test_workdir(),
            env,
            None,
            1024 * 1024,
        )
        .await
        .expect("spawn");

    // 等待命令完成。
    // 真实等待：store.spawn 启动真实子进程（echo hello），完成时刻由
    // OS 调度决定，虚拟时钟无法加速（start_paused 不适用）
    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

    let status = store.output(shell_id).await.expect("output");
    assert!(
        status.stdout.contains("hello"),
        "stdout should contain hello"
    );
    assert!(status.exited, "should be exited");
    assert_eq!(status.exit_code, Some(0));
}

#[tokio::test]
async fn store_output_nonexistent_returns_not_found() {
    let store = InMemoryBackgroundShellStore::new();
    let result = store.output("nonexistent".to_string()).await;
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(matches!(err, ToolError::NotFound(_)));
}

#[tokio::test]
async fn store_kill_nonexistent_returns_not_found() {
    let store = InMemoryBackgroundShellStore::new();
    let result = store.kill("nonexistent".to_string()).await;
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ToolError::NotFound(_)));
}

#[tokio::test]
async fn store_kill_stops_running_process() {
    let store = InMemoryBackgroundShellStore::new();
    let env = test_env();

    // 长驻进程：Unix 用 sleep 30，Windows 用 ping 环回等待
    let long_cmd = if cfg!(windows) {
        "ping -n 30 127.0.0.1 >nul".to_string()
    } else {
        "sleep 30".to_string()
    };
    let shell_id = store
        .spawn(long_cmd, test_workdir(), env, None, 1024 * 1024)
        .await
        .expect("spawn");
    // 真实等待：确认长驻子进程仍在运行（OS 进程，虚拟时钟不适用）
    tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
    assert!(
        !store.output(shell_id.clone()).await.expect("output").exited,
        "长驻进程应仍在运行"
    );

    store.kill(shell_id.clone()).await.expect("kill");

    // kill 后 wait task 应在轮询间隔内记录退出
    for _ in 0..30 {
        if store.output(shell_id.clone()).await.expect("output").exited {
            return;
        }
        // 真实等待：轮询 kill 在 OS 侧的生效（start_paused 不适用）
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }
    panic!("进程在 kill 后 3s 内仍未退出");
}

#[tokio::test]
async fn store_output_truncates_beyond_cap() {
    let store = InMemoryBackgroundShellStore::new();
    let env = test_env();

    // 输出远超极小 cap；缓冲应截断并带标记（进程本身正常退出）
    let flood_cmd = if cfg!(windows) {
        "for /L %i in (1,1,400) do @echo xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx".to_string()
    } else {
        "head -c 20000 /dev/zero | tr '\\0' 'x'".to_string()
    };
    let shell_id = store
        .spawn(flood_cmd, test_workdir(), env, None, 4096)
        .await
        .expect("spawn");
    // 真实等待：管道子进程写 >4KB 后退出由 OS 调度决定（start_paused 不适用）
    tokio::time::sleep(tokio::time::Duration::from_millis(800)).await;
    let status = store.output(shell_id).await.expect("output");
    assert!(status.stdout.contains("[output truncated"), "应有截断标记");
    assert!(status.stdout.len() < 20000, "缓冲不应无上限累积");
}

#[tokio::test]
async fn store_kill_exited_is_idempotent() {
    let store = InMemoryBackgroundShellStore::new();
    let env = test_env();

    let shell_id = store
        .spawn("exit 0".to_string(), test_workdir(), env, None, 1024 * 1024)
        .await
        .expect("spawn");

    // 等待命令完成。
    // 真实等待：子进程退出由 OS 调度决定（start_paused 不适用）
    tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;

    // kill 已退出的 shell 应成功（幂等）
    let result = store.kill(shell_id).await;
    assert!(result.is_ok(), "kill exited shell should be idempotent");
}

#[tokio::test]
async fn store_spawn_accumulates_stderr() {
    let store = InMemoryBackgroundShellStore::new();
    let env = test_env();

    let shell_id = store
        .spawn(
            "echo err >&2".to_string(),
            test_workdir(),
            env,
            None,
            1024 * 1024,
        )
        .await
        .expect("spawn");

    // 真实等待：stderr 写入与进程退出由 OS 调度决定（start_paused 不适用）
    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

    let status = store.output(shell_id).await.expect("output");
    assert!(status.stderr.contains("err"), "stderr should contain err");
}

#[tokio::test]
async fn tool_missing_command_returns_invalid_input() {
    let store: Arc<dyn BackgroundShellStore> = Arc::new(InMemoryBackgroundShellStore::new());
    let tool = ShellBackground::new(store);
    let ctx = minicoding_core::tool::ToolContext::new(test_workdir().into(), "test".to_string());
    let result = tool.execute(serde_json::json!({}), &ctx).await;
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ToolError::InvalidInput(_)));
}

#[tokio::test]
async fn tool_spawn_returns_shell_id() {
    let store: Arc<dyn BackgroundShellStore> = Arc::new(InMemoryBackgroundShellStore::new());
    let tool = ShellBackground::new(Arc::clone(&store));
    let ctx = minicoding_core::tool::ToolContext::new(test_workdir().into(), "test".to_string());
    let result = tool
        .execute(serde_json::json!({"command": "echo hi"}), &ctx)
        .await
        .expect("execute");
    assert!(!result.is_error);
    let minicoding_core::model::ToolContent::Text(text) = result.content else {
        panic!("expected text content");
    };
    assert!(text.contains("shell_id"), "should contain shell_id: {text}");
}

#[tokio::test]
async fn store_evicts_oldest_beyond_cap() {
    // 超过 MAX_TRACKED_SHELLS 后最旧条目被淘汰
    //（output 返回 NotFound），新条目仍可用。
    let store = InMemoryBackgroundShellStore::new();
    let env = test_env();
    let wd = test_workdir();

    let first_id = store
        .spawn(
            "exit 0".to_string(),
            wd.clone(),
            env.clone(),
            None,
            1024 * 1024,
        )
        .await
        .expect("first spawn");

    // 连续 spawn 超过上限：第 129 次插入必然触发淘汰（无论首个条目是否已
    // 记录退出码，min_by_key 的兜底分支都会选中全局最旧的 first_id）
    let mut last_id = String::new();
    for _ in 0..(MAX_TRACKED_SHELLS + 2) {
        last_id = store
            .spawn(
                "exit 0".to_string(),
                wd.clone(),
                env.clone(),
                None,
                1024 * 1024,
            )
            .await
            .expect("spawn");
    }

    assert!(
        store.output(first_id.clone()).await.is_err(),
        "最旧条目应被淘汰"
    );
    // 最新条目保留且正常完成（退出码由 wait task 100ms 轮询记录，需等待）
    for _ in 0..30 {
        if store
            .output(last_id.clone())
            .await
            .expect("最新条目应保留")
            .exited
        {
            return;
        }
        // 真实等待：轮询 wait task 对真实子进程的退出码记录（start_paused 不适用）
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }
    panic!("最新条目在 3s 内未完成");
}

#[test]
fn tool_side_effect_is_command() {
    let store: Arc<dyn BackgroundShellStore> = Arc::new(InMemoryBackgroundShellStore::new());
    let tool = ShellBackground::new(store);
    assert_eq!(tool.side_effect(), SideEffect::Command);
}

#[tokio::test]
async fn read_capped_to_buffer_preserves_multibyte_utf8_across_4kib_boundary() {
    // 4095 字节 ASCII + 3 字节中文 "中"（跨越 4096 字节 chunk 边界）
    let mut payload = vec![b'a'; 4095];
    payload.extend_from_slice("中文测试".as_bytes());
    let buf = Arc::new(Mutex::new(String::new()));
    read_capped_to_buffer(std::io::Cursor::new(payload), Arc::clone(&buf), 8192).await;
    let out = buf.lock().await.clone();
    assert!(
        !out.contains('\u{FFFD}'),
        "跨 4 KiB 边界的多字节 UTF-8 字符不得损坏为 U+FFFD"
    );
    assert!(out.ends_with("中文测试"));
}

#[test]
fn tool_schema_has_correct_name() {
    let store: Arc<dyn BackgroundShellStore> = Arc::new(InMemoryBackgroundShellStore::new());
    let tool = ShellBackground::new(store);
    assert_eq!(tool.name(), "shell.background");
}
