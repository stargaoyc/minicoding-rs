#![allow(clippy::pedantic)]

use super::*;
use camino::Utf8PathBuf;

fn utf8(dir: &std::path::Path) -> Utf8PathBuf {
    Utf8PathBuf::from_path_buf(dir.to_owned()).expect("tempdir path is UTF-8 on test env")
}

fn write(dir: &std::path::Path, name: &str, content: &str) {
    std::fs::write(dir.join(name), content).unwrap();
}

#[tokio::test]
async fn loads_single_level_agents_md() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "AGENTS.md", "# Root\nroot rules");

    let dir = utf8(tmp.path());
    let loader = ProjectDocLoaderImpl::new(dir.clone(), dir);
    let doc = loader.load().await.unwrap();
    assert!(doc.contains("root rules"));
    assert!(doc.contains("AGENTS.md"));
}

#[tokio::test]
async fn loads_hierarchical_with_separator_and_source() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write(root, "AGENTS.md", "root rules");
    let sub = root.join("pkg");
    std::fs::create_dir_all(&sub).unwrap();
    write(&sub, "CLAUDE.md", "sub rules");

    let loader = ProjectDocLoaderImpl::new(utf8(root), utf8(&sub));
    let doc = loader.load().await.unwrap();

    assert!(doc.contains("root rules"));
    assert!(doc.contains("sub rules"));
    assert!(doc.contains("\n---\n"));
    assert!(doc.contains("AGENTS.md"));
    assert!(doc.contains("CLAUDE.md"));
    assert!(doc.find("root rules").unwrap() < doc.find("sub rules").unwrap());
}

#[tokio::test]
async fn skips_empty_files() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "AGENTS.md", "   \n\t  ");

    let dir = utf8(tmp.path());
    let loader = ProjectDocLoaderImpl::new(dir.clone(), dir);
    let doc = loader.load().await.unwrap();
    assert!(doc.is_empty(), "expected empty: doc");
}

#[tokio::test]
async fn returns_empty_when_no_doc_found() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = utf8(tmp.path());
    let loader = ProjectDocLoaderImpl::new(dir.clone(), dir);
    let doc = loader.load().await.unwrap();
    assert!(doc.is_empty(), "expected empty: doc");
}

#[tokio::test]
async fn truncates_over_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let big = "x".repeat(200);
    write(tmp.path(), "AGENTS.md", &big);

    let dir = utf8(tmp.path());
    let loader = ProjectDocLoaderImpl::new(dir.clone(), dir).with_max_bytes(50);
    let doc = loader.load().await.unwrap();
    assert!(doc.ends_with("[... truncated]"));
    assert!(doc.len() < big.len());
}

#[tokio::test]
async fn no_truncation_under_limit() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "AGENTS.md", "short content");

    let dir = utf8(tmp.path());
    let loader = ProjectDocLoaderImpl::new(dir.clone(), dir).with_max_bytes(1024);
    let doc = loader.load().await.unwrap();
    assert!(!doc.contains("[... truncated]"));
}

#[tokio::test]
async fn skip_flag_returns_empty() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "AGENTS.md", "should not load");

    let dir = utf8(tmp.path());
    let loader = ProjectDocLoaderImpl::new(dir.clone(), dir).with_skip(true);
    let doc = loader.load().await.unwrap();
    assert!(doc.is_empty(), "expected empty: doc");
}

#[tokio::test]
async fn cwd_outside_repo_root_degrades_to_cwd_only() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write(root, "AGENTS.md", "root rules");
    let other = tempfile::tempdir().unwrap();
    write(other.path(), "AGENTS.md", "other rules");

    let loader = ProjectDocLoaderImpl::new(utf8(root), utf8(other.path()));
    let doc = loader.load().await.unwrap();
    assert!(doc.contains("other rules"));
    assert!(!doc.contains("root rules"));
}

#[tokio::test]
async fn fallback_to_claude_md_in_subdir() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write(root, "AGENTS.md", "root via agents");
    let sub = root.join("src");
    std::fs::create_dir_all(&sub).unwrap();
    write(&sub, "CLAUDE.md", "sub via claude");

    let loader = ProjectDocLoaderImpl::new(utf8(root), utf8(&sub));
    let doc = loader.load().await.unwrap();
    assert!(doc.contains("root via agents"));
    assert!(doc.contains("sub via claude"));
}

