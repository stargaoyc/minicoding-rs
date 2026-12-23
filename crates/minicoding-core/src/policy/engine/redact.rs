//! 敏感数据脱敏（C-04，见 `security.md` §13.3）。
//!
//! 应用于 `fs.read` 读取 `.env` / 配置 / 凭证文件时的输出，把密钥类字段值替换
//! 为 `***`，避免敏感数据回灌 LLM 上下文或落 jsonl 落盘。
//!
//! ## 内置正则模式
//!
//! 覆盖常见密钥字段命名（不依赖具体值格式，避免误伤）：
//! - `KEY = value` / `KEY: value`（`KEY` 含 `API_KEY`/`TOKEN`/`SECRET`/`PASSWORD`/`PRIVATE_KEY`）
//! - `Authorization: Bearer xxx` / `Bearer xxx`
//! - AWS access key：`AKIA[0-9A-Z]{16}`
//!
//! 用户可通过 `[redact] patterns = ["..."]` 增加自定义正则（M5+ 接入）。

use regex::Regex;

/// 命中即脱敏的关键词（大小写不敏感，匹配字段名子串）。
const SECRET_KEYWORDS: &[&str] = &[
    "api_key",
    "apikey",
    "token",
    "secret",
    "password",
    "passwd",
    "private_key",
    "access_key",
    "client_secret",
    "refresh_token",
];

/// AWS access key id 前缀（用于兜底匹配无明显字段名的密钥）。
const AWS_AKIA_PATTERN: &str = r"AKIA[0-9A-Z]{16}";

/// 已知凭证前缀：OpenAI/Anthropic (`sk-`)、GitHub (`ghp_`/`gho_`/`ghu_`/`ghs_`/`ghr_`/`github_pat_`)、
/// GitLab (`glpat-`)、Slack (`xox[bpasr]-`/`xapp-`)、Google (`AIza`)、`HuggingFace` (`hf_`)、npm (`npm_`)、`PyPI` (`pypi-`)。
const CREDENTIAL_PREFIX_PATTERN: &str = r"(?i)(sk-[A-Za-z0-9_-]{8,}|gh[pousr]_[A-Za-z0-9]{16,}|github_pat_[A-Za-z0-9_]{16,}|glpat-[A-Za-z0-9_-]{16,}|xox[bpasr]-[A-Za-z0-9-]{8,}|xapp-[A-Za-z0-9-]{8,}|AIza[0-9A-Za-z_-]{35}|hf_[A-Za-z0-9]{20,}|npm_[A-Za-z0-9]{20,}|pypi-[A-Za-z0-9_-]{20,})";

/// `Authorization: Bearer xxx` / `Bearer xxx` 头部脱敏。
const BEARER_PATTERN: &str = r"(?i)(Bearer\s+)([A-Za-z0-9_\-.=:/+]+)";

/// URL userinfo 脱敏：`scheme://user:pass@host` 中
/// userinfo 段的密码是活凭证（`DATABASE_URL=postgres://user:pass@db` 等），
/// 但键名（`DATABASE_URL`）不含 `SECRET_KEYWORDS` 关键词，字段赋值模式漏检。
/// 脱敏 userinfo（`user:pass@` → `user:***@`，保留 user 便于识别归属）；
/// 仅 user:pass 双段形态（单段 user@ 无密码不脱敏——`git@github.com` 等
/// 常见无凭证形态不误伤）。
///
/// 密码字符集原为 `[^/@\s]+`——密码含 `@`
/// 或 `/` 时（`postgres://user:pass@word@host/db`）只脱敏到第一个 `@`，剩余
/// 段裸露。放宽为 `[^:\s]+`（贪心匹配 + 回溯到 authority 内**最后一个** `@`）：
/// 密码可含 `@`/`/`，整段 userinfo 一并脱敏。仍排除 `:`（端口分隔，避免
/// 吞入 host:port）与空白（避免跨 token）。
const URL_USERINFO_PATTERN: &str = r"(?i)([a-z][a-z0-9+.-]*://)([^/@:\s]+):([^:\s]+)(@)";

