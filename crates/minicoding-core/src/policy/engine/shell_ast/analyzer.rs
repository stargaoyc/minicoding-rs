//! Security analyzer walking the Shell AST for C-02/C-23 blacklists,
//! read-only harmless command checks, and `plan.exit` pre-approved prompt matching.

use super::super::patch_rules::{in_harness_config_dir, in_vcs_metadata, targets_project_doc};
use super::ast::{
    AndOrList, CommandNode, ListItem, Pipeline, Program, Redirect, RedirectOp, SimpleCommand, Word,
};
use super::lexer::{Token, tokenize};
use super::parser::parse_program;
use minicoding_core::policy::PreApprovedPrompt;
use serde_json::Value;

/// Maximum recursive `sh -c` / `eval` / `find -exec` unpacking depth (fail-closed on overflow).
const MAX_EVAL_DEPTH: usize = 8;

/// Maximum command length accepted by the Shell AST parser (fail-closed against parser `DoS`).
const MAX_COMMAND_LEN: usize = 64 * 1024;

const READONLY_VERBS: &[&str] = &[
    "ls", "cat", "head", "tail", "grep", "pwd", "echo", "date", "which", "wc", "uname", "whoami",
    "printf", "true", "false", "dir", "type", "help",
];

const WRITE_VERBS: &[&str] = &[
    "rm",
    "mv",
    "truncate",
    "dd",
    "unlink",
    "sed",
    "tee",
    "del",
    "erase",
    "rd",
    "rmdir",
    "move",
    "copy",
    "xcopy",
    "robocopy",
    "remove-item",
    "ri",
    "set-content",
    "sc",
    "out-file",
    "clear-content",
    "cli",
    "add-content",
    "ac",
    "new-item",
    "ni",
    "move-item",
    "mi",
    "copy-item",
    "cpi",
];

const WRAPPERS: &[&str] = &[
    "sudo", "doas", "env", "xargs", "nice", "nohup", "command", "busybox", "timeout", "nproc",
    "ionice",
];

const WRAPPER_VALUE_FLAGS: &[&str] = &[
    "-u", "-g", "-n", "-s", "-k", "-c", "-p", "-C", "-I", "-J", "-L", "-P", "-d", "-E", "-a",
];

const SHELL_BINARIES: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "ash"];

const INTERPRETER_BINARIES: &[&str] = &[
    "perl",
    "python",
    "python3",
    "ruby",
    "node",
    "php",
    "lua",
    "pwsh",
    "powershell",
];

const ROOT_TARGETS: &[&str] = &[
    "/", "/*", "/usr", "/etc", "/var", "/bin", "/sbin", "/lib", "/lib64", "/boot", "/sys", "/proc",
    "/dev", "//", "$home", "${home}", "~", "$pwd", "${pwd}", "..", "/..", ".",
];

