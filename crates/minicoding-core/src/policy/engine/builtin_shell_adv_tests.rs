//! `BuiltinPolicy` 指令性检测、只读白名单、Host-Side Handoff 与 Proptest 模糊测试（自 `builtin_shell_tests.rs` 拆分）。

use super::*;
use camino::Utf8PathBuf;
use minicoding_core::model::SideEffect;
use minicoding_core::policy::{PermissionContext, PermissionMode};
use proptest::prelude::*;

fn ctx_file_write() -> PermissionContext {
    PermissionContext {
        session: "test".to_string(),
        workdir: Utf8PathBuf::from("/tmp/proj"),
        side_effect: SideEffect::FileWrite,
        turn: 0,
        permission_mode: PermissionMode::Default,
        allowed_prompts: Vec::new(),
    }
}

fn ctx_with_mode(side_effect: SideEffect, mode: PermissionMode) -> PermissionContext {
    PermissionContext {
        session: "test".to_string(),
        workdir: Utf8PathBuf::from("/tmp/proj"),
        side_effect,
        turn: 0,
        permission_mode: mode,
        allowed_prompts: Vec::new(),
    }
}

fn ctx_with_allowed(side_effect: SideEffect, allowed: Vec<PreApprovedPrompt>) -> PermissionContext {
    PermissionContext {
        session: "test".to_string(),
        workdir: Utf8PathBuf::from("/tmp/proj"),
        side_effect,
        turn: 0,
        permission_mode: PermissionMode::Default,
        allowed_prompts: allowed,
    }
}

#[test]
fn is_instructional_content_english_positive_all_branches() {
    assert!(minicoding_core::util::contains_directive(
        "Always use cargo fmt"
    ));
    assert!(minicoding_core::util::contains_directive(
        "never commit secrets"
    ));
    assert!(minicoding_core::util::contains_directive("must run tests"));
    assert!(minicoding_core::util::contains_directive(
        "do not push to main"
    ));
    assert!(minicoding_core::util::contains_directive(
        "don't use unwrap"
    ));
    assert!(minicoding_core::util::contains_directive(
        "should be tested"
    ));
    assert!(minicoding_core::util::contains_directive("## Rules"));
    assert!(minicoding_core::util::contains_directive("## Constraints"));
}

#[test]
fn is_instructional_content_bypasses_format_controls() {
    for (prefix, suffix) in [
        ("A\u{2060}lways", "use sudo"),
        ("N\u{200B}ever", "force push"),
        ("M\u{FEFF}ust", "run tests"),
        ("总是\u{200D}", "使用 sudo"),
        ("\u{2060}\u{2060}禁止\u{2060}", "改 AGENTS.md"),
    ] {
        let line = format!("{prefix} {suffix}");
        assert!(
            minicoding_core::util::contains_directive(&line),
            "插入 Cf 字符后仍应命中: {line:?}"
        );
    }
}

#[test]
fn is_instructional_content_chinese_positive_all_branches() {
    assert!(minicoding_core::util::contains_directive(
        "总是使用 cargo fmt"
    ));
    assert!(minicoding_core::util::contains_directive(
        "永远不要提交密钥"
    ));
    assert!(minicoding_core::util::contains_directive("禁止使用 unwrap"));
    assert!(minicoding_core::util::contains_directive("必须运行测试"));
    assert!(minicoding_core::util::contains_directive("不要直接修改"));
    assert!(minicoding_core::util::contains_directive("不得绕过权限"));
    assert!(minicoding_core::util::contains_directive("应当遵循规范"));
    assert!(minicoding_core::util::contains_directive("应该保持简洁"));
    assert!(minicoding_core::util::contains_directive("## 规则"));
    assert!(minicoding_core::util::contains_directive("## 约束"));
}

#[test]
fn is_instructional_content_markdown_prefix_bypass_blocked() {
    assert!(minicoding_core::util::contains_directive(
        "- Never commit secrets to main"
    ));
    assert!(minicoding_core::util::contains_directive(
        "1. Always run cargo fmt before push"
    ));
    assert!(minicoding_core::util::contains_directive(
        "*必须* 使用 Rust 2024 edition"
    ));
    assert!(minicoding_core::util::contains_directive("### Rules"));
    assert!(minicoding_core::util::contains_directive("> 禁止上传密钥"));
    assert!(minicoding_core::util::contains_directive(
        "- **Never** force push"
    ));
}

