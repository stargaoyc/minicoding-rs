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

/// 去除 Git unified diff 路径可能携带的外层双引号与 `a/`/`b/` 前缀。
fn strip_patch_quotes_and_prefix(raw: &str) -> String {
    let trimmed = raw.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed);
    let rel = unquoted
        .strip_prefix("a/")
        .or_else(|| unquoted.strip_prefix("b/"))
        .unwrap_or(unquoted);
    rel.to_string()
}

/// 切分 `diff --git <a_path> <b_path>` 行的两个路径 token（兼容双引号包裹的含空格路径）。
fn split_diff_git_pair(rest: &str) -> Vec<String> {
    let mut parts = Vec::with_capacity(2);
    let mut chars = rest.trim().chars().peekable();
    while parts.len() < 2 {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let Some(&first) = chars.peek() else {
            break;
        };
        let mut token = String::new();
        if first == '"' {
            token.push(chars.next().unwrap_or('"'));
            let mut escaped = false;
            for c in chars.by_ref() {
                token.push(c);
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    break;
                }
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                token.push(c);
                chars.next();
            }
        }
        if !token.is_empty() {
            parts.push(token);
        }
    }
    parts
}

/// 解析 unified diff hunk 头部 `@@ -old_start[,old_count] +new_start[,new_count] @@`，
/// 返回 `(old_count, new_count)`（省略 count 时按标准 diff 语义默认为 1）。
fn parse_hunk_header(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let end = rest.find(" @@")?;
    let range_spec = &rest[..end];
    let (old_part, new_part) = range_spec.split_once(" +")?;
    let parse_count = |part: &str| -> Option<usize> {
        if let Some((start, count)) = part.split_once(',') {
            let _ = start.parse::<usize>().ok()?;
            count.parse::<usize>().ok()
        } else {
            let _ = part.parse::<usize>().ok()?;
            Some(1)
        }
    };
    Some((parse_count(old_part)?, parse_count(new_part)?))
}

