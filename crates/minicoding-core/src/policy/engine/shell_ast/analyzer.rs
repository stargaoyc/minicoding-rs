//! Security analyzer walking the Shell AST for C-02/C-23 blacklists,
//! read-only harmless command checks, and `plan.exit` pre-approved prompt matching.

use super::ast::{
    AndOrList, CommandNode, ListItem, Pipeline, Program, Redirect, SimpleCommand, Word,
};
use super::lexer::{Token, tokenize};
use super::parser::parse_program;
use super::super::patch_rules::{in_vcs_metadata, targets_project_doc};
use minicoding_core::policy::PreApprovedPrompt;
use serde_json::Value;

/// Maximum recursive `sh -c` / `eval` unpacking depth (fail-closed on overflow).
const MAX_EVAL_DEPTH: usize = 8;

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

const WRAPPER_VALUE_FLAGS: &[&str] = &["-u", "-g", "-n", "-s", "-k", "-c", "-p", "-C", "-I"];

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
    "/", "/*", "/usr", "/etc", "/var", "/bin", "/sbin", "/lib", "/lib64", "/boot", "/sys",
    "/proc", "/dev", "//", "$home", "${home}", "~", "$pwd", "${pwd}", "..", "/..", ".",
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

/// AST-driven conservative read-only / harmless command check (fail-closed on parse errors).
#[must_use]
pub(crate) fn is_harmless_command(tool: &str, input: &Value) -> bool {
    if tool != "shell.run" && tool != "shell.background" {
        return false;
    }
    let Some(command_text) = extract_command_text(input) else {
        return false;
    };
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
        return true;
    }
    if verb == "git"
        && let Some(sub) = cmd.words.get(1).map(|w| w.unquoted.as_str())
    {
        let args: Vec<&str> = cmd.words.iter().skip(1).map(|w| w.unquoted.as_str()).collect();
        let has_unsafe_git_flag = args.iter().any(|t| {
            *t == "--output"
                || t.starts_with("--output=")
                || *t == "--ext-diff"
                || *t == "--textconv"
                || *t == "-c"
                || t.starts_with("--config-env")
        });
        if has_unsafe_git_flag {
            return false;
        }
        return match sub {
            "status" | "diff" | "log" | "show" => true,
            "branch" => args
                .get(1)
                .is_none_or(|a| matches!(*a, "-a" | "-v" | "--list" | "-r")),
            "remote" => {
                args.get(1)
                    .is_none_or(|a| matches!(*a, "-v" | "--verbose" | "show"))
                    && !args
                        .iter()
                        .skip(2)
                        .any(|a| a.contains("://") || a.contains('@'))
            }
            "config" => args.get(1).is_some_and(|a| {
                matches!(
                    *a,
                    "--get" | "--list" | "-l" | "--get-all" | "--get-regexp"
                )
            }),
            _ => false,
        };
    }
    false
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
        let prompt_words: Vec<&str> = prompt_cmd.words.iter().map(|w| w.unquoted.as_str()).collect();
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
    if eval_depth > MAX_EVAL_DEPTH {
        return true; // fail-closed on deep `sh -c` / `eval` nesting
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
        ListItem::AndOr(list) | ListItem::Background(list) => and_or_hits_blacklist(list, eval_depth),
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
    if pipeline_is_remote_script_exec(pipeline) {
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
            redirects.iter().any(|r| redirect_hits_blacklist(r, eval_depth))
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
        if targets_project_doc(target) || in_vcs_metadata(target) {
            return true;
        }
    }
    false
}