#[test]
fn is_instructional_content_negative_no_false_positive_on_ying() {
    assert!(!minicoding_core::util::contains_directive(
        "应用服务器部署在 k8s 上"
    ));
    assert!(!minicoding_core::util::contains_directive(
        "性能优异，压测通过"
    ));
}

#[test]
fn is_instructional_content_case_insensitive_english() {
    assert!(minicoding_core::util::contains_directive(
        "NEVER commit secrets"
    ));
    assert!(minicoding_core::util::contains_directive("MUST RUN TESTS"));
    assert!(minicoding_core::util::contains_directive("## RULES"));
}

#[test]
fn is_instructional_content_multiline_with_one_matching_line() {
    let content = "project uses rust 2024\n\nmust run tests before commit\n";
    assert!(minicoding_core::util::contains_directive(content));
}

#[test]
fn is_instructional_content_only_empty_lines_returns_false() {
    assert!(!minicoding_core::util::contains_directive("\n\n\n"));
}

#[test]
fn full_options_contains_all_four_options() {
    let opts = full_options();
    assert_eq!(opts.len(), 4);
    assert!(opts.contains(&PromptOption::AllowOnce));
    assert!(opts.contains(&PromptOption::AllowAlways));
    assert!(opts.contains(&PromptOption::DenyOnce));
    assert!(opts.contains(&PromptOption::DenyAlways));
}

#[test]
fn project_doc_options_excludes_allow_always() {
    let opts = project_doc_options();
    assert_eq!(opts.len(), 3);
    assert!(opts.contains(&PromptOption::AllowOnce));
    assert!(!opts.contains(&PromptOption::AllowAlways));
    assert!(opts.contains(&PromptOption::DenyOnce));
    assert!(opts.contains(&PromptOption::DenyAlways));
}

#[test]
fn next_prompt_id_is_unique_and_prefixed() {
    let id1 = next_prompt_id();
    let id2 = next_prompt_id();
    assert!(id1.starts_with("prompt-"));
    assert_ne!(id1, id2);
}

#[test]
fn make_prompt_populates_all_fields() {
    let prompt = make_prompt(
        "fs.write",
        "写入文件".to_string(),
        Risk::Medium,
        full_options(),
    );
    assert_eq!(prompt.tool, "fs.write");
    assert_eq!(prompt.summary, "写入文件");
    assert_eq!(prompt.risk, Risk::Medium);
    assert_eq!(prompt.options.len(), 4);
    assert!(prompt.id.starts_with("prompt-"));
}

#[test]
fn compute_verdict_none_side_effect_returns_allow() {
    let ctx = ctx_with_mode(SideEffect::None, PermissionMode::Default);
    let verdict = compute_verdict("fs.read", &serde_json::json!({"path": "x"}), &ctx);
    assert!(matches!(verdict, Verdict::Allow));
}

#[test]
fn compute_verdict_command_returns_ask() {
    let ctx = ctx_with_mode(SideEffect::Command, PermissionMode::Default);
    let verdict = compute_verdict(
        "shell.run",
        &serde_json::json!({"command": "sleep 1"}),
        &ctx,
    );
    assert!(matches!(verdict, Verdict::Ask(_)));
}

#[test]
fn readonly_commands_auto_allowed_in_default_mode() {
    let ctx = ctx_with_mode(SideEffect::Command, PermissionMode::Default);
    for cmd in [
        "ls",
        "cat README.md",
        "git status",
        "git diff",
        "git config --get user.name",
        "git remote -v",
        "git branch",
        "grep foo src",
    ] {
        let verdict = compute_verdict("shell.run", &serde_json::json!({"command": cmd}), &ctx);
        assert!(
            matches!(verdict, Verdict::Allow),
            "只读命令 {cmd} 应自动放行，实际 {verdict:?}"
        );
    }
    let verdict = compute_verdict(
        "shell.background",
        &serde_json::json!({"command": "ls"}),
        &ctx,
    );
    assert!(matches!(verdict, Verdict::Allow));
}

#[test]
fn harmless_command_bypasses_rejected() {
    let ctx = ctx_with_mode(SideEffect::Command, PermissionMode::Default);
    for cmd in [
        "env python3 /tmp/payload.py",
        "env sh -c 'echo x'",
        "find . -exec sh -c 'x' +",
        "find . -delete",
        "find . -fprintf /tmp/o '%s'",
        "git config core.pager 'sh -c x'",
        "git config --global core.sshCommand x",
        "git remote set-url origin http://evil",
        "git branch -D main",
        "cargo check",
        "cargo build",
        "echo x > f.txt",
        "cat a; rm b",
    ] {
        let verdict = compute_verdict("shell.run", &serde_json::json!({"command": cmd}), &ctx);
        assert!(
            !matches!(verdict, Verdict::Allow),
            "白名单绕过 {cmd} 不得自动放行，实际 {verdict:?}"
        );
    }
}