#[tokio::test]
async fn global_layer_is_prepended_with_source_marker() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "AGENTS.md", "project rules");
    let global_dir = tempfile::tempdir().unwrap();
    write(global_dir.path(), "AGENTS.md", "global rules");
    let global_path = Utf8PathBuf::from_path_buf(global_dir.path().join("AGENTS.md")).unwrap();

    let dir = utf8(tmp.path());
    let loader = ProjectDocLoaderImpl::new(dir.clone(), dir).with_global_layer(Some(global_path));
    for doc in [loader.load().await.unwrap(), loader.load_sync().unwrap()] {
        assert!(doc.contains("# source: <global>"), "应标注全局来源: {doc}");
        assert!(doc.contains("global rules"));
        assert!(doc.contains("project rules"));
        assert!(doc.find("global rules").unwrap() < doc.find("project rules").unwrap());
    }
}

#[tokio::test]
async fn no_global_layer_by_default() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "AGENTS.md", "project rules");
    let dir = utf8(tmp.path());
    let loader = ProjectDocLoaderImpl::new(dir.clone(), dir);
    let doc = loader.load().await.unwrap();
    assert!(!doc.contains("<global>"), "默认不启用全局层: {doc}");
}

#[tokio::test]
async fn unreadable_global_layer_degrades_gracefully() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "AGENTS.md", "project rules");
    let missing = Utf8PathBuf::from_path_buf(tmp.path().join("nope").join("AGENTS.md")).unwrap();
    let dir = utf8(tmp.path());
    let loader = ProjectDocLoaderImpl::new(dir.clone(), dir).with_global_layer(Some(missing));
    let doc = loader.load().await.unwrap();
    assert!(doc.contains("project rules"));
    assert!(!doc.contains("<global>"));
}

#[tokio::test]
async fn import_basic_expansion() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("docs")).unwrap();
    write(root, "AGENTS.md", "top\n@import docs/shared.md\ntail");
    write(&root.join("docs"), "shared.md", "shared rules 中文");

    let loader = ProjectDocLoaderImpl::new(utf8(root), utf8(root));
    let sync_doc = loader.load_sync().unwrap();
    let async_doc = loader.load().await.unwrap();
    for doc in [sync_doc, async_doc] {
        assert!(doc.contains("shared rules 中文"), "import 应展开: {doc}");
        assert!(
            doc.contains("top") && doc.contains("tail"),
            "宿主行保留: {doc}"
        );
        assert!(!doc.contains("@import"), "指令行不应残留: {doc}");
    }
}

#[tokio::test]
async fn import_cycle_is_detected() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "AGENTS.md", "a\n@import b.md");
    write(tmp.path(), "b.md", "b\n@import AGENTS.md");

    let loader = ProjectDocLoaderImpl::new(utf8(tmp.path()), utf8(tmp.path()));
    let sync_doc = loader.load_sync().unwrap();
    let async_doc = loader.load().await.unwrap();
    for doc in [sync_doc, async_doc] {
        assert!(doc.contains(IMPORT_SKIP_CYCLE), "环引用应标注: {doc}");
        assert!(
            doc.contains('a') && doc.contains('b'),
            "两层内容保留: {doc}"
        );
    }
}

#[tokio::test]
async fn import_depth_limit_enforced() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write(root, "AGENTS.md", "A\n@import b.md");
    write(root, "b.md", "B\n@import c.md");
    write(root, "c.md", "C\n@import d.md");
    write(root, "d.md", "D\n@import e.md");
    write(root, "e.md", "E");

    let loader = ProjectDocLoaderImpl::new(utf8(root), utf8(root));
    let sync_doc = loader.load_sync().unwrap();
    let async_doc = loader.load().await.unwrap();
    for doc in [sync_doc, async_doc] {
        assert!(
            doc.contains('A') && doc.contains('B') && doc.contains('C') && doc.contains('D'),
            "深度 3 层内全部展开: {doc}"
        );
        assert!(doc.contains(IMPORT_SKIP_DEPTH), "第 4 层应超深标注: {doc}");
        assert!(!doc.lines().any(|l| l == "E"), "E 不应被加载: {doc}");
    }
}

#[tokio::test]
async fn import_missing_target_marks_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "AGENTS.md", "@import ghost.md\nafter");

    let loader = ProjectDocLoaderImpl::new(utf8(tmp.path()), utf8(tmp.path()));
    let sync_doc = loader.load_sync().unwrap();
    let async_doc = loader.load().await.unwrap();
    for doc in [sync_doc, async_doc] {
        assert!(
            doc.contains("import skipped: not found"),
            "缺失目标应标注: {doc}"
        );
        assert!(doc.contains("after"));
    }
}

