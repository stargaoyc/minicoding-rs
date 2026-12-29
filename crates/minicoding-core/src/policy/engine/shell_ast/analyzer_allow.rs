//! AST 驱动的只读命令、Auto Mode 安全开发命令与 `plan.exit` 预批准白名单判定（自 `analyzer.rs` 拆分）。

use super::super::ast::{Program, Word};
use super::super::parser::parse_program;
use super::tables::{READONLY_PATH_VERBS, READONLY_VERBS};
use super::{MAX_COMMAND_LEN, as_single_pure_simple_command, extract_command_text};
use minicoding_core::policy::PreApprovedPrompt;
use serde_json::Value;

/// 识别 Windows `dir` 的只读短开关（如 `/a`, `/b`, `/s`, `/w`, `/o:n`, `/a:-d`），避免误判为 Unix 绝对路径。
///
/// 仅对 `dir` 动词放行，且严格禁止含第二个 `/`、`\` 或 `..` 的参数，不削弱 Unix `/` 根路径拦截。
fn is_safe_windows_dir_switch(verb: &str, arg: &str) -> bool {
    if !verb.eq_ignore_ascii_case("dir") {
        return false;
    }
    let Some(rest) = arg.strip_prefix('/') else {
        return false;
    };
    if rest.is_empty() || rest.contains('/') || rest.contains('\\') || rest.contains("..") {
        return false;
    }
    let low = rest.to_ascii_lowercase();
    matches!(
        low.as_str(),
        "a" | "b" | "c" | "d" | "l" | "n" | "o" | "p" | "q" | "r" | "s" | "t" | "w" | "x" | "4"
    ) || low.starts_with("a:")
        || low.starts_with("o:")
        || low.starts_with("t:")
}

/// 检查只读文件命令的参数是否试图访问工作区外路径（绝对路径、`..`、`~`）或敏感凭证文件（C-03/C-04）。
///
/// 命中任一高风险路径特征时返回 `true`，调用方应拒绝免审批放行并回落至 `Ask`。
fn arg_targets_outside_or_sensitive(verb: &str, arg: &str) -> bool {
    let trimmed = arg.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || is_safe_windows_dir_switch(verb, trimmed) {
        return false;
    }
    let normalized = trimmed.replace('\\', "/");
    let has_drive = normalized.as_bytes().get(1) == Some(&b':');
    if normalized.starts_with('/')
        || normalized.starts_with('~')
        || has_drive
        || normalized.split('/').any(|seg| seg == "..")
    {
        return true;
    }
    crate::policy::is_sensitive_path(camino::Utf8Path::new(&normalized))
}

/// 同时检查 `Word::unquoted` 与去引号后的 `Word::raw`，防止 POSIX 词法器吞掉未加引号的 Windows 反斜杠
/// （如 `cat ..\.env`、`type \Windows\win.ini`、`cat .\.env`）绕过越界/敏感路径拦截。
fn word_targets_outside_or_sensitive(verb: &str, word: &Word) -> bool {
    let raw_trimmed = word.raw.trim_matches(|c| matches!(c, '"' | '\''));
    arg_targets_outside_or_sensitive(verb, &word.unquoted)
        || arg_targets_outside_or_sensitive(verb, raw_trimmed)
}

fn parse_pure_simple_command(command_text: &str) -> Option<Program> {
    if command_text.len() > MAX_COMMAND_LEN {
        return None;
    }
    let program = parse_program(command_text).ok()?;
    let cmd = as_single_pure_simple_command(&program)?;
    if !cmd.assignments.is_empty() || !cmd.redirects.is_empty() {
        return None;
    }
    if cmd.words.iter().any(|w| {
        w.has_dynamic_expansion || !w.substitutions.is_empty() || !w.process_subs.is_empty()
    }) {
        return None;
    }
    Some(program)
}

/// AST-driven conservative read-only / harmless command check (fail-closed on parse errors).
#[must_use]
pub(crate) fn is_harmless_command(tool: &str, input: &Value) -> bool {
    if tool != "shell.run" && tool != "shell.background" {
        return false;
    }
    let Some(command_text) = extract_command_text(input) else {
        return false;
    };
    let Some(program) = parse_pure_simple_command(&command_text) else {
        return false;
    };
    let Some(cmd) = as_single_pure_simple_command(&program) else {
        return false;
    };
    let Some(verb) = cmd.words.first().map(|w| w.unquoted.as_str()) else {
        return false;
    };
    if READONLY_VERBS.contains(&verb) {
        if READONLY_PATH_VERBS.contains(&verb)
            && cmd
                .words
                .iter()
                .skip(1)
                .any(|w| word_targets_outside_or_sensitive(verb, w))
        {
            return false;
        }
        return true;
    }
    if verb == "git" {
        let args: Vec<&str> = cmd
            .words
            .iter()
            .skip(1)
            .map(|w| w.unquoted.as_str())
            .collect();
        return is_harmless_git_command(&args);
    }
    false
}