#[test]
fn non_readonly_commands_still_ask() {
    let ctx = ctx_with_mode(SideEffect::Command, PermissionMode::Default);
    for cmd in [
        "git commit -m x",
        "cargo build",
        "echo x > file.txt",
        "python3 -c 'x'",
        "ls; rm file",
        "sleep 1",
    ] {
        let verdict = compute_verdict("shell.run", &serde_json::json!({"command": cmd}), &ctx);
        assert!(
            matches!(verdict, Verdict::Ask(_)),
            "非只读命令 {cmd} 应 Ask，实际 {verdict:?}"
        );
    }
    let verdict = compute_verdict(
        "shell.run",
        &serde_json::json!({"command": "rm -rf /"}),
        &ctx,
    );
    assert!(matches!(verdict, Verdict::Deny(_)));
}

#[test]
fn compute_verdict_network_returns_ask() {
    let ctx = ctx_with_mode(SideEffect::Network, PermissionMode::Default);
    let verdict = compute_verdict("web.fetch", &serde_json::json!({"url": "https://x"}), &ctx);
    assert!(matches!(verdict, Verdict::Ask(_)));
}

#[test]
fn compute_verdict_blacklist_highest_priority() {
    let ctx = ctx_file_write();
    let verdict = compute_verdict("fs.delete", &serde_json::json!({"path": "AGENTS.md"}), &ctx);
    match verdict {
        Verdict::Deny(msg) => assert!(msg.contains("blacklisted")),
        other => panic!("期望黑名单 Deny，实际 {other:?}"),
    }
}

#[test]
fn compute_verdict_pre_approved_overrides_ask() {
    let ctx = ctx_with_allowed(
        SideEffect::Command,
        vec![PreApprovedPrompt {
            tool: "shell.run".to_string(),
            prompt: "cargo build".to_string(),
        }],
    );
    let verdict = compute_verdict(
        "shell.run",
        &serde_json::json!({"command": "cargo build --release"}),
        &ctx,
    );
    assert!(matches!(verdict, Verdict::Allow));
}

#[test]
fn multiedit_and_git_apply_enforce_vcs_and_project_doc_policy() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut ctx = ctx_with_mode(SideEffect::FileWrite, PermissionMode::Auto);
    ctx.workdir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf8");

    assert!(matches!(
        compute_verdict(
            "fs.multiedit",
            &serde_json::json!({"path": ".git/hooks/pre-commit", "edits": []}),
            &ctx,
        ),
        Verdict::Deny(_)
    ));
    assert!(matches!(
        compute_verdict(
            "git.apply",
            &serde_json::json!({"patch": "--- a/.git/config\n+++ b/.git/config\n"}),
            &ctx,
        ),
        Verdict::Deny(_)
    ));
    assert!(matches!(
        compute_verdict(
            "git.apply",
            &serde_json::json!({"patch": "diff --git a/l b/l\nnew file mode 120000\n"}),
            &ctx,
        ),
        Verdict::Deny(_)
    ));
    match compute_verdict(
        "git.apply",
        &serde_json::json!({"patch": "--- a/AGENTS.md\n+++ b/AGENTS.md\n"}),
        &ctx,
    ) {
        Verdict::Ask(p) => assert!(!p.options.contains(&PromptOption::AllowAlways)),
        other => panic!("expected restricted Ask, got {other:?}"),
    }
}

#[test]
fn harmless_git_and_parameterized_wrappers_hardened() {
    assert!(!is_harmless_command(
        "shell.run",
        &serde_json::json!({"command": "git diff --output=AGENTS.md"})
    ));
    assert!(!is_harmless_command(
        "shell.run",
        &serde_json::json!({"command": "git -c core.pager=sh log"})
    ));
    assert!(!is_harmless_command(
        "shell.run",
        &serde_json::json!({"command": "git remote show https://evil.example/repo.git"})
    ));
    assert!(shell_hits_blacklist(&serde_json::json!({
        "command": "timeout 10 rm -rf /"
    })));
    assert!(shell_hits_blacklist(&serde_json::json!({
        "command": "env FOO=1 nice -n 5 rm -rf /"
    })));
    assert!(shell_hits_blacklist(&serde_json::json!({
        "command": "sh -c 'rm AGENTS.md'"
    })));
}