#[tokio::test]
async fn import_sensitive_env_file_is_blocked_sync_and_async() {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), ".env", "OPENAI_API_KEY=sk-top-secret-123456\n");
    write(tmp.path(), "AGENTS.md", "header\n@import .env\nfooter");

    let loader = ProjectDocLoaderImpl::new(utf8(tmp.path()), utf8(tmp.path()));
    for doc in [loader.load_sync().unwrap(), loader.load().await.unwrap()] {
        assert!(
            !doc.contains("sk-top-secret-123456"),
            "@import .env 不得泄露敏感文件内容: {doc}"
        );
        assert!(
            doc.contains(IMPORT_SKIP_SENSITIVE),
            "敏感文件应标注 IMPORT_SKIP_SENSITIVE: {doc}"
        );
    }
}

#[test]
fn expand_imports_relative_paths_resolve_against_current_file() {
    let tmp = tempfile::tempdir().unwrap();
    let sub = tmp.path().join("pkg");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("inner.md"), "inner\n@import sibling.md").unwrap();
    std::fs::write(sub.join("sibling.md"), "sibling content").unwrap();

    let inner = Utf8PathBuf::from_path_buf(sub.join("inner.md")).unwrap();
    let mut visited = HashSet::new();
    visited.insert(canonical_key(&inner));
    let base = Utf8PathBuf::from_path_buf(sub.parent().unwrap().to_path_buf()).unwrap();
    let mut remaining = MAX_IMPORTS;
    let out = expand_imports_sync(
        "@import sibling.md",
        inner.parent().unwrap(),
        0,
        &mut visited,
        &base,
        &mut remaining,
    );
    assert!(
        out.contains("sibling content"),
        "相对路径应基于当前文件目录: {out}"
    );
}

#[test]
fn import_outside_base_dir_skipped() {
    let root_dir = tempfile::tempdir().expect("root tempdir");
    let secret_dir = tempfile::tempdir().expect("secret tempdir");
    let root = Utf8PathBuf::from_path_buf(root_dir.path().to_path_buf()).unwrap();
    let secret = secret_dir.path().join("secret.txt");
    std::fs::write(&secret, "TOP-SECRET").expect("write secret");

    let mut visited = HashSet::new();
    let mut remaining = MAX_IMPORTS;
    let out = expand_imports_sync(
        &format!("@import {}", secret.to_string_lossy()),
        &root,
        0,
        &mut visited,
        &root,
        &mut remaining,
    );
    assert!(
        !out.contains("TOP-SECRET"),
        "绝对路径 import 不得越出 base_dir: {out}"
    );
    assert!(out.contains(IMPORT_SKIP_OUTSIDE), "越界应插入 skip 标注");

    let mut visited = HashSet::new();
    let mut remaining = MAX_IMPORTS;
    let out2 = expand_imports_sync(
        "@import ../secret.txt",
        &root,
        0,
        &mut visited,
        &root,
        &mut remaining,
    );
    assert!(
        !out2.contains("TOP-SECRET"),
        ".. 逃逸不得越出 base_dir: {out2}"
    );
}

#[test]
fn import_parent_escape_with_real_file_is_blocked() {
    let tmp = tempfile::tempdir().expect("tmpdir");
    let base = Utf8PathBuf::from_path_buf(tmp.path().join("repo")).unwrap();
    std::fs::create_dir_all(base.join("deep")).expect("create repo/deep");
    let secret_path = tmp.path().join("secret.txt");
    std::fs::write(&secret_path, "TOP-SECRET-REAL-FILE").expect("write secret");

    let mut visited = HashSet::new();
    let mut remaining = MAX_IMPORTS;
    let out = expand_imports_sync(
        "@import ../../secret.txt",
        &base.join("deep"),
        0,
        &mut visited,
        &base,
        &mut remaining,
    );
    assert!(
        !out.contains("TOP-SECRET-REAL-FILE"),
        "`..` 逃逸指向真实越界文件必须被拦截: {out}"
    );
    assert!(out.contains(IMPORT_SKIP_OUTSIDE), "越界应插入 skip 标注");
}

#[test]
fn import_symlink_escape_is_blocked() {
    #[cfg(unix)]
    {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let base = Utf8PathBuf::from_path_buf(tmp.path().join("repo")).unwrap();
        std::fs::create_dir_all(base.join("subdir")).expect("create repo/subdir");
        let secret_path = tmp.path().join("secret.txt");
        std::fs::write(&secret_path, "TOP-SECRET-SYMLINK").expect("write secret");
        std::os::unix::fs::symlink(tmp.path(), base.join("subdir").join("link"))
            .expect("create symlink");

        let mut visited = HashSet::new();
        let mut remaining = MAX_IMPORTS;
        let out = expand_imports_sync(
            "@import subdir/link/secret.txt",
            &base,
            0,
            &mut visited,
            &base,
            &mut remaining,
        );
        assert!(
            !out.contains("TOP-SECRET-SYMLINK"),
            "symlink 逃逸必须被拦截: {out}"
        );
        assert!(out.contains(IMPORT_SKIP_OUTSIDE), "越界应插入 skip 标注");
    }
}

