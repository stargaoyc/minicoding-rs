#![allow(clippy::pedantic)]
use super::*;

#[tokio::test]
async fn shadow_git_captures_dedups_rewinds_and_redos_without_touching_user_git() {
    let shadow_tmp = tempfile::tempdir().expect("shadow tmp");
    let work_tmp = tempfile::tempdir().expect("work tmp");
    let shadow_root = Utf8PathBuf::from_path_buf(shadow_tmp.path().to_path_buf()).unwrap();
    let workdir = Utf8PathBuf::from_path_buf(work_tmp.path().to_path_buf()).unwrap();

    std::fs::write(workdir.join("main.rs"), "fn main() { println!(\"v1\"); }\n").unwrap();
    let store = ShadowGitCheckpointStore::with_root(shadow_root.clone());
    let sid = "sess_cp_1".to_string();

    let cp1 = store
        .capture(&sid, &workdir, 1, 2)
        .await
        .expect("capture 1")
        .expect("first checkpoint created");
    // Identical tree must deduplicate to None
    assert!(
        store
            .capture(&sid, &workdir, 2, 4)
            .await
            .expect("capture dedup")
            .is_none()
    );

    // Simulate shell.run mutating existing file AND creating a brand new file
    std::fs::write(workdir.join("main.rs"), "fn main() { println!(\"v2\"); }\n").unwrap();
    std::fs::create_dir_all(workdir.join("generated")).unwrap();
    std::fs::write(workdir.join("generated/orphan.rs"), "// newly created\n").unwrap();

    // Reload a brand-new store instance from disk to verify cross-restart persistence (--resume)
    let reopened = ShadowGitCheckpointStore::with_root(shadow_root.clone());
    let listed = reopened.list(&sid).await.expect("list after reopen");
    assert_eq!(listed.len(), 1);

    let report = reopened
        .rewind(&sid, &workdir, 1, RewindMode::Both)
        .await
        .expect("rewind ok");
    assert_eq!(report.tree_sha, cp1.tree_sha);
    assert!(report.redo_available);
    assert_eq!(
        std::fs::read_to_string(workdir.join("main.rs")).unwrap(),
        "fn main() { println!(\"v1\"); }\n"
    );
    assert!(
        !workdir.join("generated/orphan.rs").exists(),
        "files created after checkpoint must be removed on rewind"
    );
    assert!(
        !workdir.join(".git").exists(),
        "must never create .git inside user workdir"
    );

    // Redo restores v2 and the newly created file
    let redo = reopened.redo_rewind(&sid, &workdir).await.expect("redo ok");
    assert!(!redo.redo_available);
    assert_eq!(
        std::fs::read_to_string(workdir.join("main.rs")).unwrap(),
        "fn main() { println!(\"v2\"); }\n"
    );
    assert!(workdir.join("generated/orphan.rs").exists());
    let _ = redo.tree_sha;
}

#[tokio::test]
async fn shadow_git_diff_session_reports_edits_creates_and_redacts_secrets() {
    let shadow_tmp = tempfile::tempdir().expect("shadow tmp");
    let work_tmp = tempfile::tempdir().expect("work tmp");
    let shadow_root = Utf8PathBuf::from_path_buf(shadow_tmp.path().to_path_buf()).unwrap();
    let workdir = Utf8PathBuf::from_path_buf(work_tmp.path().to_path_buf()).unwrap();

    std::fs::write(workdir.join("lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
    let store = ShadowGitCheckpointStore::with_root(shadow_root.clone());
    let sid = "sess_diff_1".to_string();
    store
        .capture(&sid, &workdir, 1, 1)
        .await
        .expect("capture")
        .expect("initial checkpoint");

    // 无变更时 diff 为空
    assert!(store.diff_session(&sid, &workdir).await.unwrap().is_empty());

    // 模拟 shell.run 修改源码并创建含密钥的 .env
    std::fs::write(workdir.join("lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
    std::fs::write(
        workdir.join(".env"),
        "OPENAI_API_KEY=sk-secret-value-9876543210\n",
    )
    .unwrap();

    // 跨重启重开后仍可读出完整工作区差异，且 .env 经 C-04 脱敏
    let reopened = ShadowGitCheckpointStore::with_root(shadow_root);
    let diffs = reopened
        .diff_session(&sid, &workdir)
        .await
        .expect("diff ok");
    assert_eq!(diffs.len(), 1);
    assert!(diffs[0].op_id.starts_with("checkpoint:"));
    assert_eq!(diffs[0].files.len(), 2);

    let env_change = diffs[0]
        .files
        .iter()
        .find(|f| f.path().as_str() == ".env")
        .expect(".env change present");
    let env_text = String::from_utf8_lossy(env_change.after_content());
    assert!(
        !env_text.contains("sk-secret-value-9876543210"),
        "sensitive diff blob must be redacted: {env_text}"
    );
}

#[tokio::test]
async fn conversation_only_rewind_and_redo_keep_stacks_aligned_and_preserve_files() {
    let shadow_tmp = tempfile::tempdir().expect("shadow tmp");
    let work_tmp = tempfile::tempdir().expect("work tmp");
    let shadow_root = Utf8PathBuf::from_path_buf(shadow_tmp.path().to_path_buf()).unwrap();
    let workdir = Utf8PathBuf::from_path_buf(work_tmp.path().to_path_buf()).unwrap();

    std::fs::write(workdir.join("app.rs"), "v1\n").unwrap();
    let store = ShadowGitCheckpointStore::with_root(shadow_root);
    let sid = "sess_conv_only".to_string();
    store.capture(&sid, &workdir, 1, 2).await.unwrap();

    std::fs::write(workdir.join("app.rs"), "v2\n").unwrap();
    store.capture(&sid, &workdir, 2, 6).await.unwrap();

    let rew = store
        .rewind(&sid, &workdir, 1, RewindMode::ConversationOnly)
        .await
        .expect("conversation-only rewind ok");
    assert!(rew.redo_available);
    assert_eq!(
        std::fs::read_to_string(workdir.join("app.rs")).unwrap(),
        "v2\n"
    );

    let redo = store
        .redo_rewind(&sid, &workdir)
        .await
        .expect("conversation-only redo ok");
    assert_eq!(redo.mode, RewindMode::ConversationOnly);
    assert!(!redo.redo_available);
    assert_eq!(
        std::fs::read_to_string(workdir.join("app.rs")).unwrap(),
        "v2\n"
    );

    store.remove_session_index(&sid);
    assert!(store.list(&sid).await.unwrap().is_empty());
}