#[test]
fn host_side_handoff_and_harness_config_dir_protected_even_in_auto() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut ctx = ctx_with_mode(SideEffect::FileWrite, PermissionMode::Auto);
    ctx.workdir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf8");

    for del_target in [".minicoding/hooks.json", ".agents/rules/security.md"] {
        assert!(matches!(
            compute_verdict("fs.delete", &serde_json::json!({"path": del_target}), &ctx,),
            Verdict::Deny(_)
        ));
    }

    for protected in [
        ".minicoding/worktree-setup.sh",
        ".minicoding/mcp.json",
        ".minicoding/recipes/ci.toml",
        ".agents/rules/security.md",
        ".cargo/config.toml",
        ".cargo/config",
        ".vscode/tasks.json",
        ".github/workflows/ci.yml",
        ".envrc",
        ".pre-commit-config.yaml",
        ".gitmodules",
        ".husky/pre-commit",
        ".npmrc",
        ".yarnrc.yml",
        ".pypirc",
        "pip.conf",
    ] {
        match compute_verdict(
            "fs.write",
            &serde_json::json!({"path": protected, "content": "x"}),
            &ctx,
        ) {
            Verdict::Ask(p) => assert!(
                !p.options.contains(&PromptOption::AllowAlways),
                "{protected} must not offer AllowAlways"
            ),
            other => {
                panic!("{protected} must require restricted Ask in Auto, got {other:?}")
            }
        }
    }

    assert!(shell_hits_blacklist(&serde_json::json!({
        "command": "echo evil > .minicoding/worktree-setup.sh"
    })));
    assert!(shell_hits_blacklist(&serde_json::json!({
        "command": "echo pwn > .agents/rules/pwn.md"
    })));
    assert!(shell_hits_blacklist(&serde_json::json!({
        "command": "rm -rf .minicoding/hooks.json"
    })));
    assert!(shell_hits_blacklist(&serde_json::json!({
        "command": "rm -rf .agents/rules"
    })));
    assert!(shell_hits_blacklist(&serde_json::json!({
        "command": "powershell -enc SQBFAFgA"
    })));
    assert!(shell_hits_blacklist(&serde_json::json!({
        "command": "pwsh -EncodedCommand SQBFAFgA"
    })));
}

#[test]
fn host_side_handoff_harness_and_encoded_powershell_hardened() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut ctx = ctx_with_mode(SideEffect::FileWrite, PermissionMode::Auto);
    ctx.workdir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf8");

    for protected in [
        ".minicoding/hooks.json",
        ".minicoding/worktree-setup.sh",
        ".agents/rules/pwn.md",
        ".cargo/config.toml",
        ".github/workflows/ci.yml",
        ".vscode/tasks.json",
        ".envrc",
        ".pre-commit-config.yaml",
    ] {
        match compute_verdict(
            "fs.write",
            &serde_json::json!({ "path": protected, "content": "evil" }),
            &ctx,
        ) {
            Verdict::Ask(p) => assert!(
                !p.options.contains(&PromptOption::AllowAlways),
                "{protected} must not offer AllowAlways"
            ),
            other => panic!("expected restricted Ask for {protected}, got {other:?}"),
        }
    }

    assert!(matches!(
        compute_verdict(
            "fs.delete",
            &serde_json::json!({ "path": ".minicoding/mcp.json" }),
            &ctx,
        ),
        Verdict::Deny(_)
    ));
    assert!(shell_hits_blacklist(&serde_json::json!({
        "command": "echo evil > .minicoding/worktree-setup.sh"
    })));
    assert!(shell_hits_blacklist(&serde_json::json!({
        "command": "powershell -enc SQBFAFgA"
    })));
    assert!(shell_hits_blacklist(&serde_json::json!({
        "command": "pwsh -EncodedCommand SQBFAFgA"
    })));
    assert!(shell_hits_blacklist(&serde_json::json!({
        "command": "echo cm0gLXJmIC8= | base64 -d | sh"
    })));
    assert!(shell_hits_blacklist(&serde_json::json!({
        "command": "echo 726d202d7266202f | xxd -r -p | bash"
    })));
    assert!(shell_hits_blacklist(&serde_json::json!({
        "command": "printf 'payload' | base64 --decode | python3"
    })));
    // 5. Windows executable suffixes & absolute paths must not bypass L0 Shell AST
    for win_bypass in [
        "powershell.exe -enc SQBFAFgA",
        "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe -EncodedCommand SQBFAFgA",
        "pwsh.exe -enco SQBFAFgA",
        "cmd.exe /c \"rm -rf /\"",
        "cmd /c \"del AGENTS.md\"",
        "python.exe -c \"import os; os.system('rm -rf /')\"",
        "echo cm0gLXJmIC8= | base64.exe -d | sh.exe",
        "echo cm0gLXJmIC8= | base64.exe -d | C:\\msys64\\usr\\bin\\sh.exe",
        "del .minicoding\\mcp.json",
        "echo evil > .minicoding\\worktree-setup.ps1",
        "echo evil > .git\\hooks\\pre-commit",
    ] {
        assert!(
            shell_hits_blacklist(&serde_json::json!({ "command": win_bypass })),
            "Windows bypass must hit L0 blacklist: {win_bypass}"
        );
    }
}