/// Auto Mode 安全分类器（RFC-0009）：判定单条纯简单命令是否属于低风险本地构建/测试/格式化/Lint 命令。
///
/// 严格要求：
/// - 必须是单条无管道、无重定向、无变量展开/命令替换/进程替换的纯简单命令；
/// - 必须命中显式只读/本地验证白名单（`cargo check/test/clippy/fmt/build`、`pytest`、`ruff`、
///   `pnpm/npm test|lint|typecheck|build`、`go test/vet/build`、`git add/status/diff/log`）；
/// - 拒绝任何含 `--config`、`-c`、`--exec`、`--manifest-path`、`--rootdir`、URL 或越界/敏感路径的参数，未命中一律回退 `Ask`。
#[must_use]
pub(crate) fn is_safe_auto_dev_command(tool: &str, input: &Value) -> bool {
    if is_harmless_command(tool, input) {
        return true;
    }
    if tool != "shell.run" {
        return false;
    }
    let Some(command_text) = extract_command_text(input) else {
        return false;
    };
    let Some(program) = parse_pure_simple_command(&command_text) else {
        return false;
    };
    let Some(cmd) = as_single_pure_simple_command(&program) else {
        return false;
    };
    let words: Vec<&str> = cmd.words.iter().map(|w| w.unquoted.as_str()).collect();
    let Some((&verb, args)) = words.split_first() else {
        return false;
    };
    // 禁止包含绝对路径、父目录穿越、主目录展开、URL、敏感文件、配置覆盖或跨工作区目录切换参数
    // （同时校验 unquoted 与 raw 防止 Windows 反斜杠路径在 POSIX 词法解转义后绕过）。
    let has_unsafe_auto_arg = cmd.words.iter().skip(1).any(|w| {
        let a = w.unquoted.as_str();
        let raw_trimmed = w.raw.trim_matches(|c| matches!(c, '"' | '\''));
        let low = a.to_ascii_lowercase();
        let val_after_eq = a.split_once('=').map(|(_, v)| v);
        let raw_val_after_eq = raw_trimmed.split_once('=').map(|(_, v)| v);
        a.contains("://")
            || a.contains("..")
            || raw_trimmed.contains("..")
            || matches!(
                low.as_str(),
                "--config"
                    | "-c"
                    | "-o"
                    | "-w"
                    | "-e"
                    | "--exec"
                    | "--override-ini"
                    | "--rootdir"
                    | "--manifest-path"
                    | "--target-dir"
                    | "--prefix"
                    | "--dir"
                    | "--cwd"
                    | "--workspace-root"
            )
            || low.starts_with("--config=")
            || low.starts_with("--override-ini=")
            || low.starts_with("--rootdir=")
            || low.starts_with("--manifest-path=")
            || low.starts_with("--target-dir=")
            || low.starts_with("--prefix=")
            || low.starts_with("--dir=")
            || low.starts_with("--cwd=")
            || low.starts_with("--workspace-root=")
            || low.starts_with("--exec=")
            || word_targets_outside_or_sensitive(verb, w)
            || val_after_eq.is_some_and(|v| arg_targets_outside_or_sensitive(verb, v))
            || raw_val_after_eq.is_some_and(|v| arg_targets_outside_or_sensitive(verb, v))
    });
    if has_unsafe_auto_arg {
        return false;
    }
    match verb {
        "cargo" => matches!(
            args.first().copied(),
            Some("check" | "test" | "clippy" | "fmt" | "build" | "doc" | "metadata")
        ),
        "pytest" => true,
        "ruff" => matches!(args.first().copied(), Some("check" | "format")),
        "go" => matches!(
            args.first().copied(),
            Some("test" | "vet" | "build" | "fmt")
        ),
        "pnpm" | "npm" => match args {
            ["test" | "lint" | "typecheck" | "build", ..] => true,
            ["run", sub, ..] => matches!(*sub, "test" | "lint" | "typecheck" | "build" | "format"),
            _ => false,
        },
        "python" | "python3" => matches!(args, ["-m", "pytest" | "unittest", ..]),
        "git" => {
            matches!(args.first().copied(), Some("add")) && !args.iter().any(|a| a.starts_with('/'))
        }
        _ => false,
    }
}

