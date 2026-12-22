//! 受保护路径与 `git.apply` 补丁策略规则（自 `builtin.rs` 拆分）。
//!
//! 负责：
//! - VCS 元数据目录（`.git`/`.hg`/`.svn`）识别；
//! - 项目约束文件（`AGENTS.md`/`CLAUDE.md`/`.cursorrules`/`.clinerules`）识别；
//! - Harness 目录（`.minicoding/`）与宿主机隐式执行配置（`.cargo/config*`/`.vscode/tasks.json`/
//!   `.github/workflows/*`/`.envrc`/`.pre-commit-config.yaml`）识别（防 Host-Side Handoff / 规则篡改）；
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

/// 判断路径是否位于项目级 Harness / 规则配置目录 `.minicoding/` 或 `.agents/` 内（含 hooks / mcp.json / rules / worktree-setup / recipes）。
#[must_use]
pub(crate) fn in_harness_config_dir(path: &str) -> bool {
    Utf8Path::new(path).components().any(|c| {
        let lower = c.as_str().to_ascii_lowercase();
        matches!(
            lower.trim_end_matches(['.', ' ']),
            ".minicoding" | ".agents"
        )
    })
}

/// 判断路径是否指向宿主机或 CI/IDE 会自动消费的隐式执行配置文件（防 Host-Side Handoff 攻击）。
///
/// 命中后写操作始终要求人工单次审批（`project_doc_options`，无 `AllowAlways`），
/// 即使处于 `Auto` 或 `BypassPermissions` 模式也不自动放行。
#[must_use]
pub(crate) fn targets_host_exec_config(path: &str) -> bool {
    let norm = path.trim().replace('\\', "/").to_ascii_lowercase();
    let comps: Vec<&str> = norm
        .split('/')
        .map(|s| s.trim_end_matches(['.', ' ']))
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if comps.is_empty() {
        return false;
    }
    let last = comps[comps.len() - 1];
    if matches!(
        last,
        ".envrc"
            | ".pre-commit-config.yaml"
            | ".pre-commit-config.yml"
            | ".gitmodules"
            | ".npmrc"
            | ".yarnrc.yml"
            | ".pypirc"
            | "pip.conf"
    ) {
        return true;
    }
    if comps.iter().any(|c| matches!(*c, ".husky" | ".direnv")) {
        return true;
    }
    for win in comps.windows(2) {
        if win[0] == ".cargo" && matches!(win[1], "config" | "config.toml") {
            return true;
        }
        if win[0] == ".vscode" && matches!(win[1], "tasks.json" | "settings.json") {
            return true;
        }
        if win[0] == ".github" && win[1] == "workflows" {
            return true;
        }
    }
    false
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
            "new file mode 120000" | "old file mode 120000" | "new mode 120000" | "old mode 120000"
        )
    }) {
        return true;
    }
    extract_patch_targets(patch)
        .iter()
        .any(|p| in_vcs_metadata(p))
}