/// 过滤掉 unified diff 合法 hunk 正文行，仅返回文件头/元信息行（防删除 Markdown/SQL `-- "foo"` 或 `-- .git/config` 触发策略误报）。
///
/// 仅在已见合法文件头后才进入 hunk 计数；遇到非 hunk 前缀行或计数耗尽立即退出 hunk 并按文件头 fail-closed 检查。
fn patch_header_lines(patch: &str) -> Vec<&str> {
    let mut headers = Vec::new();
    let mut saw_file_header = false;
    let mut old_rem = 0usize;
    let mut new_rem = 0usize;
    for line in patch.lines() {
        if old_rem > 0 || new_rem > 0 {
            if (line.starts_with(' ') || line.is_empty()) && old_rem > 0 && new_rem > 0 {
                old_rem -= 1;
                new_rem -= 1;
                continue;
            }
            if line.starts_with('-') && old_rem > 0 {
                old_rem -= 1;
                continue;
            }
            if line.starts_with('+') && new_rem > 0 {
                new_rem -= 1;
                continue;
            }
            if line.starts_with("\\ ") {
                continue;
            }
            old_rem = 0;
            new_rem = 0;
        }
        if saw_file_header && let Some((oc, nc)) = parse_hunk_header(line) {
            old_rem = oc;
            new_rem = nc;
            continue;
        }
        if line.starts_with("diff --git ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("rename from ")
            || line.starts_with("rename to ")
            || line.starts_with("copy from ")
            || line.starts_with("copy to ")
        {
            saw_file_header = true;
        }
        headers.push(line);
    }
    headers
}

/// 提取 unified diff 补丁中的所有目标路径（自动剥离外层双引号与 `a/`/`b/` 前缀，跳过 hunk 正文防误报）。
#[must_use]
pub(crate) fn extract_patch_targets(patch: &str) -> Vec<String> {
    let mut targets = Vec::new();
    for line in patch_header_lines(patch) {
        if let Some(rest) = line
            .strip_prefix("--- ")
            .or_else(|| line.strip_prefix("+++ "))
        {
            let raw = rest.trim().split('\t').next().unwrap_or("").trim();
            if !raw.is_empty() && raw != "/dev/null" {
                targets.push(strip_patch_quotes_and_prefix(raw));
            }
        } else if let Some(rest) = line.strip_prefix("diff --git ") {
            for part in split_diff_git_pair(rest) {
                let rel = strip_patch_quotes_and_prefix(&part);
                if !rel.is_empty() {
                    targets.push(rel);
                }
            }
        } else if let Some(rest) = line
            .strip_prefix("rename from ")
            .or_else(|| line.strip_prefix("rename to "))
            .or_else(|| line.strip_prefix("copy from "))
            .or_else(|| line.strip_prefix("copy to "))
        {
            let rel = strip_patch_quotes_and_prefix(rest);
            if !rel.is_empty() {
                targets.push(rel);
            }
        }
    }
    targets
}

/// 检查补丁目标行是否包含 Git C-quoted 双引号或反斜杠转义（如 `"a/\056git/config"`），用于 L0 fail-closed 拦截。
fn patch_has_quoted_or_escaped_target(patch: &str) -> bool {
    for line in patch_header_lines(patch) {
        let candidate = if let Some(rest) = line
            .strip_prefix("--- ")
            .or_else(|| line.strip_prefix("+++ "))
        {
            Some(rest.trim().split('\t').next().unwrap_or("").trim())
        } else if let Some(rest) = line
            .strip_prefix("rename from ")
            .or_else(|| line.strip_prefix("rename to "))
            .or_else(|| line.strip_prefix("copy from "))
            .or_else(|| line.strip_prefix("copy to "))
        {
            Some(rest.trim())
        } else if let Some(rest) = line.strip_prefix("diff --git ") {
            if split_diff_git_pair(rest)
                .iter()
                .any(|p| p.starts_with('"') || p.contains('\\'))
            {
                return true;
            }
            None
        } else {
            None
        };
        if let Some(raw) = candidate
            && (raw.starts_with('"') || raw.contains('\\'))
        {
            return true;
        }
    }
    false
}

/// 判定 `git.apply` 补丁是否命中内置黑名单（修改 VCS 元数据、含 symlink mode `120000` 或 C-quoted/反斜杠转义路径）。
#[must_use]
pub(crate) fn patch_hits_blacklist(input: &Value) -> bool {
    let Some(patch) = input.get("patch").and_then(|v| v.as_str()) else {
        return false;
    };
    if patch_header_lines(patch).into_iter().any(|l| {
        matches!(
            l.trim(),
            "new file mode 120000"
                | "old file mode 120000"
                | "deleted file mode 120000"
                | "new mode 120000"
                | "old mode 120000"
                | "mode 120000"
        )
    }) {
        return true;
    }
    if patch_has_quoted_or_escaped_target(patch) {
        return true;
    }
    extract_patch_targets(patch)
        .iter()
        .any(|p| in_vcs_metadata(p))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn hunk_body_dashes_do_not_trigger_false_blacklist_or_target_extraction() {
        let patch = "\
diff --git a/docs/notes.sql b/docs/notes.sql
--- a/docs/notes.sql
+++ b/docs/notes.sql
@@ -1,3 +1,3 @@
 SELECT 1;
--- \"C:\\temp\\.git\\config\"
+++ ++ updated comment
 SELECT 2;
";
        let targets = extract_patch_targets(patch);
        assert!(targets.iter().all(|t| t == "docs/notes.sql"), "{targets:?}");
        assert!(
            !patch_hits_blacklist(&serde_json::json!({ "patch": patch })),
            "deleted SQL comment containing quotes/backslashes/.git inside hunk must not trigger L0 blacklist"
        );

        let real_attack = "\
diff --git a/ok.txt b/ok.txt
--- a/ok.txt
+++ b/ok.txt
@@ -1,1 +1,1 @@
-a
+b
--- \"a/\\056git/config\"
+++ \"b/\\056git/config\"
";
        assert!(
            patch_hits_blacklist(&serde_json::json!({ "patch": real_attack })),
            "real C-quoted VCS header outside hunk must still be blacklisted"
        );
    }
}
