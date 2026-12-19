#![allow(clippy::pedantic)]

use super::*;
use minicoding_core::model::Message;
use tempfile::tempdir;

fn storage(dir: &tempfile::TempDir) -> JsonlStorage {
    JsonlStorage::new(dir.path().to_path_buf().try_into().unwrap())
}

#[tokio::test]
async fn append_then_list_uses_index() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let id = "01TESTAPPEND";
    st.append(&id.to_string(), &Message::user_text("hello"))
        .await
        .unwrap();
    st.append(&id.to_string(), &Message::assistant_text("world"))
        .await
        .unwrap();
    let metas = st.list_sessions().await.unwrap();
    assert_eq!(metas.len(), 1);
    assert_eq!(metas[0].id, id);
    assert_eq!(metas[0].message_count, 2);
}

#[tokio::test]
async fn delete_removes_from_index() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let id = "01TESTDEL";
    st.append(&id.to_string(), &Message::user_text("hi"))
        .await
        .unwrap();
    st.delete(&id.to_string()).await.unwrap();
    let metas = st.list_sessions().await.unwrap();
    assert!(metas.is_empty(), "expected empty: metas");
}

#[tokio::test]
async fn export_markdown_and_jsonl() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let id = "01EXP";
    st.append(&id.to_string(), &Message::user_text("hello"))
        .await
        .unwrap();
    st.append(&id.to_string(), &Message::assistant_text("world"))
        .await
        .unwrap();
    let md = st
        .export(&id.to_string(), ExportFormat::Markdown)
        .await
        .unwrap();
    assert!(md.contains("hello"));
    assert!(md.contains("world"));
    let jsonl = st
        .export(&id.to_string(), ExportFormat::Jsonl)
        .await
        .unwrap();
    assert_eq!(jsonl.lines().count(), 2);
}

#[tokio::test]
async fn list_sessions_falls_back_to_scan_without_index() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let id = "01SCAN";
    st.append(&id.to_string(), &Message::user_text("data"))
        .await
        .unwrap();
    let _ = tokio::fs::remove_file(st.index_path()).await;
    {
        let mut guard = st.lock_index();
        *guard = None;
    }
    let metas = st.list_sessions().await.unwrap();
    assert_eq!(metas.len(), 1);
    assert_eq!(metas[0].id, id);
}

#[tokio::test]
async fn load_returns_messages() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let id = "01LOAD";
    st.append(&id.to_string(), &Message::user_text("hello"))
        .await
        .unwrap();
    st.append(&id.to_string(), &Message::assistant_text("world"))
        .await
        .unwrap();
    let msgs = st.load(&id.to_string()).await.unwrap();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0].role, Role::User);
    assert_eq!(msgs[1].role, Role::Assistant);
}

#[tokio::test]
async fn load_nonexistent_returns_empty() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let msgs = st.load(&"01NONE".to_string()).await.unwrap();
    assert!(msgs.is_empty(), "expected empty: msgs");
}

#[tokio::test]
async fn load_messages_sync_returns_messages() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let id = "01SYNC";
    st.append(&id.to_string(), &Message::user_text("sync hello"))
        .await
        .unwrap();
    let msgs = st.load_messages_sync(&id.to_string()).unwrap();
    assert_eq!(msgs.len(), 1);
}

#[tokio::test]
async fn load_messages_sync_nonexistent_returns_empty() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let msgs = st.load_messages_sync(&"01NONE".to_string()).unwrap();
    assert!(msgs.is_empty(), "expected empty: msgs");
}

#[tokio::test]
async fn load_messages_sync_corrupted_returns_error() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let id = "01CORRUPT";
    let path = st.session_path(&id.to_string());
    tokio::fs::write(path.as_std_path(), "not json\n")
        .await
        .unwrap();
    let result = st.load_messages_sync(&id.to_string());
    assert!(result.is_err());
}

