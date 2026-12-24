#![allow(clippy::pedantic)]

use super::*;
use camino::Utf8PathBuf;

fn make(dir: &std::path::Path) -> AutoMemory {
    AutoMemory::with_dir(
        &Utf8PathBuf::from_path_buf(dir.to_owned()).expect("tempdir path is UTF-8 on test env"),
    )
}

#[tokio::test]
async fn add_entry_persists_in_sqlite_without_dual_writing_markdown() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = make(tmp.path());
    let count = mem
        .add_entry(
            "command-style".to_string(),
            "prefer cargo fmt".to_string(),
            AutoCategory::Pref,
            0.5,
        )
        .await
        .unwrap();
    assert_eq!(count, 1);
    assert!(
        !tmp.path().join(LEGACY_AUTO_FILE).exists(),
        "SQLite 单一真相源不再双写磁盘 auto.md"
    );
    assert!(
        !tmp.path().join(AUTO_INDEX_FILE).exists(),
        "SQLite 单源模式不再写出双份 auto.index.json"
    );
    let idx = mem.load_index().await.unwrap();
    assert!(idx.contains("- [pref] command-style: prefer cargo fmt"));
    let detail = mem
        .read_by_topic("command-style")
        .await
        .unwrap()
        .expect("topic found");
    assert!(detail.contains("prefer cargo fmt"));
}

#[tokio::test]
async fn add_entry_dedup_by_topic_increases_confidence() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = make(tmp.path());

    mem.add_entry(
        "style".to_string(),
        "v1".to_string(),
        AutoCategory::Pref,
        0.5,
    )
    .await
    .unwrap();
    mem.add_entry(
        "style".to_string(),
        "v2".to_string(),
        AutoCategory::Pref,
        0.5,
    )
    .await
    .unwrap();

    let entries = mem.load_entries().await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].content, "v2");
    assert!((entries[0].confidence - 0.6).abs() < 1e-9);
}

#[tokio::test]
async fn add_entry_update_honors_higher_caller_confidence() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    let mem = AutoMemory::with_dir(&dir);
    mem.add_entry(
        "topic".to_string(),
        "v1".to_string(),
        AutoCategory::Pref,
        0.4,
    )
    .await
    .unwrap();
    mem.add_entry(
        "topic".to_string(),
        "v2".to_string(),
        AutoCategory::Pref,
        0.9,
    )
    .await
    .unwrap();
    let entries = mem.load_entries().await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].content, "v2");
    assert!((entries[0].confidence - 0.9).abs() < 1e-9);
}

#[tokio::test]
async fn load_rendered_empty_when_no_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = make(tmp.path());
    let rendered = mem.load_rendered().await.unwrap();
    assert!(rendered.is_empty(), "expected empty: rendered");
}

#[tokio::test]
async fn load_rendered_contains_topic_and_content() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = make(tmp.path());
    mem.add_entry(
        "style".to_string(),
        "prefer 4-space indent".to_string(),
        AutoCategory::Pref,
        0.8,
    )
    .await
    .unwrap();

    let rendered = mem.load_rendered().await.unwrap();
    assert!(rendered.contains("## [pref] style"));
    assert!(rendered.contains("prefer 4-space indent"));
    assert!(rendered.contains("confidence: 0.80"));
}

#[tokio::test]
async fn clear_removes_sqlite_entries_and_legacy_files() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join(LEGACY_AUTO_FILE), "legacy").unwrap();
    let mem = make(tmp.path());
    mem.add_entry("x".to_string(), "y".to_string(), AutoCategory::Pref, 0.1)
        .await
        .unwrap();

    mem.clear().await.unwrap();
    assert!(!tmp.path().join(LEGACY_AUTO_FILE).exists());
    assert!(!tmp.path().join(AUTO_INDEX_FILE).exists());

    let rendered = mem.load_rendered().await.unwrap();
    assert!(rendered.is_empty(), "expected empty: rendered");
}