/// 判定路径是否指向敏感文件（`.env*`/`credentials`/私钥/云凭证配置等，单一事实源，C-04）。
///
/// 大小写不敏感并剥离 Windows 尾随 `.`/空格，供 `fs.read`/`fs.edit`/`fs.multiedit`/
/// `fs.grep`/`git.diff`/`workspace_read` 与附件加载统一调用。
#[must_use]
pub fn is_sensitive_path(path: &camino::Utf8Path) -> bool {
    const EXACT: &[&str] = &[
        "credentials",
        "creds",
        ".npmrc",
        ".pypirc",
        ".netrc",
        "_netrc",
        "id_rsa",
        "id_ed25519",
        "id_ecdsa",
        "id_dsa",
    ];
    const SENSITIVE_EXT: &[&str] = &["pem", "key", "pfx", "p12"];
    const KEYWORDS: &[&str] = &["secret", "password", "token"];

    let Some(file_name) = path.file_name() else {
        return false;
    };
    let lower = file_name.to_ascii_lowercase();
    let trimmed = lower.trim_end_matches(['.', ' ']);

    if trimmed == ".env" || trimmed.starts_with(".env.") {
        return true;
    }
    if EXACT.contains(&trimmed) {
        return true;
    }
    if let Some((_, ext)) = trimmed.rsplit_once('.')
        && SENSITIVE_EXT.contains(&ext)
    {
        return true;
    }
    KEYWORDS.iter().any(|kw| trimmed.contains(kw))
}

/// 将敏感字段值替换为 `***`。
///
/// 处理顺序：先整块脱敏 PEM 私钥，再逐行依次应用赋值、Bearer、URL userinfo、
/// AWS AKIA 与已知前缀脱敏（不早退，避免混合凭证漏泄）。
#[must_use]
pub fn redact(input: &str) -> String {
    let stage1 = if PEM_BLOCK.is_match(input) {
        PEM_BLOCK.replace_all(input, "${marker}\n***\n${marker_end}")
    } else {
        std::borrow::Cow::Borrowed(input)
    };
    let mut out = String::with_capacity(stage1.len());

    for line in stage1.lines() {
        out.push_str(&redact_line(line));
        out.push('\n');
    }
    if !stage1.ends_with('\n') {
        out.pop();
    }
    out
}

/// PEM 私钥块（跨行匹配，保留头尾 marker）。
static PEM_BLOCK: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(
        r"(?s)(?P<marker>-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----).*?(?P<marker_end>-----END [A-Z0-9 ]*PRIVATE KEY-----)",
    )
    .unwrap_or_else(|_| unreachable!())
});

static BEARER_RE: std::sync::LazyLock<Regex> =
    std::sync::LazyLock::new(|| Regex::new(BEARER_PATTERN).unwrap_or_else(|_| unreachable!()));

static URL_USERINFO_RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(URL_USERINFO_PATTERN).unwrap_or_else(|_| unreachable!())
});

static AWS_AKIA_RE: std::sync::LazyLock<Regex> =
    std::sync::LazyLock::new(|| Regex::new(AWS_AKIA_PATTERN).unwrap_or_else(|_| unreachable!()));

static CREDENTIAL_PREFIX_RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(CREDENTIAL_PREFIX_PATTERN).unwrap_or_else(|_| unreachable!())
});

/// 脱敏单行：依次应用所有规则，不早退；未命中任何敏感模式时零堆分配返回借用切片。
fn redact_line(line: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    let assignments = find_secret_assignments(line);
    let mut current: Cow<'_, str> = if assignments.is_empty() {
        Cow::Borrowed(line)
    } else {
        Cow::Owned(redact_assignments(line, &assignments))
    };

    if BEARER_RE.is_match(&current) {
        current = Cow::Owned(BEARER_RE.replace_all(&current, "${1}***").into_owned());
    }
    if URL_USERINFO_RE.is_match(&current) {
        current = Cow::Owned(
            URL_USERINFO_RE
                .replace_all(&current, "${1}${2}:***${4}")
                .into_owned(),
        );
    }
    if AWS_AKIA_RE.is_match(&current) {
        current = Cow::Owned(AWS_AKIA_RE.replace_all(&current, "***").into_owned());
    }
    if CREDENTIAL_PREFIX_RE.is_match(&current) {
        current = Cow::Owned(
            CREDENTIAL_PREFIX_RE
                .replace_all(&current, "***")
                .into_owned(),
        );
    }

    current
}

