//! Shell 命令词法分析与安全策略规则（自 `builtin.rs` 拆分）。
//!
//! 负责：
//! - 只读/无害命令白名单（`is_harmless_command`）；
//! - `plan.exit` 预批准清单词边界匹配（`matches_pre_approved`）；
//! - C-02/C-23 命令黑名单（受保护文档/VCS 写保护、危险原语、远程脚本管道、内联解释器）。

use crate::patch_rules::{in_vcs_metadata, targets_project_doc};
use minicoding_core::policy::PreApprovedPrompt;
use serde_json::Value;

/// 从工具输入中提取命令文本（支持 `command` 与 `cmd` 字段）。
#[must_use]
pub(crate) fn extract_command_text(input: &Value) -> Option<String> {
    input
        .get("command")
        .or_else(|| input.get("cmd"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// 保守只读/无害命令判定（Default 模式下免弹窗，不替代 L0 黑名单）。
#[must_use]
pub(crate) fn is_harmless_command(tool: &str, input: &Value) -> bool {
    const READONLY_VERBS: &[&str] = &[
        "ls", "cat", "head", "tail", "grep", "pwd", "echo", "date", "which", "wc", "uname",
        "whoami", "printf", "true", "false", "dir", "type", "help",
    ];
    if tool != "shell.run" && tool != "shell.background" {
        return false;
    }
    let Some(command_text) = extract_command_text(input) else {
        return false;
    };
    if [";", "&&", "||", "|", ">", "<", "`", "$(", "&", "\n", "\r"]
        .iter()
        .any(|op| command_text.contains(op))
    {
        return false;
    }
    let tokens = tokenize_command(&command_text);
    let verb = tokens.first().map(String::as_str).unwrap_or_default();
    if READONLY_VERBS.contains(&verb) {
        return true;
    }
    // git 只读子命令：拒绝可写文件或执行外部命令的选项及远端 URL
    if verb == "git"
        && let Some(sub) = tokens.get(1).map(String::as_str)
    {
        let has_unsafe_git_flag = tokens.iter().skip(1).any(|t| {
            t == "--output"
                || t.starts_with("--output=")
                || t == "--ext-diff"
                || t == "--textconv"
                || t == "-c"
                || t.starts_with("--config-env")
        });
        if has_unsafe_git_flag {
            return false;
        }
        let read_only = match sub {
            "status" | "diff" | "log" | "show" => true,
            "branch" => tokens
                .get(2)
                .is_none_or(|a| matches!(a.as_str(), "-a" | "-v" | "--list" | "-r")),
            "remote" => {
                tokens
                    .get(2)
                    .is_none_or(|a| matches!(a.as_str(), "-v" | "--verbose" | "show"))
                    && !tokens
                        .iter()
                        .skip(3)
                        .any(|a| a.contains("://") || a.contains('@'))
            }
            "config" => tokens.get(2).is_some_and(|a| {
                matches!(
                    a.as_str(),
                    "--get" | "--list" | "-l" | "--get-all" | "--get-regexp"
                )
            }),
            _ => false,
        };
        return read_only;
    }
    false
}

/// 检测工具调用是否命中 `plan.exit` 缓存的预批准清单（词边界前缀匹配，禁止复合命令）。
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
    if [";", "&&", "||", "`", "$(", "|", "\n", "\r", ">", "<", "&"]
        .iter()
        .any(|op| command_text.contains(op))
    {
        return false;
    }
    let cmd_tokens = tokenize_command(&command_text);
    allowed.iter().any(|p| {
        if p.tool != tool || p.prompt.is_empty() {
            return false;
        }
        let prompt_tokens = tokenize_command(&p.prompt);
        if prompt_tokens.is_empty() {
            return false;
        }
        cmd_tokens.len() >= prompt_tokens.len()
            && cmd_tokens[..prompt_tokens.len()] == prompt_tokens[..]
    })
}

/// Check whether a `shell.run` / `shell.background` command targets protected
/// project docs (`AGENTS.md`/`CLAUDE.md`) or VCS metadata, or hits C-02 dangerous primitives.
///
/// Lexical approximation only; obfuscated payloads are bounded by the OS sandbox and user approval.
#[allow(clippy::too_many_lines)]
#[must_use]
pub(crate) fn shell_hits_blacklist(input: &Value) -> bool {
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
    const CONTROL_WORDS: &[&str] = &[
        "do", "done", "then", "else", "elif", "fi", "if", "for", "while", "until", "case", "esac",
        "in", "!", "{", "}", "(", ")", ";;",
    ];
    const WRAPPERS: &[&str] = &[
        "sudo", "doas", "env", "xargs", "nice", "nohup", "command", "busybox", "timeout", "nproc",
        "ionice",
    ];
    const REDIRECTS: &[&str] = &[">", ">>", ">|"];
    let Some(cmd) = extract_command_text(input) else {
        return false;
    };
    let compact = cmd
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>();
    if compact.contains(":(){") {
        return true;
    }
    if compact.contains("(){") && compact.contains('|') && compact.contains('&') {
        return true;
    }
    if is_remote_script_execution(&cmd) {
        return true;
    }
    if is_process_substitution_fetch(&cmd) {
        return true;
    }
    if is_interpreter_inline_code(&cmd) {
        return true;
    }

    let normalized = cmd
        .replace("$(", ";")
        .replace(')', ";")
        .replace(">&", ">")
        .replace("&>", ">");
    normalized
        .split([';', '|', '&', '`', '\n', '\r'])
        .map(str::trim)
        .filter(|seg| !seg.is_empty())
        .any(|segment| {
            let tokens = tokenize_command(segment);
            if tokens.is_empty() {
                return false;
            }
            if hits_dangerous_patterns(segment, &tokens) {
                return true;
            }
            let verb_start = tokens
                .iter()
                .position(|t| !WRAPPERS.contains(&t.as_str()))
                .unwrap_or(0);
            let raw_verb = tokens
                .iter()
                .skip(verb_start)
                .find(|t| !CONTROL_WORDS.contains(&t.as_str()))
                .map(String::as_str)
                .unwrap_or_default();
            let verb = raw_verb.rsplit('/').next().unwrap_or(raw_verb);
            let verb_writes = match verb {
                "sed" => tokens
                    .iter()
                    .any(|t| *t == "-i" || t.starts_with("-i") || t == "--in-place"),
                v => WRITE_VERBS.contains(&v),
            };
            tokens.iter().enumerate().any(|(i, tok)| {
                let param_target = tok
                    .strip_prefix("of=")
                    .or_else(|| tok.strip_prefix("of=="))
                    .unwrap_or("");
                let target_hit = targets_project_doc(tok)
                    || in_vcs_metadata(tok)
                    || (!param_target.is_empty()
                        && (targets_project_doc(param_target) || in_vcs_metadata(param_target)));
                if !target_hit {
                    return false;
                }
                let redirect_target = i > 0 && REDIRECTS.contains(&tokens[i - 1].as_str());
                verb_writes || redirect_target
            })
        })
}

/// C-02 dangerous command blacklist (format, raw device writes, recursive root delete/chmod).
#[allow(clippy::too_many_lines)]
#[must_use]
pub(crate) fn hits_dangerous_patterns(_segment: &str, tokens: &[String]) -> bool {
    const ROOT_TARGETS: &[&str] = &[
        "/", "/*", "/usr", "/etc", "/var", "/bin", "/sbin", "/lib", "/lib64", "/boot", "/sys",
        "/proc", "/dev", "//", "$HOME", "${HOME}", "~", "$PWD", "${PWD}", "..", "/..",
    ];

    let is_recursive_flag = |t: &str| {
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
    };

    let lower_tokens: Vec<String> = tokens.iter().map(|t| t.to_ascii_lowercase()).collect();
    let tokens = &lower_tokens;

    let strip_wrappers = |tokens: &[String]| {
        const WRAPPERS: &[&str] = &[
            "sudo", "doas", "env", "xargs", "nice", "nohup", "command", "busybox", "timeout",
            "nproc", "ionice",
        ];
        const VALUE_FLAGS: &[&str] = &["-u", "-g", "-n", "-s", "-k", "-c", "-p", "-C", "-I"];
        let mut idx = 0usize;
        while idx < tokens.len() {
            let cur = tokens[idx].as_str();
            if WRAPPERS.contains(&cur) {
                idx += 1;
                while idx < tokens.len() {
                    let arg = tokens[idx].as_str();
                    if cur == "env" && arg.contains('=') && !arg.starts_with('-') {
                        idx += 1;
                    } else if cur == "timeout"
                        && arg.chars().next().is_some_and(|c| c.is_ascii_digit())
                    {
                        idx += 1;
                    } else if VALUE_FLAGS.contains(&arg) {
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
    };
    // `sh -c '<payload>'` 包装逃逸判定：递归委托完整黑名单
    {
        const WRAPPER_SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "ash"];
        let start = strip_wrappers(tokens);
        let verb0 = tokens.get(start).map(String::as_str).unwrap_or_default();
        let verb0_base = verb0.rsplit('/').next().unwrap_or(verb0);
        if WRAPPER_SHELLS.contains(&verb0_base)
            && let Some(c_pos) = tokens.iter().position(|t| t == "-c")
            && let Some(payload) = tokens.get(c_pos + 1)
        {
            return shell_hits_blacklist(&serde_json::json!({ "command": payload }));
        }
    }
    let start = strip_wrappers(tokens);
    let verb = tokens
        .iter()
        .skip(start)
        .find(|t| !t.starts_with('-'))
        .map(String::as_str)
        .unwrap_or_default();
    let verb_base = verb.rsplit('/').next().unwrap_or(verb);
    let is_target = |t: &str| {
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
            || t == "$home"
            || t == "${home}"
            || t == "~"
            || t == "$pwd"
            || t == "${pwd}"
            || t == ".."
            || t == "."
    };
    match verb_base {
        v if v.starts_with("mkfs") => return true,
        "dd" => {
            if tokens.iter().any(|t| {
                let target = t
                    .strip_prefix("of==")
                    .or_else(|| t.strip_prefix("of="))
                    .unwrap_or(if *t == "of=/dev" { "/dev" } else { "" });
                !matches!(
                    target,
                    "/dev/null" | "/dev/zero" | "/dev/stdout" | "/dev/stderr"
                ) && (target.starts_with("/dev/") || target == "/dev")
            }) {
                return true;
            }
        }
        "rm" | "chmod" | "chown" => {
            let recursive = tokens.iter().any(|t| is_recursive_flag(t));
            let root_target = tokens.iter().any(|t| is_target(t.as_str()));
            if recursive && root_target {
                return true;
            }
        }
        _ => {}
    }
    false
}

/// 管道执行远程脚本（`curl|wget ... | sh|bash|...`）。
fn is_remote_script_execution(cmd: &str) -> bool {
    const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "ash"];
    const INTERPRETERS: &[&str] = &["python3", "python", "perl", "node", "ruby", "lua"];
    const SKIP_WORDS: &[&str] = &["sudo", "doas", "env", "xargs", "nice"];
    let toks = tokenize_command(&cmd.replace('|', " | ").to_ascii_lowercase());
    for i in 0..toks.len() {
        if toks[i] == "curl" || toks[i] == "wget" {
            for j in (i + 1)..toks.len() {
                match toks[j].as_str() {
                    "|" => {
                        if let Some(next) = toks[j + 1..]
                            .iter()
                            .take(3)
                            .find(|t| !SKIP_WORDS.contains(&t.as_str()))
                            .map(String::as_str)
                        {
                            if SHELLS.contains(&next) {
                                return true;
                            }
                            let after = toks[j + 1..]
                                .iter()
                                .position(|t| t == next)
                                .and_then(|p| toks.get(j + 1 + p + 1));
                            if INTERPRETERS.contains(&next)
                                && after.is_none_or(|t| t == "|" || t == ";" || t == "&")
                            {
                                return true;
                            }
                        }
                    }
                    ";" | "&" => break,
                    _ => {}
                }
            }
        }
    }
    false
}

/// 进程替换消费远程流（如 `bash <(curl -s http://x)`）。
fn is_process_substitution_fetch(cmd: &str) -> bool {
    const HEADS: &[&str] = &[
        "sh", "bash", "zsh", "dash", "ksh", "ash", "source", ".", "python", "python3", "perl",
        "node", "ruby", "lua",
    ];
    let lower = cmd.to_ascii_lowercase();
    let has_fetch = lower.contains("curl") || lower.contains("wget");
    has_fetch
        && lower.split([';', '|', '&', '`', '\n']).any(|stmt| {
            let Some(idx) = stmt.find("<(") else {
                return false;
            };
            let head_last = stmt[..idx]
                .split_whitespace()
                .next_back()
                .unwrap_or_default();
            HEADS.contains(&head_last)
        })
}

/// 内联解释器代码危险原语检测（`perl -e`/`python3 -c` 等）。
fn is_interpreter_inline_code(cmd: &str) -> bool {
    const INTERPRETERS: &[&str] = &[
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
    let lower = cmd.to_ascii_lowercase();
    let in_code = |lower: &str| -> bool {
        lower.contains("rm -rf")
            || lower.contains("rm -fr")
            || lower.contains("shutil.rmtree")
            || lower.contains("os.remove")
            || lower.contains("mkfs")
            || lower.contains("of=/dev/")
            || lower.contains("system(")
            || lower.contains("subprocess.call")
            || lower.contains("subprocess.run")
            || lower.contains("os.system")
    };
    let has_interp = INTERPRETERS
        .iter()
        .any(|i| lower.starts_with(i) || lower.contains(&format!(" {i}")));
    if !has_interp {
        return false;
    }
    let flags = ["-e", "-c", "-pe", "-ne"];
    if !flags.iter().any(|f| lower.contains(f)) {
        return false;
    }
    for flag in flags {
        if let Some(pos) = lower.find(flag) {
            let after = lower[pos + flag.len()..].trim_start();
            if let Some(quote) = after.chars().next()
                && (quote == '\'' || quote == '"')
            {
                let rest = &after[1..];
                let code = rest.split(quote).next().unwrap_or(rest);
                if in_code(code) {
                    return true;
                }
            } else {
                let code = after.split_whitespace().next().unwrap_or("");
                if in_code(code) {
                    return true;
                }
            }
        }
    }
    false
}

/// 命令词法切分：空白切分 + 剥离引号包裹 + 处理 `cmd>=file` 连写形态。
#[must_use]
pub(crate) fn tokenize_command(cmd: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                current.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '>' => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
                let next = chars.peek().copied();
                if next == Some('>') || next == Some('&') || next == Some('|') {
                    let mut op = String::from(">");
                    if let Some(nc) = chars.next() {
                        op.push(nc);
                    }
                    tokens.push(op);
                } else {
                    tokens.push(">".into());
                }
            }
            _ if c.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}
