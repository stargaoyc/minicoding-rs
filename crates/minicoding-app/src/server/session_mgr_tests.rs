#![allow(clippy::pedantic)]
use super::*;
use crate::server::test_support::{ENV_LOCK, EnvGuard};
use camino::Utf8PathBuf;
use minicoding_core::sandbox::SandboxPolicy;

fn test_params() -> ServerRuntimeParams {
    ServerRuntimeParams {
        provider_kind: "openai".to_string(),
        provider_name: None,
        api_base: "https://api.example.invalid/v1".to_string(),
        api_key: "sk-test".to_string(),
        model: "gpt-4o".to_string(),
        workdir: Utf8PathBuf::from("."),
        system: None,
        permission_mode: minicoding_core::policy::PermissionMode::Default,
        sandbox_policy: SandboxPolicy::WorkspaceWrite {
            workdir: Utf8PathBuf::from("."),
            writable: Vec::new(),
        },
        timeout_sec: 120,
        max_retries: 3,
        small_model: None,
        turn_timeout_sec: 600,
        compress: true,
    }
}

#[tokio::test]
async fn resolve_nonexistent_permission_errors() {
    let _g = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("创建临时目录");
    let dir_str = dir
        .path()
        .to_str()
        .expect("tempdir 路径应为 UTF-8")
        .to_string();
    let _guard = EnvGuard::set(&dir_str);
    // 即使存在历史 sessions 目录，缺失会话也必须返回 NotFound 而非 BuildFailed
    std::fs::create_dir_all(dir.path().join("sessions")).expect("mkdir sessions");

    let mgr = SessionManager::new(test_params(), Duration::from_secs(5));
    let result = mgr
        .resolve_permission("nonexistent", "perm-1", Decision::Allow)
        .await;
    assert!(
        matches!(result, Err(SessionManagerError::NotFound(_))),
        "expected NotFound, got {result:?}"
    );
}

#[tokio::test]
async fn get_nonexistent_session_returns_none() {
    let _g = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("创建临时目录");
    let dir_str = dir
        .path()
        .to_str()
        .expect("tempdir 路径应为 UTF-8")
        .to_string();
    let _guard = EnvGuard::set(&dir_str);

    let mgr = SessionManager::new(test_params(), Duration::from_secs(5));
    let result = mgr.get("nonexistent");
    assert!(result.is_none());
}

#[tokio::test]
async fn list_sessions_returns_empty() {
    let _g = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("创建临时目录");
    let dir_str = dir
        .path()
        .to_str()
        .expect("tempdir 路径应为 UTF-8")
        .to_string();
    let _guard = EnvGuard::set(&dir_str);
    let mgr = SessionManager::new(test_params(), Duration::from_secs(5));
    let list = mgr.list_sessions();
    assert!(list.is_empty(), "expected empty: list");
}

async fn seed_disk_session(home_dir: &Utf8PathBuf, id: &str, texts: &[&str]) {
    let bundle =
        StorageBundle::open_sqlite(&home_dir.join("state.db")).expect("open sqlite state.db");
    let storage = bundle.storage();
    let sid = id.to_string();
    for t in texts {
        storage
            .append(&sid, &Message::user_text(*t))
            .await
            .expect("append sqlite msg");
    }
}

#[tokio::test]
async fn list_sessions_merges_disk_history() {
    let _g = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("创建临时目录");
    let dir_str = dir
        .path()
        .to_str()
        .expect("tempdir 路径应为 UTF-8")
        .to_string();
    let _guard = EnvGuard::set(&dir_str);

    let disk_id = "01DISKLIST".to_string();
    seed_disk_session(&Utf8PathBuf::from(&dir_str), &disk_id, &["创建计算器项目"]).await;

    let mgr = SessionManager::new(test_params(), Duration::from_secs(5));
    let list = mgr.list_sessions();
    let meta = list
        .iter()
        .find(|m| m.id == disk_id)
        .expect("磁盘会话应被列出");
    assert_eq!(meta.message_count, 1);
    assert_eq!(meta.summary.as_deref(), Some("创建计算器项目"));
    assert!(meta.tasks.is_empty());
}

