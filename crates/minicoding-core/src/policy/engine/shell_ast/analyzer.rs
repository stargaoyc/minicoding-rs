//! Security analyzer walking the Shell AST for C-02/C-23 blacklists,
//! read-only harmless command checks, and `plan.exit` pre-approved prompt matching.

use super::super::patch_rules::{in_harness_config_dir, in_vcs_metadata, targets_project_doc};
use super::ast::{
    AndOrList, CommandNode, ListItem, Pipeline, Program, Redirect, RedirectOp, SimpleCommand, Word,
};
use super::parser::parse_program;
use serde_json::Value;

#[path = "analyzer_allow.rs"]
mod allow;
#[path = "analyzer_tables.rs"]
mod tables;
pub(crate) use allow::{is_harmless_command, is_safe_auto_dev_command, matches_pre_approved};
#[cfg(test)]
pub(crate) use tables::tokenize_command;
use tables::{
    INTERPRETER_BINARIES, SHELL_BINARIES, WRAPPER_VALUE_FLAGS, WRAPPERS, WRITE_VERBS,
    code_snippet_is_dangerous, is_recursive_flag, is_root_or_system_target, is_shell_c_flag,
};

/// Maximum recursive `sh -c` / `eval` / `find -exec` unpacking depth (fail-closed on overflow).
const MAX_EVAL_DEPTH: usize = 8;

/// Maximum command length accepted by the Shell AST parser (fail-closed against parser `DoS`).
const MAX_COMMAND_LEN: usize = 64 * 1024;

/// 归一化命令名：剥离 Unix/Windows 路径前缀（`/` 与 `\`）及 Windows 可执行扩展名
/// （`.exe` / `.cmd` / `.bat` / `.com`），防止 `powershell.exe -enc`、`C:\...\cmd.exe /c` 或 `python.exe -c` 绕过 L0 黑名单。
fn normalize_verb_base(verb: &str) -> &str {
    let base = verb.rsplit(['/', '\\']).next().unwrap_or(verb);
    base.strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".cmd"))
        .or_else(|| base.strip_suffix(".bat"))
        .or_else(|| base.strip_suffix(".com"))
        .unwrap_or(base)
}