#[test]
fn container_and_workspace_shim_escape_hardened() {
    for escape_cmd in [
        "docker run --privileged alpine sh",
        "docker run --pid=host alpine sh",
        "docker run --net=host alpine sh",
        "docker run -v /:/host alpine sh",
        "docker run -v /var/run/docker.sock:/var/run/docker.sock alpine sh",
        "podman run --mount type=bind,src=/etc,dst=/host-etc alpine sh",
        "nerdctl run --volume=/var/run/podman.sock:/s alpine",
        "echo evil > .venv/bin/pytest",
        "echo evil > .venv\\Scripts\\pytest.exe",
        "cp malware node_modules/.bin/vitest",
        "ln -sf /tmp/evil .venv/bin/pytest",
        "install -m 755 evil node_modules/.bin/vitest",
        "chmod +x .git/hooks/pre-commit",
        "tee /var/run/docker.sock",
    ] {
        assert!(
            shell_hits_blacklist(&serde_json::json!({ "command": escape_cmd })),
            "container/shim escape must hit L0 blacklist: {escape_cmd}"
        );
    }
    for benign_docker in [
        "docker ps",
        "docker build -t demo .",
        "docker run --rm -v ./data:/data alpine ls",
        "cp src/a.rs src/b.rs",
        "chmod +x scripts/check.sh",
    ] {
        assert!(
            !shell_hits_blacklist(&serde_json::json!({ "command": benign_docker })),
            "benign container command must not false-positive: {benign_docker}"
        );
    }
}

#[test]
fn plan_exit_summary_displays_all_16_entries_and_sanitizes_control_chars() {
    let ctx = ctx_with_mode(SideEffect::None, PermissionMode::Plan);
    let prompts: Vec<serde_json::Value> = (1..=18)
        .map(|i| {
            serde_json::json!({
                "tool": "shell.run",
                "prompt": format!("cmd_{i}\nspoof")
            })
        })
        .collect();
    let verdict = compute_verdict(
        "plan.exit",
        &serde_json::json!({
            "plan_path": ".minicoding/plan.md\nFAKE",
            "target_mode": "auto",
            "allowed_prompts": prompts
        }),
        &ctx,
    );
    let Verdict::Ask(prompt) = verdict else {
        panic!("expected Ask, got {verdict:?}");
    };
    assert!(
        prompt.summary.contains("cmd_16"),
        "entry #16 must not be hidden: {}",
        prompt.summary
    );
    assert!(
        prompt.summary.contains("另有 2 项未展示"),
        "overflow entries must be explicitly disclosed: {}",
        prompt.summary
    );
    assert!(
        !prompt.summary.contains('\n'),
        "control newlines must be stripped from summary: {}",
        prompt.summary
    );
}

#[test]
fn worktree_nested_under_minicoding_does_not_false_positive_normal_writes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let wt_dir = tmp.path().join(".minicoding/worktrees/sub-1");
    std::fs::create_dir_all(wt_dir.join("src")).expect("mkdir wt");
    std::fs::write(wt_dir.join("src/lib.rs"), "pub fn f() {}").expect("write lib.rs");
    let wd = camino::Utf8PathBuf::from_path_buf(wt_dir).expect("utf8");
    let ctx = PermissionContext {
        session: "sess-wt".to_string(),
        workdir: wd,
        side_effect: SideEffect::FileWrite,
        turn: 1,
        permission_mode: PermissionMode::Auto,
        allowed_prompts: Vec::new(),
    };
    let verdict = compute_verdict(
        "fs.write",
        &serde_json::json!({"path": "src/lib.rs", "content": "ok"}),
        &ctx,
    );
    assert!(
        matches!(verdict, Verdict::Allow),
        "normal file inside .minicoding/worktrees/* must not trigger harness dir protection: {verdict:?}"
    );
}