#[tokio::test]
async fn unmigrated_legacy_jsonl_is_ignored_in_hot_path() {
    let _g = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("创建临时目录");
    let dir_str = dir
        .path()
        .to_str()
        .expect("tempdir 路径应为 UTF-8")
        .to_string();
    let _guard = EnvGuard::set(&dir_str);

    let legacy_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&legacy_dir).expect("mkdir sessions");
    let msg_line = serde_json::to_string(&Message::user_text("old jsonl")).expect("serialize");
    std::fs::write(legacy_dir.join("01LEGACY.jsonl"), format!("{msg_line}\n")).expect("write");

    let mgr = SessionManager::new(test_params(), Duration::from_secs(5));
    assert!(
        mgr.list_sessions().is_empty(),
        "未迁移的历史 JSONL 目录不得在热路径自动穿透加载"
    );
    assert!(matches!(
        mgr.get_or_load("01LEGACY").await,
        Err(SessionManagerError::NotFound(_))
    ));
}

#[tokio::test]
async fn get_or_load_restores_disk_session() {
    let _g = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("创建临时目录");
    let dir_str = dir
        .path()
        .to_str()
        .expect("tempdir 路径应为 UTF-8")
        .to_string();
    let _guard = EnvGuard::set(&dir_str);

    let disk_id = "01DISKRESTORE".to_string();
    seed_disk_session(
        &Utf8PathBuf::from(&dir_str),
        &disk_id,
        &["第一条消息", "第二条消息"],
    )
    .await;

    let mgr = SessionManager::new(test_params(), Duration::from_secs(5));
    let session = mgr.get_or_load(&disk_id).await.expect("应恢复成功");
    assert_eq!(session.session_id(), &disk_id);
    let messages = mgr.get_messages(&disk_id).await.expect("消息应可读");
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].text(), "第一条消息");
    // P0 回归锁：恢复后的 Runtime ContextManager 必须已回填历史消息（防重启/驱逐后 LLM 失忆与 ACP session/load 空回放）
    let ctx_snap = session.runtime.context().snapshot().await;
    assert_eq!(
        ctx_snap.messages.len(),
        2,
        "restore_session 必须调用 restore_history 回填 ContextManager"
    );
    assert_eq!(ctx_snap.messages[0].text(), "第一条消息");
    assert_eq!(ctx_snap.messages[1].text(), "第二条消息");
    let list = mgr.list_sessions();
    let meta = list
        .iter()
        .find(|m| m.id == disk_id)
        .expect("恢复后仍应列出");
    assert_eq!(meta.message_count, 2);
}

#[tokio::test]
async fn get_or_load_restores_permission_mode_from_snapshot() {
    use minicoding_core::storage::{SessionSnapshot, SessionState};

    let _g = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("创建临时目录");
    let dir_str = dir
        .path()
        .to_str()
        .expect("tempdir 路径应为 UTF-8")
        .to_string();
    let _guard = EnvGuard::set(&dir_str);

    let disk_id = "01SNAPMODE".to_string();
    let home = Utf8PathBuf::from(&dir_str);
    seed_disk_session(&home, &disk_id, &["快照前消息"]).await;
    let state = SessionState {
        id: disk_id.clone(),
        created_at: time::OffsetDateTime::UNIX_EPOCH,
        workdir: ".".to_string(),
        config_hash: 0,
        messages: vec![Message::user_text("快照内消息")],
        permission_mode: Some("plan".to_string()),
        sandbox_preset: Some("workspace-write".to_string()),
        compacted_through_message_id: Some("msg-before-compact".to_string()),
    };
    let snap = SessionSnapshot::new(1, state);
    let bundle = StorageBundle::open_sqlite(&home.join("state.db")).expect("open sqlite");
    bundle
        .snapshot_store()
        .save(snap)
        .await
        .expect("预写快照应成功");

    assert_eq!(test_params().permission_mode, PermissionMode::Default);
    let mgr = SessionManager::new(test_params(), Duration::from_secs(5));
    let session = mgr.get_or_load(&disk_id).await.expect("应恢复成功");
    let restored = session.runtime.plan_controller().snapshot().await;
    assert_eq!(
        restored.mode,
        PermissionMode::Plan,
        "恢复后权限模式应来自快照而非 server 默认"
    );
    // 快照内消息同样已回填至 ContextManager，压缩分割线锚点跨重启保留
    let ctx_snap = session.runtime.context().snapshot().await;
    assert_eq!(ctx_snap.messages.len(), 1);
    assert_eq!(ctx_snap.messages[0].text(), "快照内消息");
    assert_eq!(
        session.runtime.compacted_through_message_id().as_deref(),
        Some("msg-before-compact")
    );
}