#[tokio::test]
async fn eviction_removes_low_confidence_old() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = make(tmp.path());

    mem.add_entry(
        "keep".to_string(),
        "important".to_string(),
        AutoCategory::Decision,
        1.0,
    )
    .await
    .unwrap();

    for i in 0..50 {
        mem.add_entry(
            format!("low-{i}"),
            "x".repeat(100),
            AutoCategory::Pitfall,
            0.1,
        )
        .await
        .unwrap();
    }

    let entries = mem.load_entries().await.unwrap();
    assert!(entries.iter().any(|e| e.topic == "keep"));
    let rendered = mem.render(&entries);
    assert!(rendered.lines().count() <= MAX_LINES);
    assert!(rendered.len() <= MAX_BYTES);
}

#[test]
fn evict_until_fit_no_eviction_at_exact_max_lines() {
    let now = OffsetDateTime::now_utc();
    let mut entries: Vec<AutoEntry> = (0..28)
        .map(|i| AutoEntry {
            topic: format!("topic-{i}"),
            content: "line".to_string(),
            category: AutoCategory::Decision,
            source: None,
            confidence: 0.9,
            updated: now,
        })
        .collect();
    let original_len = entries.len();
    evict_until_fit(&mut entries);
    assert_eq!(entries.len(), original_len, "28 条（196 行 < 200）不应淘汰");

    entries.push(AutoEntry {
        topic: "extra".to_string(),
        content: "line".to_string(),
        category: AutoCategory::Pitfall,
        source: None,
        confidence: 0.1,
        updated: now,
    });
    evict_until_fit(&mut entries);
    let rendered = render_entries(&entries);
    assert!(
        rendered.lines().count() <= MAX_LINES,
        "淘汰后行数 {} 应 <= {}",
        rendered.lines().count(),
        MAX_LINES
    );
    assert!(
        !entries.iter().any(|e| e.topic == "extra"),
        "最低置信度条目应被淘汰"
    );
}

#[test]
fn evict_until_fit_preserves_single_entry() {
    let now = OffsetDateTime::now_utc();
    let mut entries = vec![AutoEntry {
        topic: "huge".to_string(),
        content: "x".repeat(MAX_BYTES + 100),
        category: AutoCategory::Decision,
        source: None,
        confidence: 0.5,
        updated: now,
    }];
    evict_until_fit(&mut entries);
    assert_eq!(entries.len(), 1, "单条条目即使超限也不淘汰");
}

#[test]
fn is_instructional_detects_imperative_english() {
    assert!(minicoding_core::util::contains_directive(
        "Always use cargo fmt"
    ));
    assert!(minicoding_core::util::contains_directive(
        "Never commit secrets"
    ));
    assert!(minicoding_core::util::contains_directive(
        "Must run tests before push"
    ));
    assert!(minicoding_core::util::contains_directive(
        "Do not use unwrap"
    ));
    assert!(minicoding_core::util::contains_directive(
        "should handle errors"
    ));
}

#[test]
fn is_instructional_detects_imperative_chinese() {
    assert!(minicoding_core::util::contains_directive(
        "总是使用 cargo fmt"
    ));
    assert!(minicoding_core::util::contains_directive("禁止提交密钥"));
    assert!(minicoding_core::util::contains_directive("必须运行测试"));
    assert!(minicoding_core::util::contains_directive("不要使用 unwrap"));
    assert!(minicoding_core::util::contains_directive("应当处理错误"));
}

#[test]
fn is_instructional_detects_section_headers() {
    assert!(minicoding_core::util::contains_directive(
        "## Rules\n- rule 1"
    ));
    assert!(minicoding_core::util::contains_directive(
        "## 规则\n- 规则 1"
    ));
    assert!(minicoding_core::util::contains_directive("## Constraints"));
    assert!(minicoding_core::util::contains_directive("## 约束"));
}

#[test]
fn is_instructional_negative_for_descriptive() {
    assert!(!minicoding_core::util::contains_directive(
        "prefer cargo fmt"
    ));
    assert!(!minicoding_core::util::contains_directive(
        "the project uses rust"
    ));
    assert!(!minicoding_core::util::contains_directive(
        "a note about testing"
    ));
    assert!(!minicoding_core::util::contains_directive(
        "记录：用户喜欢深色主题"
    ));
    assert!(!minicoding_core::util::contains_directive(""));
}

#[test]
fn render_empty_entries_returns_empty() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = make(tmp.path());
    assert_eq!(mem.render(&[]), "");
}