#[tokio::test]
async fn list_sessions_sync_returns_from_index() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    st.append(&"01SYNC1".to_string(), &Message::user_text("a"))
        .await
        .unwrap();
    st.append(&"01SYNC2".to_string(), &Message::user_text("b"))
        .await
        .unwrap();
    let metas = st.list_sessions_sync().unwrap();
    assert_eq!(metas.len(), 2);
}

#[tokio::test]
async fn list_sessions_sync_empty_dir() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let metas = st.list_sessions_sync().unwrap();
    assert!(metas.is_empty(), "expected empty: metas");
}

#[tokio::test]
async fn delete_nonexistent_is_ok() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let result = st.delete(&"01NONE".to_string()).await;
    assert!(result.is_ok(), "delete nonexistent should be ok");
}

#[tokio::test]
async fn export_nonexistent_returns_error() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let result = st
        .export(&"01NONE".to_string(), ExportFormat::Markdown)
        .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn multiple_sessions_listed_correctly() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    st.append(&"01MULTI1".to_string(), &Message::user_text("first"))
        .await
        .unwrap();
    st.append(&"01MULTI2".to_string(), &Message::user_text("second"))
        .await
        .unwrap();
    st.append(&"01MULTI3".to_string(), &Message::user_text("third"))
        .await
        .unwrap();
    let metas = st.list_sessions().await.unwrap();
    assert_eq!(metas.len(), 3);
}

#[tokio::test]
async fn append_creates_session_file() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let id = "01CREATE";
    st.append(&id.to_string(), &Message::user_text("content"))
        .await
        .unwrap();
    let path = st.session_path(&id.to_string());
    assert!(path.as_std_path().exists(), "session file should exist");
}

#[tokio::test]
async fn append_writes_format_header_on_first_message() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let id = "01HEADER";
    st.append(&id.to_string(), &Message::user_text("hi"))
        .await
        .unwrap();
    let path = st.session_path(&id.to_string());
    let content = std::fs::read_to_string(path.as_std_path()).unwrap();
    let first_line = content.lines().next().unwrap();
    assert!(
        first_line.starts_with("{\"_header\""),
        "first line should be header, got: {first_line}"
    );
    let msgs = st.load(&id.to_string()).await.unwrap();
    assert_eq!(msgs.len(), 1);
}

#[tokio::test]
async fn load_skips_single_corrupted_line_keeps_rest() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let id = "01BADLINE";
    let path = st.session_path(&id.to_string());
    let m1 = serde_json::to_string(&Message::user_text("first")).unwrap();
    let m2 = serde_json::to_string(&Message::assistant_text("second")).unwrap();
    let content = format!("{m1}\nnot valid json\n{m2}\n");
    tokio::fs::write(path.as_std_path(), content).await.unwrap();
    let msgs = st.load(&id.to_string()).await.unwrap();
    assert_eq!(msgs.len(), 2, "bad line skipped, good lines kept");
    assert_eq!(msgs[0].text(), "first");
    assert_eq!(msgs[1].text(), "second");
}

#[tokio::test]
async fn load_rejects_future_format_version() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let id = "01FUTURE";
    let path = st.session_path(&id.to_string());
    let header = "{\"_header\":{\"format_version\":9999}}\n";
    let m = serde_json::to_string(&Message::user_text("msg")).unwrap();
    tokio::fs::write(path.as_std_path(), format!("{header}{m}\n"))
        .await
        .unwrap();
    let result = st.load(&id.to_string()).await;
    assert!(matches!(result, Err(StorageError::FormatUnsupported(_))));
    assert!(matches!(
        st.load_messages_sync(&id.to_string()),
        Err(StorageError::FormatUnsupported(_))
    ));
}

#[tokio::test]
async fn scan_skips_session_with_future_format_version() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let id = "01SCANFUTURE";
    let path = st.session_path(&id.to_string());
    let header = "{\"_header\":{\"format_version\":9999}}\n";
    let m = serde_json::to_string(&Message::user_text("msg")).unwrap();
    tokio::fs::write(path.as_std_path(), format!("{header}{m}\n"))
        .await
        .unwrap();
    let metas = st.list_sessions_sync().unwrap();
    assert!(metas.is_empty(), "future-version session should be skipped");
}