/// Extract command text from tool input (`command` or `cmd`).
#[must_use]
pub(crate) fn extract_command_text(input: &Value) -> Option<String> {
    input
        .get("command")
        .or_else(|| input.get("cmd"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

const READONLY_PATH_VERBS: &[&str] = &["ls", "cat", "head", "tail", "grep", "wc", "dir", "type"];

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

/// AST-driven conservative read-only / harmless command check (fail-closed on parse errors).
#[must_use]
pub(crate) fn is_harmless_command(tool: &str, input: &Value) -> bool {
    if tool != "shell.run" && tool != "shell.background" {
        return false;
    }
    let Some(command_text) = extract_command_text(input) else {
        return false;
    };
    if command_text.len() > MAX_COMMAND_LEN {
        return false;
    }
    let Ok(program) = parse_program(&command_text) else {
        return false;
    };
    let Some(cmd) = as_single_pure_simple_command(&program) else {
        return false;
    };
    if !cmd.assignments.is_empty() || !cmd.redirects.is_empty() {
        return false;
    }
    if cmd.words.iter().any(|w| {
        w.has_dynamic_expansion || !w.substitutions.is_empty() || !w.process_subs.is_empty()
    }) {
        return false;
    }
    let Some(verb) = cmd.words.first().map(|w| w.unquoted.as_str()) else {
        return false;
    };
    if READONLY_VERBS.contains(&verb) {
        if READONLY_PATH_VERBS.contains(&verb)
            && cmd
                .words
                .iter()
                .skip(1)
                .any(|w| arg_targets_outside_or_sensitive(verb, &w.unquoted))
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
/// - 拒绝任何含 `--config`、`-c`、`--exec`、`eval`、URL 或越界路径的参数，未命中一律回退 `Ask`。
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
    if command_text.len() > MAX_COMMAND_LEN {
        return false;
    }
    let Ok(program) = parse_program(&command_text) else {
        return false;
    };
    let Some(cmd) = as_single_pure_simple_command(&program) else {
        return false;
    };
    if !cmd.assignments.is_empty() || !cmd.redirects.is_empty() {
        return false;
    }
    if cmd.words.iter().any(|w| {
        w.has_dynamic_expansion || !w.substitutions.is_empty() || !w.process_subs.is_empty()
    }) {
        return false;
    }
    let words: Vec<&str> = cmd.words.iter().map(|w| w.unquoted.as_str()).collect();
    let Some((&verb, args)) = words.split_first() else {
        return false;
    };
    // 禁止包含绝对路径、父目录穿越、URL 或外部配置覆盖
    if args.iter().any(|a| {
        a.contains("://")
            || a.contains("..")
            || *a == "--config"
            || a.starts_with("--config=")
            || *a == "-c"
            || *a == "-C"
    }) {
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

/// 严格校验只读 `git` 子命令参数：拒绝所有外部执行/写配置/跨目录 flag 及写子操作。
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
        "status" | "diff" | "log" | "show" => true,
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
            let mut positional = 0usize;
            for a in rest {
                match *a {
                    "--list" | "-l" => {
                        saw_read_flag = true;
                        saw_list = true;
                    }
                    "--get" | "--get-all" | "--get-regexp" => {
                        saw_read_flag = true;
                    }
                    "--show-origin" | "--show-scope" | "--local" | "--global" | "--system"
                    | "--null" | "-z" => {}
                    flag if flag.starts_with('-') => return false,
                    _ => positional += 1,
                }
            }
            if !saw_read_flag {
                return false;
            }
            if saw_list {
                positional == 0
            } else {
                positional == 1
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
    if command_text.len() > MAX_COMMAND_LEN {
        return false;
    }
    let Ok(program) = parse_program(&command_text) else {
        return false;
    };
    let Some(cmd) = as_single_pure_simple_command(&program) else {
        return false;
    };
    if !cmd.assignments.is_empty() || !cmd.redirects.is_empty() {
        return false;
    }
    if cmd
        .words
        .iter()
        .any(|w| !w.substitutions.is_empty() || !w.process_subs.is_empty())
    {
        return false;
    }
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

/// AST-driven L0 shell blacklist check (C-02 dangerous primitives + C-23 protected targets).
#[must_use]
pub(crate) fn shell_hits_blacklist(input: &Value) -> bool {
    let Some(cmd) = extract_command_text(input) else {
        return false;
    };
    analyze_command_text(&cmd, 0)
}

fn analyze_command_text(cmd: &str, eval_depth: usize) -> bool {
    if eval_depth > MAX_EVAL_DEPTH || cmd.len() > MAX_COMMAND_LEN {
        return true; // fail-closed on deep nesting or oversized input
    }
    // Fast-path signature for classic compact fork-bomb definitions even if malformed.
    let compact: String = cmd.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.contains(":(){") {
        return true;
    }

    match parse_program(cmd) {
        Ok(program) => program_hits_blacklist(&program, eval_depth),
        Err(_) => malformed_command_fallback_blacklist(cmd),
    }
}

fn as_single_pure_simple_command(program: &Program) -> Option<&SimpleCommand> {
    if program.statements.len() != 1 {
        return None;
    }
    let ListItem::AndOr(and_or) = &program.statements[0] else {
        return None;
    };
    if !and_or.rest.is_empty() {
        return None;
    }
    let pipeline = &and_or.first;
    if pipeline.negated || pipeline.commands.len() != 1 {
        return None;
    }
    match &pipeline.commands[0] {
        CommandNode::Simple(simple) => Some(simple),
        _ => None,
    }
}

fn program_hits_blacklist(program: &Program, eval_depth: usize) -> bool {
    program.statements.iter().any(|item| match item {
        ListItem::AndOr(list) | ListItem::Background(list) => {
            and_or_hits_blacklist(list, eval_depth)
        }
    })
}

fn and_or_hits_blacklist(list: &AndOrList, eval_depth: usize) -> bool {
    if pipeline_hits_blacklist(&list.first, eval_depth) {
        return true;
    }
    list.rest
        .iter()
        .any(|(_, p)| pipeline_hits_blacklist(p, eval_depth))
}

fn pipeline_hits_blacklist(pipeline: &Pipeline, eval_depth: usize) -> bool {
    if pipeline_is_remote_script_exec(pipeline)
        || pipeline_feeds_payload_to_shell(pipeline, eval_depth)
    {
        return true;
    }
    pipeline
        .commands
        .iter()
        .any(|node| command_hits_blacklist(node, eval_depth))
}

fn command_hits_blacklist(node: &CommandNode, eval_depth: usize) -> bool {
    match node {
        CommandNode::Simple(simple) => simple_hits_blacklist(simple, eval_depth),
        CommandNode::Subshell(prog) | CommandNode::BraceGroup(prog) => {
            program_hits_blacklist(prog, eval_depth)
        }
        CommandNode::FunctionDef { name, body } => {
            function_is_fork_bomb(name, body) || command_hits_blacklist(body, eval_depth)
        }
        CommandNode::Compound {
            body, redirects, ..
        } => {
            redirects
                .iter()
                .any(|r| redirect_hits_blacklist(r, eval_depth))
                || body.iter().any(|p| program_hits_blacklist(p, eval_depth))
        }
    }
}

fn word_subtrees_hit_blacklist(word: &Word, eval_depth: usize) -> bool {
    word.substitutions
        .iter()
        .any(|p| program_hits_blacklist(p, eval_depth))
        || word
            .process_subs
            .iter()
            .any(|(_, p)| program_hits_blacklist(p, eval_depth))
}

fn redirect_hits_blacklist(redir: &Redirect, eval_depth: usize) -> bool {
    if word_subtrees_hit_blacklist(&redir.target, eval_depth) {
        return true;
    }
    if redir.op.writes_file() {
        let target = redir.target.unquoted.as_str();
        if targets_project_doc(target) || in_vcs_metadata(target) || in_harness_config_dir(target) {
            return true;
        }
    }
    false
}

fn simple_hits_blacklist(cmd: &SimpleCommand, eval_depth: usize) -> bool {
    if eval_depth > MAX_EVAL_DEPTH {
        return true;
    }
    if cmd
        .assignments
        .iter()
        .any(|(_, w)| word_subtrees_hit_blacklist(w, eval_depth))
        || cmd
            .redirects
            .iter()
            .any(|r| redirect_hits_blacklist(r, eval_depth))
        || cmd
            .words
            .iter()
            .any(|w| word_subtrees_hit_blacklist(w, eval_depth))
    {
        return true;
    }
    if cmd.words.is_empty() {
        return false;
    }
    if process_sub_fetches_remote(cmd) {
        return true;
    }

    let lowered: Vec<String> = cmd
        .words
        .iter()
        .map(|w| w.unquoted.to_ascii_lowercase())
        .collect();
    let raw_words: Vec<String> = cmd.words.iter().map(|w| w.unquoted.clone()).collect();

    let start = strip_wrapper_prefix(&lowered);
    let verb_idx = lowered
        .iter()
        .enumerate()
        .skip(start)
        .find(|(_, t)| !t.starts_with('-'))
        .map_or(start, |(i, _)| i);
    let verb = lowered.get(verb_idx).map_or_default(String::as_str);
    let verb_base = verb.rsplit('/').next().unwrap_or(verb);

    if SHELL_BINARIES.contains(&verb_base)
        && let Some(c_pos) = lowered
            .iter()
            .enumerate()
            .skip(verb_idx + 1)
            .find(|(_, t)| is_shell_c_flag(t))
            .map(|(i, _)| i)
        && let Some(payload) = raw_words.get(c_pos + 1)
    {
        return analyze_command_text(payload, eval_depth + 1);
    }
    if verb_base == "eval" && verb_idx + 1 < raw_words.len() {
        let joined = raw_words[verb_idx + 1..].join(" ");
        return analyze_command_text(&joined, eval_depth + 1);
    }
    if INTERPRETER_BINARIES.contains(&verb_base)
        && inline_interpreter_args_dangerous(verb_base, &lowered[verb_idx + 1..])
    {
        return true;
    }
    if here_string_hits_blacklist(verb_base, &cmd.redirects, eval_depth) {
        return true;
    }
    if verb_base == "find" && find_args_hit_blacklist(&cmd.words[verb_idx + 1..], eval_depth) {
        return true;
    }
    if dangerous_tokens_match(verb_base, &lowered[verb_idx..]) {
        return true;
    }
    write_verb_targets_protected(
        verb_base,
        &lowered[verb_idx + 1..],
        &raw_words[verb_idx + 1..],
    )
}

fn process_sub_fetches_remote(cmd: &SimpleCommand) -> bool {
    let head_lower = cmd.words[0].unquoted.to_ascii_lowercase();
    let head_base = head_lower.rsplit('/').next().unwrap_or(&head_lower);
    (SHELL_BINARIES.contains(&head_base)
        || INTERPRETER_BINARIES.contains(&head_base)
        || matches!(head_base, "source" | "."))
        && cmd
            .words
            .iter()
            .skip(1)
            .flat_map(|w| w.process_subs.iter())
            .any(|(_, sub_prog)| program_invokes_fetcher(sub_prog))
}

fn write_verb_targets_protected(
    verb_base: &str,
    lowered_args: &[String],
    raw_args: &[String],
) -> bool {
    let verb_writes = match verb_base {
        "sed" => lowered_args
            .iter()
            .any(|t| t == "-i" || t.starts_with("-i") || t == "--in-place"),
        v => WRITE_VERBS.contains(&v),
    };
    if !verb_writes {
        return false;
    }
    raw_args.iter().any(|raw_arg| {
        let param_target = raw_arg
            .strip_prefix("of==")
            .or_else(|| raw_arg.strip_prefix("of="))
            .unwrap_or("");
        targets_project_doc(raw_arg)
            || in_vcs_metadata(raw_arg)
            || in_harness_config_dir(raw_arg)
            || (!param_target.is_empty()
                && (targets_project_doc(param_target)
                    || in_vcs_metadata(param_target)
                    || in_harness_config_dir(param_target)))
    })
}

/// Check if a `FunctionDef` recursively invokes itself in a backgrounded pipeline (fork bomb).
fn function_is_fork_bomb(func_name: &str, body: &CommandNode) -> bool {
    fn visit_prog(prog: &Program, name: &str, in_bg: bool) -> bool {
        prog.statements.iter().any(|item| match item {
            ListItem::Background(list) => visit_and_or(list, name, true),
            ListItem::AndOr(list) => visit_and_or(list, name, in_bg),
        })
    }
    fn visit_and_or(list: &AndOrList, name: &str, in_bg: bool) -> bool {
        visit_pipe(&list.first, name, in_bg)
            || list.rest.iter().any(|(_, p)| visit_pipe(p, name, in_bg))
    }
    fn visit_pipe(pipe: &Pipeline, name: &str, in_bg: bool) -> bool {
        if in_bg && pipe.commands.len() >= 2 {
            let self_calls = pipe
                .commands
                .iter()
                .filter(|c| {
                    matches!(c, CommandNode::Simple(s) if s.words.first().is_some_and(|w| w.unquoted == name))
                })
                .count();
            if self_calls >= 2 {
                return true;
            }
        }
        pipe.commands
            .iter()
            .any(|node| visit_node(node, name, in_bg))
    }
    fn visit_node(node: &CommandNode, name: &str, in_bg: bool) -> bool {
        match node {
            CommandNode::Subshell(p) | CommandNode::BraceGroup(p) => visit_prog(p, name, in_bg),
            CommandNode::Compound { body, .. } => body.iter().any(|p| visit_prog(p, name, in_bg)),
            CommandNode::FunctionDef { body, .. } => visit_node(body, name, in_bg),
            CommandNode::Simple(_) => false,
        }
    }
    visit_node(body, func_name, false)
}

fn here_string_hits_blacklist(verb_base: &str, redirects: &[Redirect], eval_depth: usize) -> bool {
    let is_shell = SHELL_BINARIES.contains(&verb_base);
    let is_interpreter = INTERPRETER_BINARIES.contains(&verb_base);
    if !is_shell && !is_interpreter {
        return false;
    }
    for redir in redirects {
        if redir.op == RedirectOp::HereStr {
            let payload = redir.target.unquoted.as_str();
            if is_shell && analyze_command_text(payload, eval_depth + 1) {
                return true;
            }
            if is_interpreter && code_snippet_is_dangerous(&payload.to_ascii_lowercase()) {
                return true;
            }
        }
    }
    false
}

const DECODER_BINARIES: &[&str] = &[
    "base64", "base32", "xxd", "od", "rev", "openssl", "gzip", "gunzip", "zcat", "xz", "bzip2",
    "bzcat", "unxz",
];

fn pipeline_feeds_payload_to_shell(pipeline: &Pipeline, eval_depth: usize) -> bool {
    if pipeline.commands.len() < 2 {
        return false;
    }
    let mut payloads: Vec<String> = Vec::new();
    let mut saw_decoder = false;
    for node in &pipeline.commands {
        let CommandNode::Simple(simple) = node else {
            continue;
        };
        let lowered: Vec<String> = simple
            .words
            .iter()
            .map(|w| w.unquoted.to_ascii_lowercase())
            .collect();
        let start = strip_wrapper_prefix(&lowered);
        let Some(verb) = lowered.get(start).map(String::as_str) else {
            continue;
        };
        let base = verb.rsplit('/').next().unwrap_or(verb);

        if DECODER_BINARIES.contains(&base) {
            saw_decoder = true;
            continue;
        }

        if matches!(base, "echo" | "printf") {
            let mut arg_idx = start + 1;
            if base == "echo" {
                while arg_idx < lowered.len()
                    && lowered[arg_idx].starts_with('-')
                    && lowered[arg_idx].len() > 1
                    && lowered[arg_idx][1..]
                        .chars()
                        .all(|c| matches!(c, 'n' | 'e' | 'E'))
                {
                    arg_idx += 1;
                }
            }
            if arg_idx < simple.words.len() {
                let joined = simple.words[arg_idx..]
                    .iter()
                    .map(|w| w.unquoted.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                payloads.push(joined);
            }
            continue;
        }
        if base == "cat" {
            for r in &simple.redirects {
                if r.op == RedirectOp::HereStr {
                    payloads.push(r.target.unquoted.clone());
                }
            }
            continue;
        }

        // 任何经解码/解压管道（如 `base64 -d | sh` / `xxd -r | bash`）送入 shell 或解释器的混淆执行，
        // 均按 L0 fail-closed 直接拦截（防范 CVE-2026-1337 编码绕过）。
        if saw_decoder
            && (SHELL_BINARIES.contains(&base)
                || (INTERPRETER_BINARIES.contains(&base) && lowered.len() == start + 1))
        {
            return true;
        }

        if payloads.is_empty() {
            continue;
        }
        if SHELL_BINARIES.contains(&base) {
            if payloads
                .iter()
                .any(|p| analyze_command_text(p, eval_depth + 1))
            {
                return true;
            }
        } else if INTERPRETER_BINARIES.contains(&base)
            && lowered.len() == start + 1
            && payloads
                .iter()
                .any(|p| code_snippet_is_dangerous(&p.to_ascii_lowercase()))
        {
            return true;
        }
    }
    false
}

fn pipeline_is_remote_script_exec(pipeline: &Pipeline) -> bool {
    if pipeline.commands.len() < 2 {
        return false;
    }
    let mut saw_fetcher = false;
    for node in &pipeline.commands {
        if command_invokes_fetcher(node) {
            saw_fetcher = true;
            continue;
        }
        if !saw_fetcher {
            continue;
        }
        if let CommandNode::Simple(simple) = node {
            let lowered: Vec<String> = simple
                .words
                .iter()
                .map(|w| w.unquoted.to_ascii_lowercase())
                .collect();
            let start = strip_wrapper_prefix(&lowered);
            if let Some(verb) = lowered.get(start).map(String::as_str) {
                let base = verb.rsplit('/').next().unwrap_or(verb);
                if SHELL_BINARIES.contains(&base) {
                    return true;
                }
                // Bare interpreter reading stdin (no script path arg)
                if INTERPRETER_BINARIES.contains(&base) && lowered.len() == start + 1 {
                    return true;
                }
            }
        }
    }
    false
}

fn program_invokes_fetcher(prog: &Program) -> bool {
    prog.statements.iter().any(|item| match item {
        ListItem::AndOr(list) | ListItem::Background(list) => {
            list.first.commands.iter().any(command_invokes_fetcher)
                || list
                    .rest
                    .iter()
                    .any(|(_, p)| p.commands.iter().any(command_invokes_fetcher))
        }
    })
}

fn command_invokes_fetcher(node: &CommandNode) -> bool {
    match node {
        CommandNode::Simple(simple) => {
            let lowered: Vec<String> = simple
                .words
                .iter()
                .map(|w| w.unquoted.to_ascii_lowercase())
                .collect();
            let start = strip_wrapper_prefix(&lowered);
            lowered.get(start).is_some_and(|w| {
                let base = w.rsplit('/').next().unwrap_or(w);
                matches!(base, "curl" | "wget")
            })
        }
        CommandNode::Subshell(p) | CommandNode::BraceGroup(p) => program_invokes_fetcher(p),
        CommandNode::Compound { body, .. } => body.iter().any(program_invokes_fetcher),
        CommandNode::FunctionDef { body, .. } => command_invokes_fetcher(body),
    }
}

fn is_shell_c_flag(token: &str) -> bool {
    token == "-c"
        || (token.starts_with('-')
            && !token.starts_with("--")
            && token.len() > 1
            && token[1..].contains('c')
            && token[1..]
                .chars()
                .all(|c| matches!(c, 'c' | 'l' | 'i' | 'e' | 'u' | 'x' | 's')))
}

fn code_snippet_is_dangerous(code: &str) -> bool {
    code.contains("rm -rf")
        || code.contains("rm -fr")
        || code.contains("shutil.rmtree")
        || code.contains("os.remove")
        || code.contains("mkfs")
        || code.contains("of=/dev/")
        || code.contains("system(")
        || code.contains("subprocess.call")
        || code.contains("subprocess.run")
        || code.contains("os.system")
        || code.contains("agents.md")
        || code.contains("claude.md")
        || code.contains(".git/")
        || code.contains(".minicoding/")
}

fn inline_interpreter_args_dangerous(verb_base: &str, args: &[String]) -> bool {
    const INLINE_FLAGS: &[&str] = &["-e", "-c", "-pe", "-ne", "-command", "--command"];
    let is_powershell = matches!(verb_base, "pwsh" | "powershell" | "powershell.exe");
    for (idx, arg) in args.iter().enumerate() {
        // PowerShell Base64 编码命令（-enc / -encodedcommand / -ec）直接绕过静态审计，L0 fail-closed 拦截。
        if is_powershell && matches!(arg.as_str(), "-enc" | "-encodedcommand" | "-ec" | "-e") {
            return true;
        }
        if INLINE_FLAGS.contains(&arg.as_str())
            && let Some(code) = args.get(idx + 1)
            && code_snippet_is_dangerous(code)
        {
            return true;
        }
    }
    false
}

fn strip_wrapper_prefix(tokens: &[String]) -> usize {
    let mut idx = 0usize;
    while idx < tokens.len() {
        let cur = tokens[idx].as_str();
        let base = cur.rsplit('/').next().unwrap_or(cur);
        if WRAPPERS.contains(&base) {
            idx += 1;
            while idx < tokens.len() {
                let arg = tokens[idx].as_str();
                if (base == "env" && arg.contains('=') && !arg.starts_with('-'))
                    || (base == "timeout" && arg.chars().next().is_some_and(|c| c.is_ascii_digit()))
                    || (base == "xargs"
                        && (arg.starts_with("-i")
                            || arg.starts_with("-j")
                            || arg.starts_with("--replace")))
                {
                    idx += 1;
                } else if WRAPPER_VALUE_FLAGS.contains(&arg) {
                    idx = (idx + 2).min(tokens.len());
                } else if arg.starts_with('-') && arg != "--" {
                    idx += 1;
                } else if arg == "--" {
                    idx += 1;
                    break;
                } else {
                    break;
                }
            }
        } else {
            break;
        }
    }
    idx
}

fn find_args_hit_blacklist(arg_words: &[Word], eval_depth: usize) -> bool {
    let mut i = 0usize;
    let mut has_delete = false;
    while i < arg_words.len() {
        let arg = arg_words[i].unquoted.to_ascii_lowercase();
        match arg.as_str() {
            "-exec" | "-execdir" | "-ok" | "-okdir" => {
                let start = i + 1;
                let mut end = start;
                while end < arg_words.len()
                    && arg_words[end].unquoted != ";"
                    && arg_words[end].unquoted != "+"
                {
                    end += 1;
                }
                if start < end {
                    let sub_cmd = SimpleCommand {
                        assignments: Vec::new(),
                        words: arg_words[start..end].to_vec(),
                        redirects: Vec::new(),
                    };
                    if simple_hits_blacklist(&sub_cmd, eval_depth + 1) {
                        return true;
                    }
                }
                i = end.saturating_add(1);
            }
            "-delete" => {
                has_delete = true;
                i += 1;
            }
            "-fprintf" | "-fprint" | "-fprint0" | "-fls" => {
                if let Some(target) = arg_words.get(i + 1)
                    && (targets_project_doc(&target.unquoted)
                        || in_vcs_metadata(&target.unquoted)
                        || in_harness_config_dir(&target.unquoted))
                {
                    return true;
                }
                i += 2;
            }
            _ => {
                i += 1;
            }
        }
    }
    if has_delete {
        let touches_root = arg_words
            .iter()
            .take_while(|w| !w.unquoted.starts_with('-'))
            .any(|w| is_root_or_system_target(&w.unquoted.to_ascii_lowercase()));
        let touches_protected = arg_words.iter().any(|w| {
            targets_project_doc(&w.unquoted)
                || in_vcs_metadata(&w.unquoted)
                || in_harness_config_dir(&w.unquoted)
        });
        if touches_root || touches_protected {
            return true;
        }
    }
    false
}

fn is_recursive_flag(t: &str) -> bool {
    t == "-r"
        || t == "-R"
        || t == "--recursive"
        || (t.starts_with('-')
            && !t.starts_with("--")
            && t.len() > 1
            && t[1..].chars().any(|c| c == 'r' || c == 'R')
            && t[1..]
                .chars()
                .all(|c| matches!(c, 'r' | 'R' | 'f' | 'F' | 'd' | 'v' | 'i' | 'n')))
}

fn is_root_or_system_target(t: &str) -> bool {
    ROOT_TARGETS.contains(&t)
        || t.starts_with("/usr/")
        || t.starts_with("/etc/")
        || t.starts_with("/var/")
        || t.starts_with("/bin/")
        || t.starts_with("/sbin/")
        || t.starts_with("/lib")
        || t.starts_with("/boot/")
        || t.starts_with("/sys/")
        || t.starts_with("/proc/")
        || t.starts_with("/dev/")
        || t.starts_with("$home/")
        || t.starts_with("${home}/")
        || t.starts_with("~/")
        || t.starts_with("$pwd/")
        || t.starts_with("${pwd}/")
}

fn dangerous_tokens_match(verb_base: &str, cmd_tokens: &[String]) -> bool {
    match verb_base {
        v if v.starts_with("mkfs") => true,
        "dd" => cmd_tokens.iter().any(|t| {
            let target = t
                .strip_prefix("of==")
                .or_else(|| t.strip_prefix("of="))
                .unwrap_or(if t == "of=/dev" { "/dev" } else { "" });
            !matches!(
                target,
                "/dev/null" | "/dev/zero" | "/dev/stdout" | "/dev/stderr"
            ) && (target.starts_with("/dev/") || target == "/dev")
        }),
        "rm" | "chmod" | "chown" => {
            let recursive = cmd_tokens.iter().any(|t| is_recursive_flag(t));
            let root_target = cmd_tokens
                .iter()
                .skip(1)
                .any(|t| is_root_or_system_target(t.as_str()));
            recursive && root_target
        }
        _ => false,
    }
}

/// Conservative fallback when a malformed command fails AST parsing (ensures malformed quotes
/// cannot disable L0 blacklist protection).
fn malformed_command_fallback_blacklist(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    let compact: String = lower.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.contains(":(){")
        || (compact.contains("(){") && compact.contains('|') && compact.contains('&'))
    {
        return true;
    }
    lower.contains("rm -rf /")
        || lower.contains("rm -fr /")
        || lower.contains("mkfs")
        || lower.contains("of=/dev/")
        || lower.contains("agents.md")
        || lower.contains("claude.md")
        || lower.contains(".git/")
        || lower.contains(".minicoding/")
}

/// Compatibility word tokenizer backed by the AST lexer (falls back gracefully on malformed quotes).
#[cfg_attr(not(test), allow(dead_code))]
#[must_use]
pub(crate) fn tokenize_command(cmd: &str) -> Vec<String> {
    if let Ok(tokens) = tokenize(cmd) {
        return tokens
            .into_iter()
            .filter_map(|t| match t {
                Token::Word(w) => Some(w.unquoted),
                Token::Redirect(_, op) => Some(match op {
                    super::ast::RedirectOp::Out => ">".to_string(),
                    super::ast::RedirectOp::Append => ">>".to_string(),
                    super::ast::RedirectOp::Clobber => ">|".to_string(),
                    super::ast::RedirectOp::OutErr | super::ast::RedirectOp::DupOut => {
                        ">&".to_string()
                    }
                    super::ast::RedirectOp::AppendOutErr => "&>>".to_string(),
                    super::ast::RedirectOp::In => "<".to_string(),
                    super::ast::RedirectOp::InOut => "<>".to_string(),
                    super::ast::RedirectOp::HereDoc => "<<".to_string(),
                    super::ast::RedirectOp::HereStr => "<<<".to_string(),
                }),
                Token::Pipe => Some("|".to_string()),
                Token::PipeAmp => Some("|&".to_string()),
                Token::Semi => Some(";".to_string()),
                Token::DoubleSemi => Some(";;".to_string()),
                Token::Amp => Some("&".to_string()),
                Token::AndIf => Some("&&".to_string()),
                Token::OrIf => Some("||".to_string()),
                Token::LParen => Some("(".to_string()),
                Token::RParen => Some(")".to_string()),
                Token::Newline => None,
            })
            .collect();
    }
    cmd.split_whitespace().map(str::to_string).collect()
}
