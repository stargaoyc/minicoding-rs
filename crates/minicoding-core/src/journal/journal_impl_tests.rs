#![allow(clippy::pedantic)]
use super::*;
use camino::Utf8PathBuf;
use minicoding_core::journal::{ChangeEntry, FileChange, Journal};
use tempfile::TempDir;
use time::OffsetDateTime;

fn entry(op: &str, files: Vec<FileChange>) -> ChangeEntry {
    ChangeEntry {
        op_id: op.into(),
        ts: OffsetDateTime::now_utc(),
        prompt_snippet: format!("prompt-{op}"),
        files,
    }
}

#[tokio::test]
async fn record_and_diff() {
    let j = FileChangeJournal::new(None);
    assert!(j.is_empty(), "expected empty: j");
    j.record(entry("op1", vec![])).await.unwrap();
    j.record(entry("op2", vec![])).await.unwrap();
    assert_eq!(j.len(), 2);
    let d = j.diff().await.unwrap();
    assert_eq!(d.len(), 2);
    assert_eq!(d[0].op_id, "op1");
}

#[tokio::test]
async fn undo_write_restores_before() {
    let tmp = TempDir::new().unwrap();
    let file = Utf8PathBuf::from_path_buf(tmp.path().join("a.txt")).unwrap();
    fs::write(file.as_std_path(), b"old").await.unwrap();
    let j = FileChangeJournal::new(None);
    j.record(entry(
        "op1",
        vec![FileChange::Written {
            path: file.clone(),
            before: Some(b"old".to_vec()),
            after: b"new".to_vec(),
        }],
    ))
    .await
    .unwrap();
    fs::write(file.as_std_path(), b"new").await.unwrap();
    let report = j.undo(1).await.unwrap();
    assert_eq!(report.undone_entries, 1);
    assert_eq!(report.restored_files, vec![file.clone()]);
    assert!(
        report.failed_files.is_empty(),
        "expected empty: report.failed_files"
    );
    let restored = fs::read(file.as_std_path()).await.unwrap();
    assert_eq!(restored, b"old");
    assert!(j.is_empty(), "expected empty: j");
}

#[tokio::test]
async fn undo_conflict_records_failed_files() {
    let tmp = TempDir::new().unwrap();
    let file = Utf8PathBuf::from_path_buf(tmp.path().join("b.txt")).unwrap();
    let j = FileChangeJournal::new(None);
    j.record(entry(
        "op1",
        vec![FileChange::Written {
            path: file.clone(),
            before: Some(b"old".to_vec()),
            after: b"new".to_vec(),
        }],
    ))
    .await
    .unwrap();
    fs::write(file.as_std_path(), b"externally-changed")
        .await
        .unwrap();
    let report = j.undo(1).await.unwrap();
    assert_eq!(report.undone_entries, 0);
    assert!(!j.is_empty(), "失败的 entry 应保留在账本中供再次 /undo");
    assert!(
        report.restored_files.is_empty(),
        "expected empty: report.restored_files"
    );
    assert_eq!(report.failed_files.len(), 1);
    assert_eq!(report.failed_files[0].0, file);
    let cur = fs::read(file.as_std_path()).await.unwrap();
    assert_eq!(cur, b"externally-changed");
    fs::write(file.as_std_path(), b"new").await.unwrap();
    let retry = j.undo(1).await.unwrap();
    assert_eq!(retry.undone_entries, 1);
    assert!(retry.failed_files.is_empty());
    let restored = fs::read(file.as_std_path()).await.unwrap();
    assert_eq!(restored, b"old");
    assert!(j.is_empty());
}

#[tokio::test]
async fn undo_created_deletes_file() {
    let tmp = TempDir::new().unwrap();
    let file = Utf8PathBuf::from_path_buf(tmp.path().join("c.txt")).unwrap();
    let j = FileChangeJournal::new(None);
    j.record(entry(
        "op1",
        vec![FileChange::Created {
            path: file.clone(),
            content: b"created".to_vec(),
        }],
    ))
    .await
    .unwrap();
    fs::write(file.as_std_path(), b"created").await.unwrap();
    let report = j.undo(1).await.unwrap();
    assert_eq!(report.restored_files, vec![file.clone()]);
    assert!(!file.as_std_path().exists());
}