#[tokio::test]
async fn get_or_load_snapshot_plus_events_no_duplication_and_tracks_latest_mode() {
    use minicoding_core::storage::{EventRecord, PersistedEvent, SessionSnapshot, SessionState};

    let _g = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("创建临时目录");
    let dir_str = dir
        .path()
        .to_str()
        .expect("tempdir 路径应为 UTF-8")
        .to_string();
    let _guard = EnvGuard::set(&dir_str);

    let disk_id = "01SNAPPOSTMODE".to_string();
    let mgr = SessionManager::new(test_params(), Duration::from_secs(5));
    let bundle = mgr.disk.as_ref().expect("disk store").bundle.clone();

    // 写入 seq 1..=3 历史事件 + seq=3 快照 + seq=4 新消息 + seq=5 权限模式变更
    let m1 = Message::user_text("msg-1");
    let m2 = Message::assistant_text("msg-2");
    let m3 = Message::user_text("msg-3-post-snap");
    for rec in [
        EventRecord::new(
            1,
            disk_id.clone(),
            PersistedEvent::SessionCreated {
                id: disk_id.clone(),
                workdir: ".".to_string(),
                config_hash: 0,
                created_at: time::OffsetDateTime::UNIX_EPOCH,
            },
        ),
        EventRecord::new(
            2,
            disk_id.clone(),
            PersistedEvent::MessageAppended {
                message: m1.clone(),
            },
        ),
        EventRecord::new(
            3,
            disk_id.clone(),
            PersistedEvent::MessageAppended {
                message: m2.clone(),
            },
        ),
        EventRecord::new(
            4,
            disk_id.clone(),
            PersistedEvent::MessageAppended {
                message: m3.clone(),
            },
        ),
        EventRecord::new(
            5,
            disk_id.clone(),
            PersistedEvent::PermissionModeChanged {
                from: PermissionMode::Plan,
                to: PermissionMode::Auto,
            },
        ),
    ] {
        bundle
            .event_store()
            .append(&disk_id, rec)
            .await
            .expect("append event");
    }
    let snap = SessionSnapshot::new(
        3,
        SessionState {
            id: disk_id.clone(),
            created_at: time::OffsetDateTime::UNIX_EPOCH,
            workdir: ".".to_string(),
            config_hash: 0,
            messages: vec![m1, m2],
            permission_mode: Some("plan".to_string()),
            sandbox_preset: Some("workspace-write".to_string()),
            compacted_through_message_id: None,
        },
    );
    bundle
        .snapshot_store()
        .save(snap)
        .await
        .expect("save snapshot");

    let session = mgr.get_or_load(&disk_id).await.expect("应恢复成功");
    let ctx_snap = session.runtime.context().snapshot().await;
    assert_eq!(
        ctx_snap.messages.len(),
        3,
        "快照内消息不得与历史事件重复叠加"
    );
    assert_eq!(ctx_snap.messages[0].text(), "msg-1");
    assert_eq!(ctx_snap.messages[1].text(), "msg-2");
    assert_eq!(ctx_snap.messages[2].text(), "msg-3-post-snap");
    let mode = session.runtime.plan_controller().snapshot().await.mode;
    assert_eq!(
        mode,
        PermissionMode::Auto,
        "快照之后的 PermissionModeChanged 必须覆盖快照旧模式"
    );
}

#[tokio::test]
async fn get_or_load_missing_returns_notfound() {
    let _g = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("创建临时目录");
    let dir_str = dir
        .path()
        .to_str()
        .expect("tempdir 路径应为 UTF-8")
        .to_string();
    let _guard = EnvGuard::set(&dir_str);

    let mgr = SessionManager::new(test_params(), Duration::from_secs(5));
    let result = mgr.get_or_load("01MISSING").await;
    assert!(matches!(result, Err(SessionManagerError::NotFound(_))));
}

#[tokio::test]
async fn delete_marks_session_closed() {
    let _g = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().expect("创建临时目录");
    let dir_str = dir
        .path()
        .to_str()
        .expect("tempdir 路径应为 UTF-8")
        .to_string();
    let _guard = EnvGuard::set(&dir_str);

    let mgr = SessionManager::new(test_params(), Duration::from_secs(5));
    let session = mgr.create_session(None).expect("创建会话应成功");
    let sid = session.session_id().clone();
    let arc = mgr.get(&sid).expect("已创建的会话应在内存表");
    assert!(
        !arc.closed.load(std::sync::atomic::Ordering::SeqCst),
        "创建后未删除，closed 应为 false"
    );
    assert!(mgr.delete(&sid), "delete 应移除会话");
    assert!(
        arc.closed.load(std::sync::atomic::Ordering::SeqCst),
        "delete 后 closed 应置位"
    );
    let weak = Arc::downgrade(&arc);
    drop(arc);
    drop(session);
    tokio::task::yield_now().await;
    assert!(
        weak.upgrade().is_none(),
        "delete 后后台任务应退出并释放 ServerSession Arc"
    );
}
