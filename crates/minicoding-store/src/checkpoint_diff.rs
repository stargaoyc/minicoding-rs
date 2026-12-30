//! Shadow Git 持久化工作区 Diff 与有界流式 Blob 读取（自 `checkpoint.rs` 拆分）。

use super::{capture_tree_sha, sanitized_git_command};
use camino::{Utf8Path, Utf8PathBuf};
use minicoding_core::journal::{DiffEntry, FileChange, JournalError};
use std::io::Read as _;
use std::process::Stdio;

/// 单次 Shadow Git diff 最多展示文件数（C-07 防超大变更撑爆响应）。
const MAX_DIFF_FILES: usize = 64;
/// 单文件 diff blob 读取上限（64 KiB，对齐 Web `/workspace/read` 截断上限）。
const MAX_DIFF_BLOB_BYTES: usize = 64 * 1024;

/// 有界流式读取 Shadow Git 对象内容（最多读取 `MAX_DIFF_BLOB_BYTES + 1` 字节后立即终止子进程），
/// 避免数百 MiB 二进制文件经 `.output()` 全量读入内存触发 OOM（C-07）；敏感路径按 C-04 脱敏。
pub(super) fn read_shadow_blob(repo_dir: &Utf8Path, spec: &str, rel_path: &Utf8Path) -> Vec<u8> {
    read_shadow_blob_capped(repo_dir, spec, rel_path, MAX_DIFF_BLOB_BYTES)
}

fn read_shadow_blob_capped(
    repo_dir: &Utf8Path,
    spec: &str,
    rel_path: &Utf8Path,
    max_bytes: usize,
) -> Vec<u8> {
    let mut cmd = sanitized_git_command();
    cmd.env("GIT_DIR", repo_dir.as_std_path())
        .args(["cat-file", "-p", spec])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return Vec::new();
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Vec::new();
    };
    let cap_plus_one = max_bytes.saturating_add(1);
    let mut buf = Vec::with_capacity(cap_plus_one.min(64 * 1024));
    let read_ok = stdout
        .take(cap_plus_one as u64)
        .read_to_end(&mut buf)
        .is_ok();
    let exceeded_cap = buf.len() > max_bytes;
    if exceeded_cap {
        buf.truncate(max_bytes);
        let _ = child.kill();
        let _ = child.wait();
    } else {
        let Ok(status) = child.wait() else {
            return Vec::new();
        };
        if !read_ok || !status.success() {
            return Vec::new();
        }
    }
    // C-04：对所有合法 UTF-8 文本 blob 与敏感路径文件统一脱敏（二进制文件保持原字节不破坏）。
    if let Ok(text) = std::str::from_utf8(&buf) {
        return minicoding_core::policy::redact(text).into_bytes();
    }
    if minicoding_core::policy::is_sensitive_path(rel_path) {
        let text = String::from_utf8_lossy(&buf);
        return minicoding_core::policy::redact(&text).into_bytes();
    }
    buf
}