#[tokio::test]
async fn undo_deleted_restores_content() {
    let tmp = TempDir::new().unwrap();
    let file = Utf8PathBuf::from_path_buf(tmp.path().join("d.txt")).unwrap();
    let j = FileChangeJournal::new(None);
    j.record(entry(
        "op1",
        vec![FileChange::Deleted {
            path: file.clone(),
            content: b"was-deleted".to_vec(),
        }],
    ))
    .await
    .unwrap();
    let report = j.undo(1).await.unwrap();
    assert_eq!(report.restored_files, vec![file.clone()]);
    let restored = fs::read(file.as_std_path()).await.unwrap();
    assert_eq!(restored, b"was-deleted");
}

#[tokio::test]
async fn undo_multiple_steps_lifo() {
    let tmp = TempDir::new().unwrap();
    let f1 = Utf8PathBuf::from_path_buf(tmp.path().join("x.txt")).unwrap();
    let f2 = Utf8PathBuf::from_path_buf(tmp.path().join("y.txt")).unwrap();
    fs::write(f1.as_std_path(), b"v1").await.unwrap();
    fs::write(f2.as_std_path(), b"v1").await.unwrap();
    let j = FileChangeJournal::new(None);
    j.record(entry(
        "op1",
        vec![FileChange::Written {
            path: f1.clone(),
            before: Some(b"v1".to_vec()),
            after: b"v2".to_vec(),
        }],
    ))
    .await
    .unwrap();
    fs::write(f1.as_std_path(), b"v2").await.unwrap();
    j.record(entry(
        "op2",
        vec![FileChange::Written {
            path: f2.clone(),
            before: Some(b"v1".to_vec()),
            after: b"v2".to_vec(),
        }],
    ))
    .await
    .unwrap();
    fs::write(f2.as_std_path(), b"v2").await.unwrap();
    let report = j.undo(2).await.unwrap();
    assert_eq!(report.undone_entries, 2);
    assert_eq!(report.restored_files.len(), 2);
    assert!(j.is_empty(), "expected empty: j");
}

#[tokio::test]
async fn undo_no_entries_returns_err() {
    let j = FileChangeJournal::new(None);
    let res = j.undo(1).await;
    assert!(matches!(res, Err(JournalError::NoEntries)));
}

#[tokio::test]
async fn failed_entry_retry_targets_newest_first() {
    let tmp = TempDir::new().unwrap();
    let f_old = Utf8PathBuf::from_path_buf(tmp.path().join("old.txt")).unwrap();
    let f_new = Utf8PathBuf::from_path_buf(tmp.path().join("new.txt")).unwrap();
    fs::write(f_old.as_std_path(), b"v1").await.unwrap();
    fs::write(f_new.as_std_path(), b"v1").await.unwrap();
    let j = FileChangeJournal::new(None);
    j.record(entry(
        "op-old",
        vec![FileChange::Written {
            path: f_old.clone(),
            before: Some(b"v1".to_vec()),
            after: b"v2".to_vec(),
        }],
    ))
    .await
    .unwrap();
    fs::write(f_old.as_std_path(), b"v2").await.unwrap();
    j.record(entry(
        "op-new",
        vec![FileChange::Written {
            path: f_new.clone(),
            before: Some(b"v1".to_vec()),
            after: b"v2".to_vec(),
        }],
    ))
    .await
    .unwrap();
    fs::write(f_new.as_std_path(), b"externally-changed")
        .await
        .unwrap();

    let report = j.undo(2).await.unwrap();
    assert_eq!(report.undone_entries, 1);
    assert_eq!(report.failed_files.len(), 1);
    assert_eq!(report.failed_files[0].0, f_new);
    assert_eq!(
        fs::read(f_old.as_std_path()).await.unwrap(),
        b"v1",
        "旧 entry 应已撤销"
    );

    fs::write(f_new.as_std_path(), b"v2").await.unwrap();
    let retry = j.undo(1).await.unwrap();
    assert_eq!(retry.undone_entries, 1);
    assert_eq!(retry.failed_files.len(), 0, "expected empty");
    assert_eq!(
        fs::read(f_new.as_std_path()).await.unwrap(),
        b"v1",
        "重试应撤销新 entry"
    );
    assert!(j.is_empty());
}

#[tokio::test]
async fn reset_to_initial_clears() {
    let j = FileChangeJournal::new(None);
    j.record(entry("op1", vec![])).await.unwrap();
    j.reset_to_initial().await.unwrap();
    assert!(j.is_empty(), "expected empty: j");
}