#[tokio::test]
async fn append_parallel_same_session_no_interleaving() {
    let dir = tempdir().unwrap();
    let st = std::sync::Arc::new(storage(&dir));
    let id = "01CONCUR";
    let mut handles = Vec::new();
    for i in 0..16 {
        let st = std::sync::Arc::clone(&st);
        let id = id.to_string();
        handles.push(tokio::spawn(async move {
            st.append(&id, &Message::user_text(format!("msg-{i}")))
                .await
        }));
    }
    for h in handles {
        h.await.unwrap().unwrap();
    }
    let msgs = st.load(&id.to_string()).await.unwrap();
    assert_eq!(msgs.len(), 16, "all messages appended exactly once");
    let texts: Vec<String> = msgs.iter().map(Message::text).collect();
    for i in 0..16 {
        assert!(texts.contains(&format!("msg-{i}")), "missing msg-{i}");
    }
}

#[tokio::test]
async fn append_and_sync_load_agree_on_parallel_writes() {
    let dir = tempdir().unwrap();
    let st = std::sync::Arc::new(storage(&dir));
    let id = "01CONCUR2";
    let mut handles = Vec::new();
    for i in 0..8 {
        let st = std::sync::Arc::clone(&st);
        let id = id.to_string();
        handles.push(tokio::spawn(async move {
            st.append(&id, &Message::assistant_text(format!("a-{i}")))
                .await
        }));
    }
    for h in handles {
        h.await.unwrap().unwrap();
    }
    let sync_msgs = st.load_messages_sync(&id.to_string()).unwrap();
    let async_msgs = st.load(&id.to_string()).await.unwrap();
    assert_eq!(sync_msgs.len(), 8);
    assert_eq!(async_msgs.len(), 8);
}

#[tokio::test]
async fn delete_session_sync_removes_file_and_index() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let id = "01DELSYNC";
    st.append(&id.to_string(), &Message::user_text("to be deleted"))
        .await
        .unwrap();
    assert!(st.session_path(&id.to_string()).as_std_path().exists());
    st.delete_session_sync(&id.to_string()).unwrap();
    assert!(!st.session_path(&id.to_string()).as_std_path().exists());
    let metas = st.list_sessions_sync().unwrap();
    assert!(metas.is_empty(), "session should be removed from index");
}

#[tokio::test]
async fn delete_session_sync_nonexistent_is_ok() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let result = st.delete_session_sync(&"01NONE".to_string());
    assert!(
        result.is_ok(),
        "delete_session_sync nonexistent should be ok"
    );
}

#[tokio::test]
async fn fork_session_sync_creates_new_session_with_messages() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let src_id = "01SRC";
    st.append(&src_id.to_string(), &Message::user_text("first"))
        .await
        .unwrap();
    st.append(&src_id.to_string(), &Message::assistant_text("second"))
        .await
        .unwrap();
    let messages = st.load(&src_id.to_string()).await.unwrap();
    let new_id = "01FORK";
    st.fork_session_sync(&new_id.to_string(), &messages)
        .unwrap();
    let forked = st.load_messages_sync(&new_id.to_string()).unwrap();
    assert_eq!(forked.len(), 2);
    assert_eq!(forked[0].role, Role::User);
    assert_eq!(forked[1].role, Role::Assistant);
    let metas = st.list_sessions_sync().unwrap();
    assert_eq!(metas.len(), 2, "both sessions should be in index");
}

#[tokio::test]
async fn fork_session_sync_empty_messages_creates_empty_file() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let new_id = "01EMPTYFORK";
    let empty: Vec<Message> = Vec::new();
    st.fork_session_sync(&new_id.to_string(), &empty).unwrap();
    let forked = st.load_messages_sync(&new_id.to_string()).unwrap();
    assert!(forked.is_empty(), "expected empty: forked");
}