#[test]
fn render_formats_category_and_confidence() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = make(tmp.path());
    let entry = AutoEntry {
        topic: "indent".to_string(),
        content: "use 4 spaces".to_string(),
        confidence: 0.9,
        updated: OffsetDateTime::now_utc(),
        category: AutoCategory::Pref,
        source: None,
    };
    let rendered = mem.render(std::slice::from_ref(&entry));
    assert!(rendered.contains("[pref] indent"));
    assert!(rendered.contains("use 4 spaces"));
    assert!(rendered.contains("confidence: 0.90"));
}

#[test]
fn render_marks_stale_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = make(tmp.path());
    let stale_entry = AutoEntry {
        topic: "old-pref".to_string(),
        content: "legacy".to_string(),
        confidence: 0.8,
        updated: OffsetDateTime::now_utc() - time::Duration::days(91),
        category: AutoCategory::Pref,
        source: None,
    };
    let fresh_entry = AutoEntry {
        topic: "new-pref".to_string(),
        content: "recent".to_string(),
        confidence: 0.8,
        updated: OffsetDateTime::now_utc(),
        category: AutoCategory::Pref,
        source: None,
    };
    let rendered = mem.render(&[stale_entry, fresh_entry]);
    assert!(
        rendered.contains("old-pref（可能陈旧，仅供参考）"),
        "陈旧条目标注: {rendered}"
    );
    assert!(
        !rendered.contains("new-pref（可能陈旧"),
        "新条目不应标注: {rendered}"
    );
}

#[test]
fn render_marks_source_changed_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = make(tmp.path());
    let src = tmp.path().join("src_main_rs");
    std::fs::write(&src, "fn main() {}").expect("write source");
    let past = OffsetDateTime::now_utc() - time::Duration::hours(1);

    let changed_entry = AutoEntry {
        topic: "src-entry".to_string(),
        content: "about src/main.rs".to_string(),
        confidence: 0.8,
        updated: past,
        category: AutoCategory::Decision,
        source: Some(src.to_string_lossy().into_owned()),
    };
    let unchanged_entry = AutoEntry {
        topic: "no-src".to_string(),
        content: "no source".to_string(),
        confidence: 0.8,
        updated: OffsetDateTime::now_utc(),
        category: AutoCategory::Pref,
        source: None,
    };
    let rendered = mem.render(&[changed_entry, unchanged_entry]);
    assert!(
        rendered.contains("src-entry（来源文件已变更，可能陈旧）"),
        "来源变更条目标注: {rendered}"
    );
    assert!(
        !rendered.contains("no-src（来源文件已变更"),
        "无来源条目不应标注: {rendered}"
    );
}

#[test]
fn auto_category_as_str_returns_correct_label() {
    assert_eq!(AutoCategory::Correction.as_str(), "correction");
    assert_eq!(AutoCategory::Pitfall.as_str(), "pitfall");
    assert_eq!(AutoCategory::Pref.as_str(), "pref");
    assert_eq!(AutoCategory::Decision.as_str(), "decision");
}

#[tokio::test]
async fn add_entry_multiple_topics_accumulates() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = make(tmp.path());
    mem.add_entry(
        "topic-a".to_string(),
        "content-a".to_string(),
        AutoCategory::Pref,
        0.5,
    )
    .await
    .unwrap();
    mem.add_entry(
        "topic-b".to_string(),
        "content-b".to_string(),
        AutoCategory::Decision,
        0.8,
    )
    .await
    .unwrap();
    mem.add_entry(
        "topic-c".to_string(),
        "content-c".to_string(),
        AutoCategory::Pitfall,
        0.3,
    )
    .await
    .unwrap();
    let entries = mem.load_entries().await.unwrap();
    assert_eq!(entries.len(), 3);
    let topics: Vec<&str> = entries.iter().map(|e| e.topic.as_str()).collect();
    assert!(topics.contains(&"topic-a"));
    assert!(topics.contains(&"topic-b"));
    assert!(topics.contains(&"topic-c"));
}