/// 在 `line` 中查找**所有**敏感字段的赋值分隔符位置（`=` 或 `:`）。
///
/// 支持紧凑形态（`API_KEY=xxx`、`"api_key": "xxx"`、`password: xxx`）与 TOML/配置常见带空格形态
/// （`api_key = "xxx"`、`password = xxx`），同时跳过 `==` 比较与 Rust `::` 路径分隔符避免误伤代码。
fn find_secret_assignments(line: &str) -> Vec<(usize, bool)> {
    let mut out = Vec::new();
    let mut seg_start: Option<usize> = None;
    let mut prev_seg: Option<&str> = None;
    // 以哨兵空白结尾，统一刷新最后一段
    for (i, c) in line
        .char_indices()
        .chain(std::iter::once((line.len(), ' ')))
    {
        if !c.is_whitespace() {
            seg_start.get_or_insert(i);
            continue;
        }
        if let Some(start) = seg_start.take() {
            let seg = &line[start..i];
            let mut matched_in_seg = false;
            // 1. 空格分隔形态：`api_key = "value"` / `api_key : value`
            if let Some(prev) = prev_seg
                && is_secret_key(prev)
                && ((seg == "=" || (seg.starts_with('=') && !seg.starts_with("==")))
                    || (seg == ":" || (seg.starts_with(':') && !seg.starts_with("::"))))
            {
                out.push((start, seg.starts_with(':')));
                matched_in_seg = true;
            }
            // 2. 紧凑形态：`API_KEY=value` / `"api_key": "value"` / `password: value`
            if !matched_in_seg {
                let seg_bytes = seg.as_bytes();
                for (rel, sc) in seg.char_indices() {
                    if sc != '=' && sc != ':' {
                        continue;
                    }
                    let prev_b = rel
                        .checked_sub(1)
                        .and_then(|idx| seg_bytes.get(idx))
                        .copied();
                    let next_b = seg_bytes.get(rel + 1).copied();
                    if sc == '='
                        && (matches!(prev_b, Some(b'=' | b'!' | b'<' | b'>'))
                            || matches!(next_b, Some(b'=' | b'>')))
                    {
                        continue;
                    }
                    if sc == ':' && (prev_b == Some(b':') || next_b == Some(b':')) {
                        continue;
                    }
                    if is_secret_key(&seg[..rel]) {
                        out.push((start + rel, sc == ':'));
                        break;
                    }
                }
            }
            prev_seg = Some(seg);
        }
    }
    out
}

/// 把各敏感赋值的 value 部分替换为 `***`，保留 KEY、分隔符及周边 JSON/日志上下文。
///
/// 值边界策略：
/// - 引号包裹（`"..."` / `'...'`）：支持转义引号，保留外层引号并将内部值替换为 `***`（保持 JSON/TOML 语法完整）；
///   未闭合引号按 fail-closed 脱敏至下一敏感键或行尾；
/// - 非引号值：脱敏至首个空白或结构分隔符（`,` / `;` / `}` / `]` / `)` / `"` / `'`），避免吞掉同行后续正常日志或 JSON 闭合符。
fn redact_assignments(line: &str, assigns: &[(usize, bool)]) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut cursor = 0usize;
    for (idx, &(sep_idx, _)) in assigns.iter().enumerate() {
        if sep_idx < cursor {
            continue;
        }
        let next_key_bound = if idx + 1 < assigns.len() {
            let next_sep = assigns[idx + 1].0;
            line[..next_sep]
                .rfind(char::is_whitespace)
                .map_or(next_sep, |wi| {
                    wi + (line[wi..].len() - line[wi..].trim_start().len())
                })
        } else {
            line.len()
        };

        out.push_str(&line[cursor..sep_idx]);
        let sep = &line[sep_idx..=sep_idx];
        let rest = &line[sep_idx + 1..];
        let ws_len = rest.len() - rest.trim_start().len();
        let v_start = sep_idx + 1 + ws_len;
        out.push_str(sep);
        out.push_str(&line[sep_idx + 1..v_start]);

        if v_start >= line.len() {
            cursor = line.len();
            continue;
        }

        if let q @ (b'"' | b'\'') = bytes[v_start] {
            // 扫描匹配未转义闭引号；保留外层引号避免破坏 JSON/TOML 结构
            let mut pos = v_start + 1;
            let mut escaped = false;
            let mut closed_at = None;
            while pos < line.len() {
                let b = bytes[pos];
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == q {
                    closed_at = Some(pos);
                    break;
                }
                pos += 1;
            }
            if let Some(close_idx) = closed_at {
                out.push(q as char);
                out.push_str("***");
                out.push(q as char);
                cursor = close_idx + 1;
            } else {
                out.push(q as char);
                out.push_str("***");
                cursor = next_key_bound.max(v_start + 1);
            }
        } else {
            let slice = &line[v_start..next_key_bound.max(v_start)];
            let rel_end = slice
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, ',' | ';' | '}' | ']' | ')' | '"' | '\'')
                })
                .unwrap_or(slice.len());
            if rel_end > 0 {
                out.push_str("***");
                cursor = v_start + rel_end;
            } else {
                cursor = v_start;
            }
        }
    }
    out.push_str(&line[cursor.min(line.len())..]);
    out
}