/// 通过 Shadow Git `diff-tree` 对比会话初始检查点与当前工作区，产出跨重启持久化 `DiffEntry`。
pub(super) fn compute_shadow_diff(
    repo_dir: &Utf8Path,
    workdir: &Utf8Path,
    base_sha: &str,
    cp_count: usize,
) -> Result<Vec<DiffEntry>, JournalError> {
    if !repo_dir.join("HEAD").exists() {
        return Ok(Vec::new());
    }
    let head_sha = capture_tree_sha(repo_dir, workdir)?;
    if head_sha == base_sha {
        return Ok(Vec::new());
    }
    let out = sanitized_git_command()
        .env("GIT_DIR", repo_dir.as_std_path())
        .args([
            "diff-tree",
            "-r",
            "--raw",
            "-z",
            "--no-renames",
            base_sha,
            &head_sha,
        ])
        .output()
        .map_err(JournalError::Io)?;
    if !out.status.success() {
        return Err(JournalError::Io(std::io::Error::other(format!(
            "shadow git diff-tree failed: {}",
            minicoding_core::policy::redact(&String::from_utf8_lossy(&out.stderr))
        ))));
    }

    // `-z` 原始格式为成对 NUL 分隔项：`<meta status>\0<path>\0`
    let mut parts = out.stdout.split(|&b| b == 0).filter(|s| !s.is_empty());
    let mut files = Vec::new();
    while let (Some(meta_bytes), Some(path_bytes)) = (parts.next(), parts.next()) {
        if files.len() >= MAX_DIFF_FILES {
            break;
        }
        let meta_str = String::from_utf8_lossy(meta_bytes);
        let status = meta_str
            .split_whitespace()
            .last()
            .and_then(|s| s.chars().next())
            .unwrap_or('M');
        let Ok(rel_str) = std::str::from_utf8(path_bytes) else {
            continue;
        };
        let rel_path = Utf8PathBuf::from(rel_str);
        let change = match status {
            'A' => {
                let after = read_shadow_blob(repo_dir, &format!("{head_sha}:{rel_str}"), &rel_path);
                FileChange::Created {
                    path: rel_path,
                    content: after,
                }
            }
            'D' => {
                let before =
                    read_shadow_blob(repo_dir, &format!("{base_sha}:{rel_str}"), &rel_path);
                FileChange::Deleted {
                    path: rel_path,
                    content: before,
                }
            }
            _ => {
                let before =
                    read_shadow_blob(repo_dir, &format!("{base_sha}:{rel_str}"), &rel_path);
                let after = read_shadow_blob(repo_dir, &format!("{head_sha}:{rel_str}"), &rel_path);
                FileChange::Edited {
                    path: rel_path,
                    before,
                    after,
                }
            }
        };
        files.push(change);
    }

    if files.is_empty() {
        return Ok(Vec::new());
    }
    let short_base = &base_sha[..base_sha.len().min(7)];
    let short_head = &head_sha[..head_sha.len().min(7)];
    Ok(vec![DiffEntry {
        op_id: format!("checkpoint:{short_base}..{short_head}"),
        prompt_snippet: format!("Shadow Git workspace diff ({cp_count} checkpoint(s))"),
        files,
    }])
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn read_shadow_blob_streams_and_caps_large_objects() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(tmp.path().join("shadow")).expect("utf8");
        let wd = Utf8PathBuf::from_path_buf(tmp.path().join("work")).expect("utf8");
        std::fs::create_dir_all(wd.as_std_path()).expect("mkdir work");
        let payload = "X".repeat(128 * 1024);
        std::fs::write(wd.join("big.bin").as_std_path(), &payload).expect("write big");

        let sha = capture_tree_sha(&root, &wd).expect("capture");
        let data = read_shadow_blob_capped(
            &root,
            &format!("{sha}:big.bin"),
            Utf8Path::new("big.bin"),
            4096,
        );
        assert_eq!(
            data.len(),
            4096,
            "large blob must be capped at stream limit"
        );
        assert!(data.iter().all(|&b| b == b'X'));
    }

    #[test]
    fn read_shadow_blob_redacts_secrets_in_non_sensitive_source_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(tmp.path().join("shadow")).expect("utf8");
        let wd = Utf8PathBuf::from_path_buf(tmp.path().join("work")).expect("utf8");
        std::fs::create_dir_all(wd.as_std_path()).expect("mkdir work");
        let secret = "sk-1234567890abcdef1234567890abcdef";
        std::fs::write(
            wd.join("config.rs").as_std_path(),
            format!("const KEY: &str = \"{secret}\";\n"),
        )
        .expect("write config.rs");

        let sha = capture_tree_sha(&root, &wd).expect("capture");
        let data = read_shadow_blob(
            &root,
            &format!("{sha}:config.rs"),
            Utf8Path::new("config.rs"),
        );
        let text = String::from_utf8_lossy(&data);
        assert!(
            !text.contains(secret),
            "hardcoded secret in diff blob must be redacted: {text}"
        );
    }
}