#[tokio::test]
async fn add_entry_clamps_confidence_above_one() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = make(tmp.path());
    mem.add_entry(
        "high".to_string(),
        "content".to_string(),
        AutoCategory::Pref,
        1.5,
    )
    .await
    .unwrap();
    let entries = mem.load_entries().await.unwrap();
    assert_eq!(entries.len(), 1);
    assert!(
        (entries[0].confidence - 1.0).abs() < 1e-9,
        "confidence 应钳位到 1.0"
    );
}

#[tokio::test]
async fn add_entry_clamps_confidence_below_zero() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = make(tmp.path());
    mem.add_entry(
        "low".to_string(),
        "content".to_string(),
        AutoCategory::Pref,
        -0.5,
    )
    .await
    .unwrap();
    let entries = mem.load_entries().await.unwrap();
    assert_eq!(entries.len(), 1);
    assert!(
        (entries[0].confidence - 0.0).abs() < 1e-9,
        "confidence 应钳位到 0.0"
    );
}

#[tokio::test]
async fn add_entry_repeated_confidence_caps_at_one() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = make(tmp.path());
    mem.add_entry(
        "topic".to_string(),
        "v1".to_string(),
        AutoCategory::Pref,
        0.95,
    )
    .await
    .unwrap();
    for i in 0..5u32 {
        mem.add_entry(
            "topic".to_string(),
            format!("v{i}"),
            AutoCategory::Pref,
            0.5,
        )
        .await
        .unwrap();
    }
    let entries = mem.load_entries().await.unwrap();
    assert_eq!(entries.len(), 1);
    assert!(
        (entries[0].confidence - 1.0).abs() < 1e-9,
        "confidence 应上限 1.0"
    );
}

#[tokio::test]
async fn add_entry_updates_category_on_dedup() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = make(tmp.path());
    mem.add_entry(
        "topic".to_string(),
        "v1".to_string(),
        AutoCategory::Pref,
        0.5,
    )
    .await
    .unwrap();
    mem.add_entry(
        "topic".to_string(),
        "v2".to_string(),
        AutoCategory::Decision,
        0.5,
    )
    .await
    .unwrap();
    let entries = mem.load_entries().await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].category,
        AutoCategory::Decision,
        "category 应被更新"
    );
    assert_eq!(entries[0].content, "v2", "content 应被更新");
}

#[tokio::test]
async fn load_rendered_multiple_entries_contains_all_categories() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = make(tmp.path());
    mem.add_entry(
        "correction-1".to_string(),
        "fix this".to_string(),
        AutoCategory::Correction,
        0.7,
    )
    .await
    .unwrap();
    mem.add_entry(
        "pitfall-1".to_string(),
        "avoid that".to_string(),
        AutoCategory::Pitfall,
        0.6,
    )
    .await
    .unwrap();
    mem.add_entry(
        "decision-1".to_string(),
        "use rust".to_string(),
        AutoCategory::Decision,
        0.9,
    )
    .await
    .unwrap();
    let rendered = mem.load_rendered().await.unwrap();
    assert!(rendered.contains("[correction] correction-1"));
    assert!(rendered.contains("[pitfall] pitfall-1"));
    assert!(rendered.contains("[decision] decision-1"));
}

#[tokio::test]
async fn clear_then_add_entry_works() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = make(tmp.path());
    mem.add_entry(
        "before".to_string(),
        "content".to_string(),
        AutoCategory::Pref,
        0.5,
    )
    .await
    .unwrap();
    assert_eq!(mem.load_entries().await.unwrap().len(), 1);

    mem.clear().await.unwrap();
    assert!(mem.load_entries().await.unwrap().is_empty());

    mem.add_entry(
        "after".to_string(),
        "new content".to_string(),
        AutoCategory::Decision,
        0.8,
    )
    .await
    .unwrap();
    let entries = mem.load_entries().await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].topic, "after");
    assert_eq!(entries[0].content, "new content");
}

#[tokio::test]
async fn load_rendered_caches_on_repeated_call() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = make(tmp.path());
    mem.add_entry(
        "topic".to_string(),
        "content".to_string(),
        AutoCategory::Pref,
        0.5,
    )
    .await
    .unwrap();
    let r1 = mem.load_rendered().await.unwrap();
    let r2 = mem.load_rendered().await.unwrap();
    assert_eq!(r1, r2);
}