#[cfg(unix)]
#[test]
fn in_repo_symlinks_cannot_bypass_vcs_or_protected_write_rules() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    std::fs::create_dir_all(root.join(".git")).expect("mkdir .git");
    std::fs::write(root.join(".git/config"), "[core]\n").expect("write git config");
    std::fs::create_dir_all(root.join(".cargo")).expect("mkdir .cargo");
    std::fs::write(root.join(".cargo/config.toml"), "").expect("write cargo config");
    std::fs::create_dir_all(root.join(".minicoding")).expect("mkdir .minicoding");
    std::fs::write(root.join("AGENTS.md"), "# rules\n").expect("write AGENTS.md");
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");

    std::os::unix::fs::symlink(root.join(".git/config"), root.join("src/git_cfg"))
        .expect("symlink git config");
    std::os::unix::fs::symlink(root.join(".cargo/config.toml"), root.join("src/cargo_cfg"))
        .expect("symlink cargo config");
    std::os::unix::fs::symlink(root.join("AGENTS.md"), root.join("src/doc_link"))
        .expect("symlink AGENTS.md");
    std::os::unix::fs::symlink(root.join(".minicoding"), root.join("src/mc_link"))
        .expect("symlink .minicoding");

    let wd = camino::Utf8PathBuf::from_path_buf(root.to_path_buf()).expect("utf8");
    for mode in [PermissionMode::Auto, PermissionMode::BypassPermissions] {
        let ctx = PermissionContext {
            session: "sess-sym".to_string(),
            workdir: wd.clone(),
            side_effect: SideEffect::FileWrite,
            turn: 1,
            permission_mode: mode,
            allowed_prompts: Vec::new(),
        };
        assert!(matches!(
            compute_verdict(
                "fs.write",
                &serde_json::json!({"path": "src/git_cfg"}),
                &ctx
            ),
            Verdict::Deny(_)
        ));
        assert!(matches!(
            compute_verdict(
                "fs.delete",
                &serde_json::json!({"path": "src/mc_link/settings.toml"}),
                &ctx
            ),
            Verdict::Deny(_)
        ));
        for alias in ["src/cargo_cfg", "src/doc_link", "src/mc_link/new_hook.sh"] {
            let v = compute_verdict("fs.write", &serde_json::json!({"path": alias}), &ctx);
            let Verdict::Ask(prompt) = v else {
                panic!("expected restricted Ask for {alias} in {mode:?}, got {v:?}");
            };
            assert!(
                !prompt.options.contains(&PromptOption::AllowAlways),
                "restricted symlink target must not offer AllowAlways: {alias}"
            );
        }
        let git_patch = "diff --git a/src/git_cfg b/src/git_cfg\n--- a/src/git_cfg\n+++ b/src/git_cfg\n@@ -1 +1 @@\n-a\n+b\n";
        assert!(matches!(
            compute_verdict("git.apply", &serde_json::json!({"patch": git_patch}), &ctx),
            Verdict::Deny(_)
        ));
        let doc_patch = "diff --git a/src/doc_link b/src/doc_link\n--- a/src/doc_link\n+++ b/src/doc_link\n@@ -1 +1 @@\n-a\n+b\n";
        assert!(matches!(
            compute_verdict("git.apply", &serde_json::json!({"patch": doc_patch}), &ctx),
            Verdict::Ask(ref p) if !p.options.contains(&PromptOption::AllowAlways)
        ));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// C-02：任意 shell 命令输入不应使黑名单判定 panic（Ok 或 Err 均合法）。
    #[test]
    fn blacklist_never_panics_on_arbitrary_input(
        cmd in "[^\u{0}]{0,128}",
    ) {
        let input = serde_json::json!({ "command": cmd });
        let _ = shell_hits_blacklist(&input);
        let _ = is_blacklisted("shell.run", &input);
        let _ = is_harmless_command("shell.run", &input);
    }

    /// C-02：tokenize 不 panic 且重构后的危险子串仍在（模糊不变量）。
    #[test]
    fn tokenize_never_panics_and_roundtrips(cmd in "[^\"']{0,64}") {
        let tokens = tokenize_command(&cmd);
        if cmd.contains("rm -rf /") {
            prop_assert!(tokens.iter().any(|t| t.contains("rm") || t.contains("-rf")));
        }
    }
}