/// 字段名是否含敏感关键词。
///
/// 把字段名中的 `-`/空白归一化为 `_` 后再匹配（如 `Api-Key` → `api_key`），
/// 常见 ASCII 短键走栈缓冲零堆分配，避免大文件逐行扫描产生百万次 `String` 分配。
fn is_secret_key(key: &str) -> bool {
    if key.len() < 5 {
        return false;
    }
    if key.is_ascii() && key.len() <= 128 {
        let mut buf = [0u8; 128];
        for (dst, &b) in buf.iter_mut().zip(key.as_bytes()) {
            *dst = match b {
                b'-' | b' ' | b'\t' => b'_',
                other => other.to_ascii_lowercase(),
            };
        }
        let normalized = std::str::from_utf8(&buf[..key.len()]).unwrap_or("");
        return SECRET_KEYWORDS.iter().any(|kw| normalized.contains(kw));
    }
    let normalized: String = key
        .to_lowercase()
        .chars()
        .map(|c| {
            if c == '-' || c.is_whitespace() {
                '_'
            } else {
                c
            }
        })
        .collect();
    SECRET_KEYWORDS.iter().any(|kw| normalized.contains(kw))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn redact_env_file() {
        let input = "API_KEY=sk-1234567890\nTOKEN=abc\nPORT=8080\n";
        let out = redact(input);
        assert!(out.contains("API_KEY=***"));
        assert!(out.contains("TOKEN=***"));
        assert!(out.contains("PORT=8080")); // 非敏感字段不脱敏
    }

    #[test]
    fn redact_yaml_style() {
        let input = "password: hunter2\nname: bob\n";
        let out = redact(input);
        assert!(out.contains("password: ***"));
        assert!(out.contains("name: bob"));
    }

    #[test]
    fn redact_bearer_token() {
        let input = "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig\n";
        let out = redact(input);
        assert!(out.contains("Bearer ***"));
        // 注意：`Authorization:` 字段名不含 SECRET_KEYWORDS，所以仅 Bearer 部分被替换
        assert!(!out.contains("eyJhbGciOiJIUzI1NiJ9"));
    }

    #[test]
    fn redact_aws_akia() {
        let input = "aws_access_key_id = AKIAIOSFODNN7EXAMPLE\n";
        let out = redact(input);
        // `aws_access_key_id` 含 `access_key` → 整体脱敏为 ***
        assert!(out.contains("aws_access_key_id = ***"));
        assert!(!out.contains("AKIAIOSFODNN7EXAMPLE"));
    }

    #[test]
    fn redact_aws_akia_inline() {
        // 字段名非敏感，但值匹配 AKIA 模式
        let input = "key: AKIAIOSFODNN7EXAMPLE\n";
        let out = redact(input);
        // `key` 不含 SECRET_KEYWORDS，但 AKIA 模式匹配兜底
        assert!(!out.contains("AKIA") || out.contains("***"));
    }

    #[test]
    fn redact_no_trailing_newline() {
        let input = "API_KEY=sk-test";
        let out = redact(input);
        assert!(!out.ends_with('\n'));
        assert_eq!(out, "API_KEY=***");
    }

    #[test]
    fn redact_preserves_nonsecret_content() {
        let input = "Hello world\nThis is a normal line\n";
        let out = redact(input);
        assert_eq!(out, input);
    }

    #[test]
    fn redact_mixed_case_key() {
        let input = "Api-Key: sk-test\nSECRET_TOKEN=abc\n";
        let out = redact(input);
        assert!(out.contains("Api-Key: ***"));
        assert!(out.contains("SECRET_TOKEN=***"));
    }

    #[test]
    fn redact_quoted_value() {
        // 引号包裹的值也应脱敏
        let input = "PASSWORD=\"hunter2\"\n";
        let out = redact(input);
        assert!(out.contains("PASSWORD="));
        assert!(out.contains("***"));
        assert!(!out.contains("hunter2"));
    }

    #[test]
    fn redact_multiple_assignments_on_one_line() {
        let input = "PORT=8080 API_KEY=sk-secret123\n";
        let out = redact(input);
        assert!(out.contains("PORT=8080"));
        assert!(out.contains("API_KEY="));
        assert!(!out.contains("sk-secret123"));
    }

    #[test]
    fn redact_two_secrets_on_one_line() {
        let input = "API_TOKEN=aaa SECRET_KEY=bbb\n";
        let out = redact(input);
        assert!(out.contains("API_TOKEN="));
        assert!(out.contains("SECRET_KEY="));
        assert!(!out.contains("aaa") && !out.contains("bbb"));
    }

    #[test]
    fn redact_url_userinfo_password() {
        // URL 嵌入凭证——键名 DATABASE_URL 不含
        // SECRET_KEYWORDS，字段赋值模式漏检；密码必须脱敏
        let input = "DATABASE_URL=postgres://user:s3cret@db.example.com:5432/app\n";
        let out = redact(input);
        assert!(!out.contains("s3cret"), "URL 密码不得保留: {out}");
        assert!(out.contains("user:***@"), "应保留 user 并脱敏密码: {out}");
    }

    #[test]
    fn redact_url_userinfo_keeps_single_user() {
        // 单段 user@（无密码）形态不误伤：git@github.com 等
        let input = "GIT_URL=git@github.com:user/repo.git\n";
        let out = redact(input);
        assert_eq!(out, input, "无密码的 user@ 形态不应脱敏");
    }

    #[test]
    fn redact_url_userinfo_password_with_at() {
        // 密码含 `@` 时此前只脱敏到第一个 `@`，
        // `word@host` 段裸露。放宽密码字符集后整段 userinfo 脱敏。
        let input = "DATABASE_URL=postgres://user:pass@word@db.example.com/app\n";
        let out = redact(input);
        assert!(!out.contains("pass@word"), "含 @ 的密码不得保留: {out}");
        assert!(out.contains("user:***@"), "应保留 user 并脱敏: {out}");
        assert!(out.contains("db.example.com"), "host 应保留: {out}");
    }

    #[test]
    fn redact_url_userinfo_password_with_slash() {
        // 密码含 `/`（URL 内嵌凭证常见编码形态）同样整体脱敏
        let input = "DB_URL=postgres://admin:p/ss@host:5432/x\n";
        let out = redact(input);
        assert!(!out.contains("p/ss"), "含 / 的密码不得保留: {out}");
        assert!(out.contains("admin:***@"), "应保留 user 并脱敏: {out}");
    }

    #[test]
    fn redact_pem_private_key_block() {
        //  PEM 私钥是多行凭证——逐行脱敏漏检 base64 载荷。
        // 头尾 marker 保留（可辨识），载荷整体替换为 ***。
        let pem = "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA7D+Y\nsuper-secret-base64\n-----END RSA PRIVATE KEY-----\n";
        let out = redact(pem);
        assert!(out.contains("-----BEGIN RSA PRIVATE KEY-----"), "{out}");
        assert!(out.contains("-----END RSA PRIVATE KEY-----"), "{out}");
        assert!(
            !out.contains("MIIEowIBAAKCAQEA7D+Y"),
            "base64 载荷不得保留: {out}"
        );
        assert!(!out.contains("super-secret"), "载荷不得保留: {out}");
        assert!(out.contains("***"), "应整体替换为 ***: {out}");
    }

    #[test]
    fn redact_openssh_private_key_block() {
        // OPENSSH 变体同样命中
        let pem = "-----BEGIN OPENSSH PRIVATE KEY-----\nYWJjZGVmMTIzNDU2Cg==\n-----END OPENSSH PRIVATE KEY-----\n";
        let out = redact(pem);
        assert!(!out.contains("YWJjZGVmMTIzNDU2"), "{out}");
        assert!(out.contains("OPENSSH PRIVATE KEY"), "{out}");
    }

    #[test]
    fn redact_known_credential_prefixes() {
        // sk-/ghp_/github_pat_/xoxb- 前缀凭证
        // 在 policy::redact 路径（shell.background/output、fs.read）必须脱敏——
        // 此前仅 shell.run 的本地 redact_secrets 覆盖，两套规则不同步。
        for (input, secret) in [
            (
                "ghp_abcdef1234567890abcdef1234\n",
                "ghp_abcdef1234567890abcdef1234",
            ),
            (
                "token: sk-abcdefghijklmnopqrstuvwx\n",
                "sk-abcdefghijklmnopqrstuvwx",
            ),
            ("auth=xoxb-1234-5678-9012\n", "xoxb-1234-5678-9012"),
            (
                "github_pat_11ABC_DEFghijklmnopqrstuvwxyz\n",
                "github_pat_11ABC_DEFghijklmnopqrstuvwxyz",
            ),
        ] {
            let out = redact(input);
            assert!(!out.contains(secret), "前缀凭证不得保留: {out}");
        }
        let ctx = redact("build ok at /tmp/x\n");
        assert_eq!(ctx, "build ok at /tmp/x\n");
    }

    #[test]
    fn redact_mixed_pem_and_inline_secrets_no_early_return() {
        let input = "\
-----BEGIN RSA PRIVATE KEY-----
MIIEowIBAAKCAQEA7D+Y
-----END RSA PRIVATE KEY-----
API_KEY=sk-proj-abc123456789
Authorization: Bearer tok123 postgres://u:p4ss@db.local/app AKIAIOSFODNN7EXAMPLE sk-ant-api03-xyz98765
";
        let out = redact(input);
        assert!(!out.contains("MIIEowIBAAKCAQEA7D+Y"));
        assert!(!out.contains("sk-proj-abc123456789"));
        assert!(!out.contains("tok123"));
        assert!(!out.contains("p4ss"));
        assert!(!out.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!out.contains("sk-ant-api03-xyz98765"));
    }

    #[test]
    fn redact_preserves_json_structure_inline_context_and_catches_spaced_toml() {
        // 1. JSON 键值脱敏保留合法 JSON 与后续字段
        let json_in = r#"{"api_key": "supersecret123", "level": "info"}"#;
        let json_out = redact(json_in);
        assert_eq!(json_out, r#"{"api_key": "***", "level": "info"}"#);
        let parsed: serde_json::Value = serde_json::from_str(&json_out).expect("valid json");
        assert_eq!(parsed["level"], "info");
        // 幂等二次脱敏不破坏闭合引号
        assert_eq!(redact(&json_out), json_out);

        // 2. 同行日志上下文保留（不吞掉后续文本）
        let log_out = redact("found API_KEY=sk-secret-1234567890abcdef in parser.rs");
        assert_eq!(log_out, "found API_KEY=*** in parser.rs");

        // 3. TOML 空格赋值 `api_key = "custom-key"` 必须脱敏
        let toml_out = redact("api_key = \"my-custom-provider-secret\"\nmodel = \"gpt-4o\"\n");
        assert!(
            !toml_out.contains("my-custom-provider-secret"),
            "{toml_out}"
        );
        assert!(toml_out.contains("api_key = \"***\""), "{toml_out}");
        assert!(toml_out.contains("model = \"gpt-4o\""), "{toml_out}");

        // 4. Rust 路径分隔符 `::` 与相等比较 `==` 不误伤
        let rust_code = "let t = CancellationToken::new();\nif token == \"ok\" {}";
        assert_eq!(redact(rust_code), rust_code);
    }
}