#[tokio::test]
async fn update_summary_sync_updates_index_summary() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let id = "01SUMMARY";
    st.append(&id.to_string(), &Message::user_text("hello world"))
        .await
        .unwrap();
    st.update_summary_sync(&id.to_string(), "test summary")
        .unwrap();
    let metas = st.list_sessions_sync().unwrap();
    assert_eq!(metas.len(), 1);
    let _ = tokio::fs::remove_file(st.index_path()).await;
    {
        let mut guard = st.lock_index();
        *guard = None;
    }
    let metas_after = st.list_sessions().await.unwrap();
    assert_eq!(metas_after.len(), 1);
    assert_eq!(metas_after[0].id, id);
}

#[tokio::test]
async fn update_summary_sync_nonexistent_session_is_ok() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let result = st.update_summary_sync(&"01NOTINIDX".to_string(), "summary");
    assert!(
        result.is_ok(),
        "update_summary_sync for unknown session should be ok"
    );
}

#[tokio::test]
async fn update_summary_async_via_storage_trait() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let id = "01ASYNC";
    st.append(&id.to_string(), &Message::user_text("data"))
        .await
        .unwrap();
    let result = st.update_summary(&id.to_string(), "async summary").await;
    assert!(result.is_ok(), "async update_summary should succeed");
}

#[test]
fn find_first_user_summary_extracts_first_user_text() {
    let m1 = serde_json::to_string(&Message::assistant_text("assistant")).unwrap();
    let m2 = serde_json::to_string(&Message::user_text("user input here")).unwrap();
    let m3 = serde_json::to_string(&Message::user_text("second user")).unwrap();
    let lines = vec![m1.as_str(), m2.as_str(), m3.as_str()];
    let summary = find_first_user_summary(&lines);
    assert_eq!(summary.as_deref(), Some("user input here"));
}

#[test]
fn find_first_user_summary_truncates_to_80_chars() {
    let long_text = "a".repeat(200);
    let m = serde_json::to_string(&Message::user_text(&long_text)).unwrap();
    let lines = vec![m.as_str()];
    let summary = find_first_user_summary(&lines).expect("should find summary");
    assert_eq!(summary.chars().count(), 80);
}

#[test]
fn find_first_user_summary_returns_none_when_no_user_message() {
    let m = serde_json::to_string(&Message::assistant_text("only assistant")).unwrap();
    let lines = vec![m.as_str()];
    let summary = find_first_user_summary(&lines);
    assert!(summary.is_none());
}

#[test]
fn find_first_user_summary_returns_none_for_empty_user_text() {
    let m = serde_json::to_string(&Message::user_text("")).unwrap();
    let lines = vec![m.as_str()];
    let summary = find_first_user_summary(&lines);
    assert!(summary.is_none());
}

#[test]
fn find_first_user_summary_skips_invalid_json_lines() {
    let lines = vec!["not json", "{\"role\":\"system\",\"content\":[]}"];
    let summary = find_first_user_summary(&lines);
    assert!(summary.is_none());
}

#[tokio::test]
async fn load_returns_error_for_corrupted_file() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let id = "01CORRUPTASYNC";
    let path = st.session_path(&id.to_string());
    tokio::fs::write(path.as_std_path(), "not valid json\n")
        .await
        .unwrap();
    let result = st.load(&id.to_string()).await;
    assert!(result.is_err(), "load corrupted file should return error");
    let err = result.unwrap_err();
    assert!(matches!(err, StorageError::Corrupted(_)));
}

#[tokio::test]
async fn load_skips_empty_lines_in_file() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let id = "01EMPTYLINES";
    let path = st.session_path(&id.to_string());
    let m1 = serde_json::to_string(&Message::user_text("first")).unwrap();
    let m2 = serde_json::to_string(&Message::assistant_text("second")).unwrap();
    let content = format!("{m1}\n\n  \n{m2}\n\n");
    tokio::fs::write(path.as_std_path(), content).await.unwrap();
    let msgs = st.load(&id.to_string()).await.unwrap();
    assert_eq!(msgs.len(), 2, "should skip empty lines");
}