#[test]
fn validate_restore_path_rejects_sibling_prefix_and_absolute_escape() {
    let wd = Utf8PathBuf::from("/tmp/abc");

    let err = super::validate_restore_path(&Utf8PathBuf::from("/tmp/abc-evil/x"), Some(&wd));
    assert!(err.is_err(), "绝对兄弟目录应被判越界");

    let err = super::validate_restore_path(&Utf8PathBuf::from("../abc-evil/x"), Some(&wd));
    assert!(err.is_err(), "兄弟目录应被判越界");

    assert!(super::validate_restore_path(&Utf8PathBuf::from("sub/file.txt"), Some(&wd)).is_ok());
    assert!(
        super::validate_restore_path(&Utf8PathBuf::from("/tmp/abc/sub/file.txt"), Some(&wd))
            .is_ok()
    );
}

#[tokio::test]
async fn validate_path_rejects_dotdot() {
    let path = Utf8PathBuf::from("../escape.txt");
    let res = validate_restore_path(&path, None);
    assert!(matches!(res, Err(JournalError::PathEscaped(_))));
}

#[tokio::test]
async fn undo_zero_steps_treated_as_one() {
    let tmp = TempDir::new().unwrap();
    let file = Utf8PathBuf::from_path_buf(tmp.path().join("z.txt")).unwrap();
    fs::write(file.as_std_path(), b"old").await.unwrap();
    let j = FileChangeJournal::new(None);
    j.record(entry(
        "op1",
        vec![FileChange::Written {
            path: file.clone(),
            before: Some(b"old".to_vec()),
            after: b"new".to_vec(),
        }],
    ))
    .await
    .unwrap();
    fs::write(file.as_std_path(), b"new").await.unwrap();
    let report = j.undo(0).await.unwrap();
    assert_eq!(report.undone_entries, 1);
}

#[tokio::test]
async fn default_creates_empty_journal() {
    let j = FileChangeJournal::default();
    assert!(j.is_empty(), "expected empty: j");
    assert_eq!(j.len(), 0);
}

#[tokio::test]
async fn diff_returns_full_fields() {
    let j = FileChangeJournal::new(None);
    let file = Utf8PathBuf::from("/tmp/test-diff.txt");
    j.record(entry(
        "op-xyz",
        vec![FileChange::Created {
            path: file.clone(),
            content: b"hello".to_vec(),
        }],
    ))
    .await
    .unwrap();
    let d = j.diff().await.unwrap();
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].op_id, "op-xyz");
    assert_eq!(d[0].prompt_snippet, "prompt-op-xyz");
    assert_eq!(d[0].files.len(), 1);
    assert_eq!(d[0].files[0].path(), &file);
}

#[tokio::test]
async fn undo_more_steps_than_entries_undoes_all() {
    let j = FileChangeJournal::new(None);
    j.record(entry("op1", vec![])).await.unwrap();
    j.record(entry("op2", vec![])).await.unwrap();
    let report = j.undo(10).await.unwrap();
    assert_eq!(report.undone_entries, 2);
    assert!(j.is_empty(), "expected empty: j");
}

#[tokio::test]
async fn undo_edited_restores_before() {
    let tmp = TempDir::new().unwrap();
    let file = Utf8PathBuf::from_path_buf(tmp.path().join("e.txt")).unwrap();
    fs::write(file.as_std_path(), b"v1").await.unwrap();
    let j = FileChangeJournal::new(None);
    j.record(entry(
        "op1",
        vec![FileChange::Edited {
            path: file.clone(),
            before: b"v1".to_vec(),
            after: b"v2".to_vec(),
        }],
    ))
    .await
    .unwrap();
    fs::write(file.as_std_path(), b"v2").await.unwrap();
    let report = j.undo(1).await.unwrap();
    assert_eq!(report.undone_entries, 1);
    assert_eq!(report.restored_files, vec![file.clone()]);
    let restored = fs::read(file.as_std_path()).await.unwrap();
    assert_eq!(restored, b"v1");
}

#[tokio::test]
async fn undo_written_with_none_before_deletes_file() {
    let tmp = TempDir::new().unwrap();
    let file = Utf8PathBuf::from_path_buf(tmp.path().join("w.txt")).unwrap();
    let j = FileChangeJournal::new(None);
    j.record(entry(
        "op1",
        vec![FileChange::Written {
            path: file.clone(),
            before: None,
            after: b"new".to_vec(),
        }],
    ))
    .await
    .unwrap();
    fs::write(file.as_std_path(), b"new").await.unwrap();
    assert!(file.as_std_path().exists());
    let report = j.undo(1).await.unwrap();
    assert_eq!(report.undone_entries, 1);
    assert_eq!(report.restored_files, vec![file.clone()]);
    assert!(
        !file.as_std_path().exists(),
        "before=None 的 Written 撤销应删除文件"
    );
}

