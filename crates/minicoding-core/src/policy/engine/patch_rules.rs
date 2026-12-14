//! 受保护路径与 `git.apply` 补丁策略规则（自 `builtin.rs` 拆分）。
//!
//! 负责：
//! - VCS 元数据目录（`.git`/`.hg`/`.svn`）识别；
//! - 项目约束文件（`AGENTS.md`/`CLAUDE.md`/`.cursorrules`/`.clinerules`）识别；
//! - unified diff 补丁目标提取与 symlink mode `120000` / VCS 黑名单拦截。

use camino::Utf8Path;
use serde_json::Value;

/// 判断路径组件是否位于受保护 VCS 元数据目录（忽略大小写与尾随点/空格）。
#[must_use]
pub(crate) fn in_vcs_metadata(path: &str) -> bool {
    Utf8Path::new(path).components().any(|c| {
        let lower = c.as_str().to_ascii_lowercase();
        let lower = lower.trim_end_matches(['.', ' ']);
        matches!(lower, ".git" | ".hg" | ".svn")
    })
}

/// 判断路径是否指向项目约束文件（忽略大小写与 Win32 尾随点/空格）。
#[must_use]
pub(crate) fn targets_project_doc(path: &str) -> bool {
    match Utf8Path::new(path).file_name() {
        Some(name) => matches!(
            name.to_ascii_lowercase().trim_end_matches(['.', ' ']),
            "agents.md" | "agents.override.md" | "claude.md" | ".cursorrules" | ".clinerules"
        ),
        None => false,
    }
}

/// 提取 unified diff 补丁中的所有目标路径。
#[must_use]
pub(crate) fn extract_patch_targets(patch: &str) -> Vec<String> {
    let mut targets = Vec::new();
    for line in patch.lines() {
        if let Some(rest) = line
            .strip_prefix("--- ")
            .or_else(|| line.strip_prefix("+++ "))
        {
            let raw = rest.trim().split('\t').next().unwrap_or("").trim();
            if !raw.is_empty() && raw != "/dev/null" {
                let rel = raw
                    .strip_prefix("a/")
                    .or_else(|| raw.strip_prefix("b/"))
                    .unwrap_or(raw);
                targets.push(rel.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("diff --git ") {
            for part in rest.split_whitespace().take(2) {
                let rel = part
                    .strip_prefix("a/")
                    .or_else(|| part.strip_prefix("b/"))
                    .unwrap_or(part);
                if !rel.is_empty() {
                    targets.push(rel.to_string());
                }
            }
        } else if let Some(rest) = line
            .strip_prefix("rename from ")
            .or_else(|| line.strip_prefix("rename to "))
            .or_else(|| line.strip_prefix("copy from "))
            .or_else(|| line.strip_prefix("copy to "))
        {
            let rel = rest.trim();
            if !rel.is_empty() {
                targets.push(rel.to_string());
            }
        }
    }
    targets
}

/// 判定 `git.apply` 补丁是否命中内置黑名单（修改 VCS 元数据或包含 symlink mode `120000`）。
#[must_use]
pub(crate) fn patch_hits_blacklist(input: &Value) -> bool {
    let Some(patch) = input.get("patch").and_then(|v| v.as_str()) else {
        return false;
    };
    if patch.lines().any(|l| {
        matches!(
            l.trim(),
            "new file mode 120000"
                | "old file mode 120000"
                | "new mode 120000"
                | "old mode 120000"
        )
    }) {
        return true;
    }
    extract_patch_targets(patch)
        .iter()
        .any(|p| in_vcs_metadata(p))
}