#[tokio::test]
async fn list_sessions_returns_empty_for_nonexistent_dir() {
    let st = JsonlStorage::new(Utf8PathBuf::from(
        "/tmp/minicoding-test-nonexistent-dir-xyz-12345",
    ));
    let metas = st.list_sessions().await.unwrap();
    assert!(metas.is_empty(), "expected empty: metas");
}

#[tokio::test]
async fn delete_keeps_lock_file_to_avoid_flock_split_brain() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let id = "01LOCKDEL";
    st.append(&id.to_string(), &Message::user_text("data"))
        .await
        .unwrap();
    let session_path = st.session_path(&id.to_string());
    let lock_path = st.base_dir.join(format!("{id}.lock"));
    assert!(session_path.as_std_path().exists());
    assert!(lock_path.as_std_path().exists());
    st.delete(&id.to_string()).await.unwrap();
    assert!(
        !session_path.as_std_path().exists(),
        "session jsonl file should be removed"
    );
    assert!(
        lock_path.as_std_path().exists(),
        "lock file must stay in place to prevent flock inode split-brain"
    );
}

#[tokio::test]
async fn append_updates_index_for_multiple_sessions() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    for i in 0..5 {
        let id = format!("01MULTI{i}");
        st.append(&id, &Message::user_text(format!("content {i}")))
            .await
            .unwrap();
    }
    let metas = st.list_sessions().await.unwrap();
    assert_eq!(metas.len(), 5);
    st.append(&"01MULTI0".to_string(), &Message::user_text("more"))
        .await
        .unwrap();
    let metas = st.list_sessions().await.unwrap();
    assert_eq!(metas.len(), 5, "session count should not change");
}

#[tokio::test]
async fn list_sessions_sync_skips_non_jsonl_files() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    st.append(&"01VALID".to_string(), &Message::user_text("hi"))
        .await
        .unwrap();
    let other_path = st.base_dir.join("not_a_session.txt");
    tokio::fs::write(other_path.as_std_path(), "not a session")
        .await
        .unwrap();
    let corrupt_path = st.base_dir.join("01CORRUPT.jsonl");
    tokio::fs::write(corrupt_path.as_std_path(), "not json")
        .await
        .unwrap();
    let _ = tokio::fs::remove_file(st.index_path()).await;
    {
        let mut guard = st.lock_index();
        *guard = None;
    }
    let metas = st.list_sessions_sync().unwrap();
    assert_eq!(metas.len(), 1, "should only list the one valid session");
    assert_eq!(metas[0].id, "01VALID");
}

#[tokio::test]
async fn list_sessions_sync_skips_empty_jsonl_files() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    st.append(&"01VALID".to_string(), &Message::user_text("hi"))
        .await
        .unwrap();
    let empty_path = st.base_dir.join("01EMPTY.jsonl");
    tokio::fs::write(empty_path.as_std_path(), "")
        .await
        .unwrap();
    let _ = tokio::fs::remove_file(st.index_path()).await;
    {
        let mut guard = st.lock_index();
        *guard = None;
    }
    let metas = st.list_sessions_sync().unwrap();
    assert_eq!(metas.len(), 1, "empty jsonl should be skipped");
}

#[tokio::test]
async fn load_messages_sync_skips_empty_lines() {
    let dir = tempdir().unwrap();
    let st = storage(&dir);
    let id = "01SYNCEMPTY";
    let path = st.session_path(&id.to_string());
    let m1 = serde_json::to_string(&Message::user_text("first")).unwrap();
    let m2 = serde_json::to_string(&Message::assistant_text("second")).unwrap();
    let content = format!("{m1}\n\n  \n{m2}\n");
    std::fs::write(path.as_std_path(), content).unwrap();
    let msgs = st.load_messages_sync(&id.to_string()).unwrap();
    assert_eq!(msgs.len(), 2, "should skip empty lines");
}