#[tokio::test]
async fn undo_created_already_deleted_is_idempotent() {
    let tmp = TempDir::new().unwrap();
    let file = Utf8PathBuf::from_path_buf(tmp.path().join("c2.txt")).unwrap();
    let j = FileChangeJournal::new(None);
    j.record(entry(
        "op1",
        vec![FileChange::Created {
            path: file.clone(),
            content: b"created".to_vec(),
        }],
    ))
    .await
    .unwrap();
    let report = j.undo(1).await.unwrap();
    assert_eq!(report.undone_entries, 1);
    assert!(report.restored_files.contains(&file));
    assert!(!file.as_std_path().exists());
}

#[tokio::test]
async fn undo_created_modified_file_is_conflict() {
    let tmp = TempDir::new().unwrap();
    let file = Utf8PathBuf::from_path_buf(tmp.path().join("c3.txt")).unwrap();
    let j = FileChangeJournal::new(None);
    j.record(entry(
        "op1",
        vec![FileChange::Created {
            path: file.clone(),
            content: b"original".to_vec(),
        }],
    ))
    .await
    .unwrap();
    fs::write(file.as_std_path(), b"modified").await.unwrap();
    let report = j.undo(1).await.unwrap();
    assert_eq!(report.undone_entries, 0);
    assert!(
        report.restored_files.is_empty(),
        "expected empty: report.restored_files"
    );
    assert_eq!(report.failed_files.len(), 1);
    assert!(!j.is_empty(), "失败 entry 回推账本可重试");
    assert!(file.as_std_path().exists());
    let cur = fs::read(file.as_std_path()).await.unwrap();
    assert_eq!(cur, b"modified");
}

#[tokio::test]
async fn undo_deleted_when_file_exists_is_conflict() {
    let tmp = TempDir::new().unwrap();
    let file = Utf8PathBuf::from_path_buf(tmp.path().join("d2.txt")).unwrap();
    let j = FileChangeJournal::new(None);
    j.record(entry(
        "op1",
        vec![FileChange::Deleted {
            path: file.clone(),
            content: b"was-deleted".to_vec(),
        }],
    ))
    .await
    .unwrap();
    fs::write(file.as_std_path(), b"recreated").await.unwrap();
    let report = j.undo(1).await.unwrap();
    assert_eq!(report.undone_entries, 0);
    assert!(
        report.restored_files.is_empty(),
        "expected empty: report.restored_files"
    );
    assert_eq!(report.failed_files.len(), 1);
    assert!(!j.is_empty(), "失败 entry 回推账本可重试");
    let cur = fs::read(file.as_std_path()).await.unwrap();
    assert_eq!(cur, b"recreated");
}

#[tokio::test]
async fn undo_rejects_mid_path_symlink() {
    let tmp = TempDir::new().unwrap();
    let outside = Utf8PathBuf::from_path_buf(tmp.path().join("outside")).unwrap();
    fs::create_dir_all(outside.as_std_path()).await.unwrap();
    let workdir = Utf8PathBuf::from_path_buf(tmp.path().join("workdir")).unwrap();
    fs::create_dir_all(workdir.as_std_path()).await.unwrap();
    let link = workdir.join("link");
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.as_std_path(), link.as_std_path()).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(outside.as_std_path(), link.as_std_path()).unwrap();

    let victim = link.join("secret.txt");
    fs::write(victim.as_std_path(), b"new").await.unwrap();
    let j = FileChangeJournal::new(Some(workdir.clone()));
    j.record(entry(
        "op1",
        vec![FileChange::Written {
            path: victim.clone(),
            before: Some(b"old".to_vec()),
            after: b"new".to_vec(),
        }],
    ))
    .await
    .unwrap();
    let report = j.undo(1).await.unwrap();
    assert_eq!(report.undone_entries, 0);
    assert_eq!(report.failed_files.len(), 1);
    assert!(!j.is_empty(), "失败 entry 回推账本可重试");
    let cur = fs::read(victim.as_std_path()).await.unwrap();
    assert_eq!(cur, b"new");
}