fn simple_hits_blacklist(cmd: &SimpleCommand, eval_depth: usize) -> bool {
    // 1. Always inspect all nested substitutions, process substitutions, assignments, and redirects.
    if cmd
        .assignments
        .iter()
        .any(|(_, w)| word_subtrees_hit_blacklist(w, eval_depth))
    {
        return true;
    }
    if cmd
        .redirects
        .iter()
        .any(|r| redirect_hits_blacklist(r, eval_depth))
    {
        return true;
    }
    if cmd
        .words
        .iter()
        .any(|w| word_subtrees_hit_blacklist(w, eval_depth))
    {
        return true;
    }
    if cmd.words.is_empty() {
        return false;
    }

    // 2. Process substitution remote fetch: `bash <(curl ...)`, `source <(wget ...)`, `python3 <(curl ...)`.
    let head_lower = cmd.words[0].unquoted.to_ascii_lowercase();
    let head_base = head_lower.rsplit('/').next().unwrap_or(&head_lower);
    if (SHELL_BINARIES.contains(&head_base)
        || INTERPRETER_BINARIES.contains(&head_base)
        || matches!(head_base, "source" | "."))
        && cmd
            .words
            .iter()
            .skip(1)
            .flat_map(|w| w.process_subs.iter())
            .any(|(_, sub_prog)| program_invokes_fetcher(sub_prog))
    {
        return true;
    }

    let lowered: Vec<String> = cmd
        .words
        .iter()
        .map(|w| w.unquoted.to_ascii_lowercase())
        .collect();
    let raw_words: Vec<String> = cmd.words.iter().map(|w| w.unquoted.clone()).collect();

    // 3. Unwrap parameterized wrapper prefixes (`sudo -u root`, `timeout 10`, `env FOO=1`, `nice -n 5`, etc.).
    let start = strip_wrapper_prefix(&lowered);
    let verb_idx = lowered
        .iter()
        .enumerate()
        .skip(start)
        .find(|(_, t)| !t.starts_with('-'))
        .map(|(i, _)| i)
        .unwrap_or(start);
    let verb = lowered.get(verb_idx).map(String::as_str).unwrap_or_default();
    let verb_base = verb.rsplit('/').next().unwrap_or(verb);

    // 4. `sh -c <payload>` / `bash -lc <payload>` / `eval <payload>` recursive AST analysis.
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

    // 5. Inline interpreter dangerous code (`perl -e`, `python3 -c`, `node -e`, etc.).
    if INTERPRETER_BINARIES.contains(&verb_base)
        && inline_interpreter_args_dangerous(&lowered[verb_idx + 1..])
    {
        return true;
    }

    // 6. C-02 dangerous command primitives (`mkfs*`, `dd of=/dev/...`, `rm/chmod/chown -r /`).
    if dangerous_tokens_match(verb_base, &lowered[verb_idx..]) {
        return true;
    }

    // 7. C-23 protected project docs & VCS metadata write verbs.
    let verb_writes = match verb_base {
        "sed" => lowered[verb_idx + 1..]
            .iter()
            .any(|t| t == "-i" || t.starts_with("-i") || t == "--in-place"),
        v => WRITE_VERBS.contains(&v),
    };
    if verb_writes {
        for raw_arg in &raw_words[verb_idx + 1..] {
            let param_target = raw_arg
                .strip_prefix("of==")
                .or_else(|| raw_arg.strip_prefix("of="))
                .unwrap_or("");
            if targets_project_doc(raw_arg)
                || in_vcs_metadata(raw_arg)
                || (!param_target.is_empty()
                    && (targets_project_doc(param_target) || in_vcs_metadata(param_target)))
            {
                return true;
            }
        }
    }

    false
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

fn inline_interpreter_args_dangerous(args: &[String]) -> bool {
    const INLINE_FLAGS: &[&str] = &["-e", "-c", "-pe", "-ne"];
    for (idx, arg) in args.iter().enumerate() {
        if INLINE_FLAGS.contains(&arg.as_str())
            && let Some(code) = args.get(idx + 1)
            && (code.contains("rm -rf")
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
                || code.contains(".git/"))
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
                if base == "env" && arg.contains('=') && !arg.starts_with('-') {
                    idx += 1;
                } else if base == "timeout"
                    && arg.chars().next().is_some_and(|c| c.is_ascii_digit())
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
    if compact.contains(":(){") || (compact.contains("(){") && compact.contains('|') && compact.contains('&')) {
        return true;
    }
    lower.contains("rm -rf /")
        || lower.contains("rm -fr /")
        || lower.contains("mkfs")
        || lower.contains("of=/dev/")
        || lower.contains("agents.md")
        || lower.contains("claude.md")
        || lower.contains(".git/")
}

/// Legacy single-segment helper retained for unit/property test compatibility.
#[cfg_attr(not(test), allow(dead_code))]
#[must_use]
pub(crate) fn hits_dangerous_patterns(_segment: &str, tokens: &[String]) -> bool {
    let lower: Vec<String> = tokens.iter().map(|t| t.to_ascii_lowercase()).collect();
    let start = strip_wrapper_prefix(&lower);
    let verb_idx = lower
        .iter()
        .enumerate()
        .skip(start)
        .find(|(_, t)| !t.starts_with('-'))
        .map(|(i, _)| i)
        .unwrap_or(start);
    let verb = lower.get(verb_idx).map(String::as_str).unwrap_or_default();
    let verb_base = verb.rsplit('/').next().unwrap_or(verb);
    if SHELL_BINARIES.contains(&verb_base)
        && let Some(c_pos) = lower
            .iter()
            .enumerate()
            .skip(verb_idx + 1)
            .find(|(_, t)| is_shell_c_flag(t))
            .map(|(i, _)| i)
        && let Some(payload) = tokens.get(c_pos + 1)
    {
        return analyze_command_text(payload, 1);
    }
    dangerous_tokens_match(verb_base, &lower[verb_idx..])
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
                    super::ast::RedirectOp::OutErr => ">&".to_string(),
                    super::ast::RedirectOp::AppendOutErr => "&>>".to_string(),
                    super::ast::RedirectOp::DupOut => ">&".to_string(),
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