/// 从 AST `Word` 提取供 L0 黑名单分析的小写 token。
///
/// POSIX 词法器会将未加引号的反斜杠视为转义符并吞掉（用于识破 `r\m` / `\rm` 混淆），
/// 但这会破坏未加引号的 Windows 路径（如 `C:\Windows\...\powershell.exe`）。
/// 当 `raw` 呈现 Windows 路径形态（盘符 `X:\`、UNC `\\`、相对 `.\`/`..\` 或含 `\` 且带可执行后缀）
/// 时保留原始反斜杠供 `normalize_verb_base` 准确切出可执行基名。
fn word_lower_for_analysis(w: &Word) -> String {
    let raw_trimmed = w.raw.trim_matches(|c| matches!(c, '"' | '\''));
    let raw_lower = raw_trimmed.to_ascii_lowercase();
    let looks_win_drive = raw_lower.len() >= 3
        && raw_lower.as_bytes()[0].is_ascii_alphabetic()
        && raw_lower.as_bytes()[1] == b':'
        && raw_lower.as_bytes()[2] == b'\\';
    let looks_win_rel_or_unc = raw_lower.starts_with(r"\\")
        || raw_lower.starts_with(r".\")
        || raw_lower.starts_with(r"..\");
    let looks_win_exe_path = raw_lower.contains('\\')
        && raw_lower
            .rsplit_once('.')
            .is_some_and(|(_, ext)| matches!(ext, "exe" | "cmd" | "bat" | "com"));
    if looks_win_drive || looks_win_rel_or_unc || looks_win_exe_path {
        raw_lower
    } else {
        w.unquoted.to_ascii_lowercase()
    }
}

/// Extract command text from tool input (`command` or `cmd`).
#[must_use]
pub(crate) fn extract_command_text(input: &Value) -> Option<String> {
    input
        .get("command")
        .or_else(|| input.get("cmd"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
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

/// 判断路径是否指向宿主机本地容器 Daemon Socket 或工作区虚拟环境/本地依赖可执行 shim，
/// 防止沙箱内 shell 命令通过写入 `.venv/bin/*`、`node_modules/.bin/*` 或访问 `docker.sock` 实现逃逸。
fn targets_shell_escape_carrier(path: &str) -> bool {
    let norm = path.trim().replace('\\', "/").to_ascii_lowercase();
    if norm.contains("docker.sock")
        || norm.contains("podman.sock")
        || norm.contains("pipe/docker_engine")
    {
        return true;
    }
    let comps: Vec<&str> = norm
        .split('/')
        .map(|s| s.trim_end_matches(['.', ' ']))
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if comps.last().is_some_and(|&last| last == ".mcp.json")
        || comps
            .iter()
            .any(|c| matches!(*c, ".claude" | ".cursor" | ".idea"))
    {
        return true;
    }
    comps.windows(2).any(|w| {
        (matches!(w[0], ".venv" | "venv") && matches!(w[1], "bin" | "scripts"))
            || (w[0] == "node_modules" && w[1] == ".bin")
    })
}

fn redirect_hits_blacklist(redir: &Redirect, eval_depth: usize) -> bool {
    if word_subtrees_hit_blacklist(&redir.target, eval_depth) {
        return true;
    }
    if redir.op.writes_file() {
        let raw_trimmed = redir.target.raw.trim_matches(|c| matches!(c, '"' | '\''));
        for target in [redir.target.unquoted.as_str(), raw_trimmed] {
            if targets_project_doc(target)
                || in_vcs_metadata(target)
                || in_harness_config_dir(target)
                || targets_shell_escape_carrier(target)
            {
                return true;
            }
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

    let lowered: Vec<String> = cmd.words.iter().map(word_lower_for_analysis).collect();
    let raw_words: Vec<String> = cmd.words.iter().map(|w| w.unquoted.clone()).collect();

    let start = strip_wrapper_prefix(&lowered);
    let verb_idx = lowered
        .iter()
        .enumerate()
        .skip(start)
        .find(|(_, t)| !t.starts_with('-'))
        .map_or(start, |(i, _)| i);
    // 仅有包装器/环境变量赋值而无后续命令（如 `env` / `env FOO=1` / `timeout 5`）时直接安全返回，
    // 防止后续 `&lowered[verb_idx + 1..]` 发生越界 panic。
    if verb_idx >= lowered.len() {
        return false;
    }
    let verb = lowered[verb_idx].as_str();
    let verb_base = normalize_verb_base(verb);
    if process_sub_fetches_remote(verb_base, &cmd.words[verb_idx + 1..]) {
        return true;
    }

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
    if verb_base == "cmd"
        && let Some(c_pos) = lowered
            .iter()
            .enumerate()
            .skip(verb_idx + 1)
            .find(|(_, t)| matches!(t.as_str(), "/c" | "/k"))
            .map(|(i, _)| i)
        && c_pos + 1 < raw_words.len()
    {
        let payload = raw_words[c_pos + 1..].join(" ");
        return analyze_command_text(&payload, eval_depth + 1);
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
        &cmd.words[verb_idx + 1..],
    )
}

fn process_sub_fetches_remote(verb_base: &str, arg_words: &[Word]) -> bool {
    (SHELL_BINARIES.contains(&verb_base)
        || INTERPRETER_BINARIES.contains(&verb_base)
        || matches!(verb_base, "source" | "."))
        && arg_words
            .iter()
            .flat_map(|w| w.process_subs.iter())
            .any(|(_, sub_prog)| program_invokes_fetcher(sub_prog))
}

fn write_verb_targets_protected(
    verb_base: &str,
    lowered_args: &[String],
    arg_words: &[Word],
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
    arg_words.iter().any(|word| {
        let raw_trimmed = word.raw.trim_matches(|c| matches!(c, '"' | '\''));
        [word.unquoted.as_str(), raw_trimmed]
            .into_iter()
            .any(|candidate| {
                let param_target = candidate
                    .strip_prefix("of==")
                    .or_else(|| candidate.strip_prefix("of="))
                    .unwrap_or("");
                targets_project_doc(candidate)
                    || in_vcs_metadata(candidate)
                    || in_harness_config_dir(candidate)
                    || targets_shell_escape_carrier(candidate)
                    || (!param_target.is_empty()
                        && (targets_project_doc(param_target)
                            || in_vcs_metadata(param_target)
                            || in_harness_config_dir(param_target)
                            || targets_shell_escape_carrier(param_target)))
            })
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
        let lowered: Vec<String> = simple.words.iter().map(word_lower_for_analysis).collect();
        let start = strip_wrapper_prefix(&lowered);
        let Some(verb) = lowered.get(start).map(String::as_str) else {
            continue;
        };
        let base = normalize_verb_base(verb);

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
            let lowered: Vec<String> = simple.words.iter().map(word_lower_for_analysis).collect();
            let start = strip_wrapper_prefix(&lowered);
            if let Some(verb) = lowered.get(start).map(String::as_str) {
                let base = normalize_verb_base(verb);
                if SHELL_BINARIES.contains(&base) || base == "cmd" {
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
            let lowered: Vec<String> = simple.words.iter().map(word_lower_for_analysis).collect();
            let start = strip_wrapper_prefix(&lowered);
            lowered.get(start).is_some_and(|w| {
                let base = normalize_verb_base(w);
                matches!(base, "curl" | "wget")
            })
        }
        CommandNode::Subshell(p) | CommandNode::BraceGroup(p) => program_invokes_fetcher(p),
        CommandNode::Compound { body, .. } => body.iter().any(program_invokes_fetcher),
        CommandNode::FunctionDef { body, .. } => command_invokes_fetcher(body),
    }
}

fn inline_interpreter_args_dangerous(verb_base: &str, args: &[String]) -> bool {
    const INLINE_FLAGS: &[&str] = &["-e", "-c", "-pe", "-ne", "-command", "--command"];
    let is_powershell = matches!(verb_base, "pwsh" | "powershell");
    for (idx, arg) in args.iter().enumerate() {
        // PowerShell Base64 编码命令（-e / -ec / -enc / -enco ... -encodedcommand）直接绕过静态审计，L0 fail-closed 拦截。
        if is_powershell
            && (arg == "-ec"
                || (arg.starts_with("-e") && "-encodedcommand".starts_with(arg.as_str())))
        {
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
        let base = normalize_verb_base(cur);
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
        // 容器逃逸防护（CVE-2026-73218 类）：拦截特权容器、宿主机 PID/网络命名空间共享及根目录/Docker Socket 挂载
        "docker" | "podman" | "nerdctl" => container_escape_tokens_match(cmd_tokens),
        _ => false,
    }
}

fn container_escape_tokens_match(cmd_tokens: &[String]) -> bool {
    for (idx, tok) in cmd_tokens.iter().enumerate().skip(1) {
        if matches!(
            tok.as_str(),
            "--privileged" | "--pid=host" | "--net=host" | "--network=host"
        ) || tok.starts_with("--privileged=")
            || tok.contains("docker.sock")
            || tok.contains("podman.sock")
            || tok.contains("docker_engine")
        {
            return true;
        }
        let mount_spec = if matches!(tok.as_str(), "-v" | "--volume" | "--mount") {
            cmd_tokens.get(idx + 1).map(String::as_str)
        } else {
            tok.strip_prefix("-v=")
                .or_else(|| tok.strip_prefix("--volume="))
                .or_else(|| tok.strip_prefix("--mount="))
        };
        if let Some(spec) = mount_spec
            && is_dangerous_container_mount(spec)
        {
            return true;
        }
    }
    false
}

fn is_dangerous_container_mount(spec: &str) -> bool {
    let lower = spec.replace('\\', "/").to_ascii_lowercase();
    if lower.contains("docker.sock")
        || lower.contains("podman.sock")
        || lower.contains("docker_engine")
    {
        return true;
    }
    // `-v /:/host` / `-v /etc:/host-etc` / `--mount type=bind,src=/,...`
    if let Some((host_src, _)) = lower.split_once(':')
        && is_root_or_system_target(host_src)
    {
        return true;
    }
    lower.split(',').any(|kv| {
        kv.strip_prefix("source=")
            .or_else(|| kv.strip_prefix("src="))
            .is_some_and(is_root_or_system_target)
    })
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