/// 检查只读 `git` 子命令参数是否指向工作区外路径或敏感文件（含 `rev:path` 形态，如 `HEAD:.env`、`:credentials`）。
fn git_arg_targets_outside_or_sensitive(arg: &str) -> bool {
    let trimmed = arg.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return false;
    }
    if arg_targets_outside_or_sensitive("git", trimmed) {
        return true;
    }
    if let Some((_, path_part)) = trimmed.split_once(':')
        && arg_targets_outside_or_sensitive("git", path_part)
    {
        return true;
    }
    false
}

/// 判定 `git config` 查询键是否可能泄露凭证、token 或外部执行钩子配置。
fn git_config_key_is_sensitive(key: &str) -> bool {
    let low = key.trim().to_ascii_lowercase();
    [
        "credential",
        "token",
        "secret",
        "password",
        "passwd",
        "apikey",
        "api_key",
        "insteadof",
        "extraheader",
        "sshcommand",
        "fsmonitor",
        "hookspath",
    ]
    .iter()
    .any(|kw| low.contains(kw))
}

/// 严格校验只读 `git` 子命令参数：拒绝所有外部执行/写配置/跨目录 flag、敏感路径与写子操作。
fn is_harmless_git_command(args: &[&str]) -> bool {
    let Some(&sub) = args.first() else {
        return false;
    };
    let has_unsafe_git_flag = args.iter().any(|t| {
        *t == "--output"
            || t.starts_with("--output=")
            || *t == "--ext-diff"
            || *t == "--textconv"
            || *t == "--no-index"
            || *t == "-c"
            || *t == "-C"
            || *t == "--git-dir"
            || t.starts_with("--git-dir=")
            || *t == "--work-tree"
            || t.starts_with("--work-tree=")
            || *t == "--exec-path"
            || t.starts_with("--exec-path=")
            || t.starts_with("--config-env")
    });
    if has_unsafe_git_flag {
        return false;
    }
    let rest = &args[1..];
    match sub {
        "status" | "diff" | "log" | "show" => {
            !rest.iter().any(|a| git_arg_targets_outside_or_sensitive(a))
        }
        "branch" => rest.iter().all(|a| {
            matches!(
                *a,
                "-a" | "--all"
                    | "-r"
                    | "--remotes"
                    | "-v"
                    | "-vv"
                    | "--verbose"
                    | "--list"
                    | "--show-current"
                    | "--no-color"
                    | "--color"
            )
        }),
        "remote" => match rest {
            [] | ["-v" | "--verbose"] => true,
            ["show", target] => !target.contains("://") && !target.contains('@'),
            _ => false,
        },
        "config" => {
            let mut saw_read_flag = false;
            let mut saw_list = false;
            let mut saw_wide_scope = false;
            let mut positional: Vec<&str> = Vec::new();
            for a in rest {
                match *a {
                    "--list" | "-l" => {
                        saw_read_flag = true;
                        saw_list = true;
                    }
                    "--get" | "--get-all" | "--get-regexp" => {
                        saw_read_flag = true;
                    }
                    "--global" | "--system" => {
                        saw_wide_scope = true;
                    }
                    "--show-origin" | "--show-scope" | "--local" | "--null" | "-z" => {}
                    flag if flag.starts_with('-') => return false,
                    key => positional.push(key),
                }
            }
            if !saw_read_flag {
                return false;
            }
            if saw_list {
                positional.is_empty() && !saw_wide_scope
            } else {
                positional.len() == 1 && !git_config_key_is_sensitive(positional[0])
            }
        }
        _ => false,
    }
}

/// AST-driven pre-approved prompt matcher (`plan.exit` cache, strict single simple command).
#[must_use]
pub(crate) fn matches_pre_approved(
    tool: &str,
    input: &Value,
    allowed: &[PreApprovedPrompt],
) -> bool {
    if allowed.is_empty() {
        return false;
    }
    let Some(command_text) = extract_command_text(input) else {
        return false;
    };
    let Some(program) = parse_pure_simple_command(&command_text) else {
        return false;
    };
    let Some(cmd) = as_single_pure_simple_command(&program) else {
        return false;
    };
    let cmd_words: Vec<&str> = cmd.words.iter().map(|w| w.unquoted.as_str()).collect();
    allowed.iter().any(|p| {
        if p.tool != tool || p.prompt.is_empty() {
            return false;
        }
        let Ok(prompt_prog) = parse_program(&p.prompt) else {
            return false;
        };
        let Some(prompt_cmd) = as_single_pure_simple_command(&prompt_prog) else {
            return false;
        };
        if prompt_cmd.words.is_empty() {
            return false;
        }
        let prompt_words: Vec<&str> = prompt_cmd
            .words
            .iter()
            .map(|w| w.unquoted.as_str())
            .collect();
        cmd_words.len() >= prompt_words.len() && cmd_words[..prompt_words.len()] == prompt_words[..]
    })
}