#[tokio::test]
async fn ensure_not_symlink_rejects_any_component() {
    let tmp = TempDir::new().unwrap();
    let outside = Utf8PathBuf::from_path_buf(tmp.path().join("out")).unwrap();
    fs::create_dir_all(outside.as_std_path()).await.unwrap();
    let link = Utf8PathBuf::from_path_buf(tmp.path().join("link")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.as_std_path(), link.as_std_path()).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(outside.as_std_path(), link.as_std_path()).unwrap();

    let res = ensure_not_symlink(&link, None).await;
    assert!(matches!(res, Err(JournalError::PathEscaped(_))));
    let res = ensure_not_symlink(&link.join("x.txt"), None).await;
    assert!(matches!(res, Err(JournalError::PathEscaped(_))));
    let ok = ensure_not_symlink(
        &Utf8PathBuf::from_path_buf(tmp.path().join("plain.txt")).unwrap(),
        None,
    )
    .await;
    assert!(ok.is_ok());
}

#[tokio::test]
async fn undo_edited_conflict_records_failed() {
    let tmp = TempDir::new().unwrap();
    let file = Utf8PathBuf::from_path_buf(tmp.path().join("e2.txt")).unwrap();
    fs::write(file.as_std_path(), b"v1").await.unwrap();
    let j = FileChangeJournal::new(None);
    j.record(entry(
        "op1",
        vec![FileChange::Edited {
            path: file.clone(),
            before: b"v1".to_vec(),
            after: b"v2".to_vec(),
        }],
    ))
    .await
    .unwrap();
    fs::write(file.as_std_path(), b"v3").await.unwrap();
    let report = j.undo(1).await.unwrap();
    assert_eq!(report.undone_entries, 0);
    assert!(
        report.restored_files.is_empty(),
        "expected empty: report.restored_files"
    );
    assert_eq!(report.failed_files.len(), 1);
    assert!(!j.is_empty(), "失败 entry 回推账本可重试");
    let cur = fs::read(file.as_std_path()).await.unwrap();
    assert_eq!(cur, b"v3");
}

#[tokio::test]
async fn undo_entry_with_multiple_files() {
    let tmp = TempDir::new().unwrap();
    let f1 = Utf8PathBuf::from_path_buf(tmp.path().join("a.txt")).unwrap();
    let f2 = Utf8PathBuf::from_path_buf(tmp.path().join("b.txt")).unwrap();
    fs::write(f1.as_std_path(), b"v1").await.unwrap();
    fs::write(f2.as_std_path(), b"v1").await.unwrap();
    let j = FileChangeJournal::new(None);
    j.record(entry(
        "op1",
        vec![
            FileChange::Written {
                path: f1.clone(),
                before: Some(b"v1".to_vec()),
                after: b"v2".to_vec(),
            },
            FileChange::Written {
                path: f2.clone(),
                before: Some(b"v1".to_vec()),
                after: b"v2".to_vec(),
            },
        ],
    ))
    .await
    .unwrap();
    fs::write(f1.as_std_path(), b"v2").await.unwrap();
    fs::write(f2.as_std_path(), b"v2").await.unwrap();
    let report = j.undo(1).await.unwrap();
    assert_eq!(report.undone_entries, 1);
    assert_eq!(report.restored_files.len(), 2);
    assert_eq!(fs::read(f1.as_std_path()).await.unwrap(), b"v1");
    assert_eq!(fs::read(f2.as_std_path()).await.unwrap(), b"v1");
}

#[tokio::test]
async fn undo_partial_conflict_partial_success() {
    let tmp = TempDir::new().unwrap();
    let f1 = Utf8PathBuf::from_path_buf(tmp.path().join("ok.txt")).unwrap();
    let f2 = Utf8PathBuf::from_path_buf(tmp.path().join("conflict.txt")).unwrap();
    fs::write(f1.as_std_path(), b"v1").await.unwrap();
    fs::write(f2.as_std_path(), b"v1").await.unwrap();
    let j = FileChangeJournal::new(None);
    j.record(entry(
        "op1",
        vec![
            FileChange::Written {
                path: f1.clone(),
                before: Some(b"v1".to_vec()),
                after: b"v2".to_vec(),
            },
            FileChange::Written {
                path: f2.clone(),
                before: Some(b"v1".to_vec()),
                after: b"v2".to_vec(),
            },
        ],
    ))
    .await
    .unwrap();
    fs::write(f1.as_std_path(), b"v2").await.unwrap();
    fs::write(f2.as_std_path(), b"v3").await.unwrap();
    let report = j.undo(1).await.unwrap();
    assert_eq!(report.undone_entries, 0);
    assert_eq!(report.restored_files.len(), 1);
    assert!(report.restored_files.contains(&f1));
    assert_eq!(report.failed_files.len(), 1);
    assert_eq!(report.failed_files[0].0, f2);
    assert_eq!(fs::read(f1.as_std_path()).await.unwrap(), b"v1");
    assert_eq!(fs::read(f2.as_std_path()).await.unwrap(), b"v3");
}