#[test]
fn import_limit_enforced() {
    let tmp = tempfile::tempdir().expect("tmpdir");
    let base = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
    for i in 0..MAX_IMPORTS + 8 {
        std::fs::write(base.join(format!("f{i}.md")), format!("content{i}")).expect("write");
    }
    let mut lines = String::new();
    for i in 0..MAX_IMPORTS + 8 {
        use std::fmt::Write as _;
        writeln!(lines, "@import f{i}.md").expect("write line");
    }
    let mut visited = HashSet::new();
    let mut remaining = MAX_IMPORTS;
    let out = expand_imports_sync(&lines, &base, 0, &mut visited, &base, &mut remaining);
    assert!(out.contains("content0"));
    assert!(out.contains(format!("content{}", MAX_IMPORTS - 1).as_str()));
    assert!(!out.contains(format!("content{MAX_IMPORTS}").as_str()));
    assert!(out.contains(IMPORT_SKIP_LIMIT), "超限应插入 skip 标注");
}

#[cfg(unix)]
#[test]
fn nested_imports_work_when_base_dir_is_symlink() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().expect("tmpdir");
    let real = tmp.path().join("real");
    std::fs::create_dir_all(&real).expect("create real");
    let alias = tmp.path().join("alias");
    symlink(&real, &alias).expect("create alias symlink");

    std::fs::write(real.join("AGENTS.md"), "A\n@import b.md").expect("write agents");
    std::fs::write(real.join("b.md"), "B\n@import c.md").expect("write b");
    std::fs::write(real.join("c.md"), "C content").expect("write c");

    let alias_path = Utf8PathBuf::from_path_buf(alias).unwrap();
    let real_path = Utf8PathBuf::from_path_buf(real.clone()).unwrap();
    let mut visited = HashSet::new();
    visited.insert(canonical_key(&real_path.join("AGENTS.md")));
    let mut remaining = MAX_IMPORTS;
    let out = expand_imports_sync(
        &std::fs::read_to_string(real.join("AGENTS.md")).expect("read agents"),
        &real_path,
        0,
        &mut visited,
        &alias_path,
        &mut remaining,
    );
    assert!(
        out.contains('A') && out.contains('B') && out.contains("C content"),
        "symlink base 下递归 import 必须全部展开（不得误判越界）: {out}"
    );
    assert!(
        !out.contains(IMPORT_SKIP_OUTSIDE),
        "不得误标 OUTSIDE: {out}"
    );
    let mut visited3 = HashSet::new();
    visited3.insert(canonical_key(&real_path.join("AGENTS.md")));
    let mut remaining3 = MAX_IMPORTS;
    let cyc = expand_imports_sync(
        "@import AGENTS.md\n",
        &real_path,
        0,
        &mut visited3,
        &alias_path,
        &mut remaining3,
    );
    assert!(cyc.contains(IMPORT_SKIP_CYCLE), "环引用仍应检测: {cyc}");
}

#[tokio::test]
async fn project_doc_redacts_secrets_and_blocks_outside_symlink() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    let secret = "sk-1234567890abcdef1234567890abcdef";
    std::fs::write(
        repo.join("AGENTS.md"),
        format!("# Rules\nOPENAI_API_KEY={secret}\n"),
    )
    .expect("write AGENTS.md");
    let repo_utf8 = Utf8PathBuf::from_path_buf(repo.clone()).expect("utf8");
    let loader = ProjectDocLoaderImpl::new(repo_utf8.clone(), repo_utf8.clone());
    let sync_doc = loader.load_sync().expect("load_sync");
    let async_doc = loader.load().await.expect("load");
    assert!(sync_doc.contains("# Rules") && !sync_doc.contains(secret));
    assert!(async_doc.contains("# Rules") && !async_doc.contains(secret));

    #[cfg(unix)]
    {
        let outside = tmp.path().join("outside_secret.txt");
        std::fs::write(&outside, "TOP_SECRET_HOST_FILE").expect("write outside");
        let sub = repo.join("sub");
        std::fs::create_dir_all(&sub).expect("mkdir sub");
        std::os::unix::fs::symlink(&outside, sub.join("AGENTS.md")).expect("symlink");
        let sub_utf8 = Utf8PathBuf::from_path_buf(sub).expect("utf8");
        let l2 = ProjectDocLoaderImpl::new(repo_utf8, sub_utf8);
        let d_sync = l2.load_sync().expect("sync");
        let d_async = l2.load().await.expect("async");
        assert!(!d_sync.contains("TOP_SECRET_HOST_FILE"));
        assert!(!d_async.contains("TOP_SECRET_HOST_FILE"));
    }
}