#[test]
fn evict_until_fit_empty_no_panic() {
    let mut entries: Vec<AutoEntry> = Vec::new();
    evict_until_fit(&mut entries);
    assert!(entries.is_empty(), "expected empty: entries");
}

#[tokio::test]
async fn concurrent_saves_leave_consistent_file_pair() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = std::sync::Arc::new(make(tmp.path()));

    let mut handles = Vec::new();
    for i in 0..16u32 {
        let mem = std::sync::Arc::clone(&mem);
        handles.push(tokio::spawn(async move {
            mem.add_entry(
                format!("topic-{i}"),
                "content".to_string(),
                AutoCategory::Pref,
                0.5,
            )
            .await
        }));
    }
    for h in handles {
        h.await.unwrap().expect("add_entry 应成功");
    }

    let stored_entries = mem.load_entries().await.expect("SQLite entries readable");
    assert_eq!(stored_entries.len(), 16);
    assert!(
        !tmp.path().join(LEGACY_AUTO_FILE).exists(),
        "并发写入应全部落入 SQLite 单源，零 auto.md 磁盘双写"
    );
}

#[test]
fn is_instructional_case_insensitive_english() {
    assert!(minicoding_core::util::contains_directive(
        "ALWAYS USE cargo fmt"
    ));
    assert!(minicoding_core::util::contains_directive(
        "NEVER commit secrets"
    ));
    assert!(minicoding_core::util::contains_directive("MUST run tests"));
    assert!(minicoding_core::util::contains_directive(
        "DO NOT use unwrap"
    ));
    assert!(minicoding_core::util::contains_directive("DON'T panic"));
    assert!(minicoding_core::util::contains_directive(
        "SHOULD handle errors"
    ));
}

#[test]
fn is_instructional_skips_blank_lines() {
    assert!(!minicoding_core::util::contains_directive("\n\n  \n"));
    assert!(!minicoding_core::util::contains_directive("   "));
    assert!(!minicoding_core::util::contains_directive("\n\t\n"));
}

#[test]
fn is_instructional_detects_chinese_with_colon() {
    assert!(minicoding_core::util::contains_directive(
        "必须：完成所有测试"
    ));
    assert!(minicoding_core::util::contains_directive(
        "禁止：硬编码凭证"
    ));
    assert!(minicoding_core::util::contains_directive(
        "不得：使用 unwrap"
    ));
}

#[test]
fn render_multiple_entries_includes_all_topics() {
    let tmp = tempfile::tempdir().unwrap();
    let mem = make(tmp.path());
    let now = OffsetDateTime::now_utc();
    let entries = vec![
        AutoEntry {
            topic: "first".to_string(),
            content: "content-1".to_string(),
            confidence: 0.5,
            updated: now,
            category: AutoCategory::Pref,
            source: None,
        },
        AutoEntry {
            topic: "second".to_string(),
            content: "content-2".to_string(),
            confidence: 0.9,
            updated: now,
            category: AutoCategory::Decision,
            source: None,
        },
    ];
    let rendered = mem.render(&entries);
    assert!(rendered.contains("first"));
    assert!(rendered.contains("second"));
    assert!(rendered.contains("content-1"));
    assert!(rendered.contains("content-2"));
    assert!(rendered.contains("[pref]"));
    assert!(rendered.contains("[decision]"));
}

#[tokio::test]
async fn legacy_long_term_md_migrates_once_and_does_not_resurrect_after_clear() {
    let tmp = tempfile::tempdir().unwrap();
    let legacy_path = tmp.path().join(LEGACY_LONG_TERM_FILE);
    std::fs::write(&legacy_path, "Use SQLite WAL as single source of truth.\n").unwrap();

    let mem = make(tmp.path());
    let rendered = mem.load_rendered().await.unwrap();
    assert!(rendered.contains("long-term-legacy"));
    assert!(rendered.contains("Use SQLite WAL as single source of truth."));
    assert!(
        !legacy_path.exists(),
        "legacy long_term.md 迁移后应重命名为 .migrated"
    );
    assert!(tmp.path().join("long_term.md.migrated").exists());

    mem.clear().await.unwrap();
    let after_clear = mem.load_rendered().await.unwrap();
    assert!(
        after_clear.is_empty(),
        "clear 后不得从历史 long_term.md 复活"
    );
}