#[tokio::test]
async fn reset_to_initial_allows_new_record() {
    let j = FileChangeJournal::new(None);
    j.record(entry("op1", vec![])).await.unwrap();
    j.reset_to_initial().await.unwrap();
    assert!(j.is_empty(), "expected empty: j");
    j.record(entry("op2", vec![])).await.unwrap();
    assert_eq!(j.len(), 1);
    let d = j.diff().await.unwrap();
    assert_eq!(d[0].op_id, "op2");
}

#[tokio::test]
async fn validate_path_absolute_without_dotdot_is_ok() {
    let path = Utf8PathBuf::from("/tmp/abc/file.txt");
    let res = validate_restore_path(&path, None);
    assert!(res.is_ok());
}

#[tokio::test]
async fn validate_path_workdir_relative_inside_is_ok() {
    let wd = Utf8PathBuf::from("/tmp/abc");
    let path = Utf8PathBuf::from("subdir/file.txt");
    let res = validate_restore_path(&path, Some(&wd));
    assert!(res.is_ok());
}

#[tokio::test]
async fn validate_path_workdir_none_relative_without_dotdot_is_ok() {
    let path = Utf8PathBuf::from("subdir/file.txt");
    let res = validate_restore_path(&path, None);
    assert!(res.is_ok());
}

#[tokio::test]
async fn validate_path_nested_dotdot_rejected() {
    let path = Utf8PathBuf::from("a/../b.txt");
    let res = validate_restore_path(&path, None);
    assert!(matches!(res, Err(JournalError::PathEscaped(_))));
}

#[tokio::test]
async fn record_evicts_oldest_beyond_max() {
    let j = FileChangeJournal::new(None);
    let mut paths = Vec::new();
    for i in 0..MAX_JOURNAL_ENTRIES + 5 {
        let file = Utf8PathBuf::from(format!("/tmp/evict-m{i}.txt"));
        j.record(entry(
            &format!("op-{i}"),
            vec![FileChange::Created {
                path: file.clone(),
                content: b"x".to_vec(),
            }],
        ))
        .await
        .unwrap();
        paths.push(file);
    }
    assert_eq!(j.len(), MAX_JOURNAL_ENTRIES);
    let d = j.diff().await.unwrap();
    assert_eq!(d.len(), MAX_JOURNAL_ENTRIES);
    assert_eq!(d[0].op_id, "op-5", "最旧的 op-0..op-4 应已被淘汰");
    assert_eq!(
        d[d.len() - 1].op_id,
        format!("op-{}", MAX_JOURNAL_ENTRIES + 4),
        "最新条目应保留在尾部"
    );
    let report = j.undo(1).await.unwrap();
    assert_eq!(report.undone_entries, 1);
    assert_eq!(
        report.restored_files,
        vec![paths[paths.len() - 1].clone()],
        "应撤销最新条目而非最旧条目"
    );
    assert_eq!(j.len(), MAX_JOURNAL_ENTRIES - 1);
}

#[tokio::test]
async fn record_at_exact_max_keeps_all_entries() {
    let j = FileChangeJournal::new(None);
    for i in 0..MAX_JOURNAL_ENTRIES {
        j.record(entry(&format!("op-{i}"), vec![])).await.unwrap();
    }
    assert_eq!(j.len(), MAX_JOURNAL_ENTRIES);
    let d = j.diff().await.unwrap();
    assert_eq!(d.len(), MAX_JOURNAL_ENTRIES);
    assert_eq!(d[0].op_id, "op-0", "恰好达到上限不应丢弃任何条目");
    assert_eq!(
        d[d.len() - 1].op_id,
        format!("op-{}", MAX_JOURNAL_ENTRIES - 1)
    );
}
