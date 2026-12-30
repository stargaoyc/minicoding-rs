#!/usr/bin/env python3
"""Static architecture, security-invariant, and code-hygiene metrics collector.

Produces a deterministic JSON report evaluating:
- Workspace size, crate count, god-file distribution (>500 / >1000 LOC)
- AI patch-diary comment density across Rust source files
- Non-test unwrap()/expect() usage and cross-await span.enter() smells
- Security, lifecycle, and protocol invariant checks defined in docs/archive/rfcs/0001-v2-architecture.md .. 0010-internal-structural-debt-reduction.md
"""
from __future__ import annotations

import argparse
import json
import re
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
CRATES_DIR = REPO_ROOT / "crates"

AI_DIARY_PATTERNS = [
    re.compile(r"此前[^。\n]{0,40}(?:现改为|已修|导致|漏|未)"),
    re.compile(r"§\d+-P[0-3]"),
    re.compile(r"\b(?:F|A|B|S)-(?!1-\d+-)\w+\b"),
    re.compile(r"2026-\d{2}-\d{2}\s*(?:收尾|修复|发布修复|更新|二次修复|CI 修复|用户反馈)"),
    re.compile(r"已实测复现"),
    re.compile(r"理论不可达"),
    re.compile(r"拆分反而降低"),
    re.compile(r"口径修正|能力矩阵收拢|诚实边界"),
]

EMOJI_PATTERN = re.compile(r"[\U0001F300-\U0001FAFF\u2600-\u27BF]")


def read_text(rel_path: str) -> str:
    return (REPO_ROOT / rel_path).read_text(encoding="utf-8", errors="replace")


TEST_MOD_PATTERN = re.compile(r"(?m)^#\[cfg\((?:test|all\(test,\s*[^)]+\))\)\]\s*\r?\n\s*mod\s+")


def strip_test_module(content: str) -> str:
    match = TEST_MOD_PATTERN.search(content)
    return content if match is None else content[: match.start()]


def collect_size_and_hygiene_metrics() -> dict:
    rs_files = sorted(CRATES_DIR.rglob("*.rs"))
    total_loc = 0
    god_files_1000: list[dict] = []
    prod_god_files_1000: list[dict] = []
    large_files_500: list[dict] = []
    max_file = {"path": "", "loc": 0}

    ai_diary_lines = 0
    ai_diary_by_file: dict[str, int] = {}
    non_test_unwrap_expect = 0
    unwrap_expect_by_file: dict[str, int] = {}
    emoji_hits = 0

    for path in rs_files:
        rel = path.relative_to(REPO_ROOT).as_posix()
        text = path.read_text(encoding="utf-8", errors="replace")
        lines = text.splitlines()
        loc = len(lines)
        total_loc += loc
        if loc > max_file["loc"]:
            max_file = {"path": rel, "loc": loc}
        is_test_only_file = (
            "/tests/" in rel
            or "/src/testing/" in rel
            or "/benches/" in rel
            or rel.endswith("_tests.rs")
        )
        if loc > 1000:
            god_files_1000.append({"path": rel, "loc": loc})
            if not is_test_only_file:
                prod_god_files_1000.append({"path": rel, "loc": loc})
        elif loc > 500:
            large_files_500.append({"path": rel, "loc": loc})

        file_diary = 0
        for line in lines:
            stripped = line.lstrip()
            if stripped.startswith("//") and any(
                p.search(stripped) for p in AI_DIARY_PATTERNS
            ):
                file_diary += 1
            if EMOJI_PATTERN.search(line):
                emoji_hits += 1
        if file_diary:
            ai_diary_lines += file_diary
            ai_diary_by_file[rel] = file_diary

        prod_code = strip_test_module(text)
        if (
            "/tests/" not in rel
            and "/src/testing/" not in rel
            and "/benches/" not in rel
            and not rel.endswith("_tests.rs")
        ):
            file_unwraps = len(re.findall(r"\.(?:unwrap|expect)\(", prod_code))
            if file_unwraps:
                non_test_unwrap_expect += file_unwraps
                unwrap_expect_by_file[rel] = file_unwraps

    # Also check eval/*.py for emoji noise
    for py_path in sorted((REPO_ROOT / "eval").glob("*.py")):
        if py_path.name in {"arch_metrics.py", "test_arch_invariants.py"}:
            continue
        py_text = py_path.read_text(encoding="utf-8", errors="replace")
        emoji_hits += len(EMOJI_PATTERN.findall(py_text))

    top_diary_files = sorted(
        ai_diary_by_file.items(), key=lambda kv: kv[1], reverse=True
    )[:10]
    top_unwrap_files = sorted(
        unwrap_expect_by_file.items(), key=lambda kv: kv[1], reverse=True
    )[:20]

    return {
        "rust_file_count": len(rs_files),
        "total_rust_loc": total_loc,
        "god_files_gt_1000_loc": len(god_files_1000),
        "prod_god_files_gt_1000_loc": len(prod_god_files_1000),
        "prod_god_files_list": prod_god_files_1000,
        "large_files_501_1000_loc": len(large_files_500),
        "max_file": max_file,
        "ai_diary_comment_lines": ai_diary_lines,
        "top_ai_diary_files": [
            {"path": p, "lines": c} for p, c in top_diary_files
        ],
        "non_test_unwrap_expect_calls": non_test_unwrap_expect,
        "top_unwrap_expect_files": [
            {"path": p, "calls": c} for p, c in top_unwrap_files
        ],
        "emoji_occurrences": emoji_hits,
    }


def evaluate_invariants() -> dict[str, dict]:
    checks: dict[str, dict] = {}

    def record(name: str, passed: bool, detail: str) -> None:
        checks[name] = {"passed": passed, "detail": detail}

    # 1. Policy blacklist covers fs.multiedit and git.apply
    builtin = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/builtin.rs"))
    patch_rules = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/patch_rules.rs"))
    shell_ast_analyzer = (
        strip_test_module(read_text("crates/minicoding-core/src/policy/engine/shell_ast/analyzer.rs"))
        + "\n"
        + strip_test_module(read_text("crates/minicoding-core/src/policy/engine/shell_ast/analyzer_allow.rs"))
    )
    record(
        "policy_blacklist_multiedit_and_git_apply",
        '"fs.multiedit"' in builtin
        and '"git.apply"' in builtin
        and "patch_hits_blacklist" in builtin
        and "fn patch_hits_blacklist(" in patch_rules,
        "builtin.rs + patch_rules.rs must blacklist fs.multiedit VCS writes and git.apply VCS/symlink patches",
    )

    # 2. Harmless git commands block --output / --ext-diff / remote URL
    record(
        "policy_harmless_git_blocks_write_flags",
        '"--output"' in shell_ast_analyzer and '"--ext-diff"' in shell_ast_analyzer,
        "shell_ast::analyzer::is_harmless_command must reject git --output/--ext-diff flags",
    )

    # 3. strip_wrapper_prefix skips parameterized wrapper args (timeout 10 / env K=V / sudo -u)
    record(
        "policy_strip_wrappers_handles_args",
        'base == "timeout"' in shell_ast_analyzer and 'base == "env"' in shell_ast_analyzer,
        "shell_ast::analyzer::strip_wrapper_prefix must skip wrapper flags/durations/env assignments",
    )

    # 4. Redaction engine has no early returns and uses LazyLock
    redact = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/redact.rs"))
    record(
        "redact_pipeline_no_early_return_and_lazylock",
        "static BEARER_RE" in redact
        and "Regex::new(BEARER_PATTERN)" not in redact.split("fn redact_line", 1)[-1]
        and "if PEM_BLOCK.is_match(input) {\n        return " not in redact,
        "redact.rs must precompile regexes with LazyLock and apply all stages without early return",
    )

    # 5. workspace_read redacts sensitive files
    workspace_rs = strip_test_module(read_text("crates/minicoding-app/src/server/workspace.rs"))
    record(
        "workspace_read_redacts_sensitive",
        "minicoding_core::policy::redact" in workspace_rs and "is_sensitive_path" in workspace_rs,
        "workspace_read must redact sensitive files before returning to Web/Desktop clients",
    )

    # 6. shell.run uses policy::redact and honors canceller
    shell_run = strip_test_module(read_text("crates/minicoding-tools/src/shell/run.rs"))
    record(
        "shell_run_unified_redact_and_cancel",
        "minicoding_core::policy::redact" in shell_run and "canceller.cancelled()" in shell_run,
        "shell.run must route output through minicoding_core::policy::redact and honor ctx.canceller",
    )

    # 7. git.apply mounts OS sandbox
    git_apply = strip_test_module(read_text("crates/minicoding-tools/src/git/apply.rs"))
    record(
        "git_apply_mounts_sandbox",
        "ctx.sandbox_driver" in git_apply and bool(re.search(r"driver\s*\.\s*apply\(", git_apply)),
        "git.apply must apply ctx.sandbox_driver and post_spawn",
    )

    # 8. exec.rs fails closed for MCP when --auto-approve is not set
    exec_rs = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/exec.rs"))
    record(
        "exec_mcp_fail_closed_default",
        "NonInteractivePrompter" in exec_rs and "if cmd.auto_approve" in exec_rs,
        "exec subcommand must use NonInteractivePrompter for MCP unless --auto-approve is set",
    )

    # 9. Redundant backup subcommand & tar/flate2 removed from app binary
    record(
        "backup_subcommand_and_tar_flate2_removed",
        not (REPO_ROOT / "crates/minicoding-app/src/cli/commands/backup.rs").exists()
        and 'tar = ' not in read_text("Cargo.toml")
        and 'flate2 = ' not in read_text("Cargo.toml"),
        "Redundant minicoding backup subcommand and tar/flate2 dependencies must stay removed",
    )

    # 10. ServerSession breaks Arc strong reference cycle
    session_mgr = strip_test_module(read_text("crates/minicoding-app/src/server/session_mgr.rs"))
    record(
        "server_session_no_arc_cycle_leak",
        "Arc::downgrade" in session_mgr and "CancellationToken" in session_mgr,
        "ServerSession background tasks must hold Weak<ServerSession> and cancel on close/delete",
    )

    # 11. HTTP auth middleware does not block ServeDir static SPA assets
    http_rs = strip_test_module(read_text("crates/minicoding-app/src/server/http.rs"))
    record(
        "http_web_static_assets_not_blocked_by_auth",
        "api_routes = api_routes.layer(" in http_rs
        or "let api_routes = if let Some(token) = auth_token" in http_rs
        or "let api_routes = apply_auth_guard(api_routes, auth_token)" in http_rs,
        "auth middleware must wrap api_routes only so --web index.html/JS loads in browser",
    )

    # 12. TUI runtime_bridge drives turns via Send+Sync SessionHandle without LocalSet blocking CancelTurn
    tui_bridge = strip_test_module(read_text("crates/minicoding-app/src/tui/runtime_bridge.rs"))
    record(
        "tui_cancel_turn_non_blocking",
        "LocalSet" not in tui_bridge
        and "spawn_local" not in tui_bridge
        and "SessionHandle::spawn" in tui_bridge
        and "h.submit_turn(" in tui_bridge
        and "handle.cancel()" in tui_bridge,
        "TUI runtime_bridge must use Send+Sync SessionHandle without LocalSet so CancelTurn is never blocked",
    )

    # 13. Shadow Git is the sole undo/diff engine (legacy in-memory FileChangeJournal removed)
    rt_cp_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/rt_checkpoint.rs"))
    record(
        "journal_reconciles_total_bytes",
        not (REPO_ROOT / "crates/minicoding-core/src/journal/journal_impl.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-tools/src/fs/journal_helper.rs").exists()
        and "pub async fn undo_workspace(" in rt_cp_rs
        and "RewindMode::CodeOnly" in rt_cp_rs,
        "Legacy in-memory FileChangeJournal must stay removed and ShadowGitCheckpointStore must serve as the sole undo/diff engine",
    )

    # 14. Windows sandbox terminates child on assign failure instead of resuming it
    win_sbx = strip_test_module(read_text("crates/minicoding-sandbox/src/windows.rs"))
    record(
        "windows_sandbox_terminates_on_assign_failure",
        "terminate_process(pid)" in win_sbx and "let _ = resume_thread(pid);" not in win_sbx,
        "WindowsJobDriver must terminate suspended child if AssignProcessToJobObject fails",
    )

    # 15. Pure OpenAI protocol consolidation: legacy Anthropic/Ollama/NdjsonStream removed; loopback endpoints allowed keyless
    providers_lib = strip_test_module(read_text("crates/minicoding-providers/src/lib.rs"))
    record(
        "anthropic_merges_same_role_and_is_error",
        not (REPO_ROOT / "crates/minicoding-providers/src/anthropic.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-providers/src/ollama.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-providers/src/common/ndjson.rs").exists()
        and "OpenAiProvider" in providers_lib
        and "OpenAiResponsesProvider" in providers_lib,
        "Workspace must stay consolidated on pure OpenAI protocols (OpenAiProvider + OpenAiResponsesProvider) with legacy anthropic/ollama/ndjson removed",
    )

    # 16. CredentialResolver separates static explicit keys from env refresh
    cred = strip_test_module(read_text("crates/minicoding-providers/src/common/credential.rs"))
    record(
        "credential_resolver_static_key_isolated",
        "pub fn static_key(" in cred,
        "CredentialResolver must support static_key so custom api_base never leaks OPENAI_API_KEY after TTL",
    )

    # 17. SKILL.md single-pass peek helper splits frontmatter, enforces size cap via safe reader, and normalizes CRLF
    skills = strip_test_module(read_text("crates/minicoding-store/src/memory/skills/mod.rs"))
    safe_read_block = skills.split("fn read_skill_file_safe", 1)[-1].split("fn peek_description", 1)[0]
    peek_block = skills.split("fn peek_description", 1)[-1].split("fn load_skill", 1)[0]
    record(
        "skills_peek_splits_frontmatter_and_crlf",
        "MAX_SKILL_FILE_BYTES" in safe_read_block
        and "symlink_metadata(" in safe_read_block
        and "read_skill_file_safe(" in peek_block
        and "split_frontmatter(" in peek_block
        and 'replace("\\r\\n", "\\n")' in peek_block,
        "DiskSkillStore peek helper must delegate to read_skill_file_safe (bounded + no symlink), call split_frontmatter, and normalize CRLF",
    )

    # 18. Runtime repairs messages after force_compress and backfills on repeat/tool error
    rt_rs = "\n".join(
        strip_test_module(read_text(p))
        for p in (
            "crates/minicoding-core/src/runtime/rt.rs",
            "crates/minicoding-core/src/runtime/rt_checkpoint.rs",
            "crates/minicoding-core/src/runtime/rt_stream.rs",
            "crates/minicoding-core/src/runtime/rt_turn.rs",
        )
    )
    record(
        "runtime_repairs_emergency_compress_and_backfills",
        rt_rs.count("repair_request_messages(") >= 2
        and rt_rs.count("backfill_missing_tool_results().await") >= 4,
        "Runtime must repair messages after force_compress and backfill dangling calls on repeat/error exits",
    )

    # 19. ContextManager passes effective threshold into compress_pipeline
    ctx_mgr = strip_test_module(read_text("crates/minicoding-core/src/context/engine/manager.rs"))
    record(
        "context_manager_aligns_pipeline_threshold",
        "effective_budget" in ctx_mgr,
        "ContextManagerImpl must pass effective threshold budget to compress_pipeline",
    )

    # 20. serve.rs default OpenAI api_base includes /v1
    serve_rs = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/serve.rs"))
    record(
        "serve_default_openai_base_has_v1",
        '"https://api.openai.com/v1"' in serve_rs,
        "serve.rs default OpenAI api_base must include /v1 suffix",
    )

    # 21. Windows PolicyPersist avoids ':' delimiter collision & never wipes corrupt policy file
    persist_rs = strip_test_module(read_text("crates/minicoding-core/src/policy/persist.rs"))
    record(
        "policy_persist_windows_safe_and_no_wipe",
        "strip_scope_prefix" in persist_rs and ".unwrap_or_default()" not in persist_rs.split("fn mutate", 1)[-1],
        "PolicyPersist must strip workdir scope safely on Windows drive letters and fail closed on corrupt TOML",
    )

    # 22. Windows SAFE_ENV_WHITELIST includes core Windows system env vars
    tool_trait = strip_test_module(read_text("crates/minicoding-core/src/tool/trait.rs"))
    record(
        "safe_env_whitelist_cross_platform",
        "SYSTEMROOT" in tool_trait and "COMSPEC" in tool_trait,
        "SAFE_ENV_WHITELIST must include Windows system variables (SYSTEMROOT, COMSPEC, USERPROFILE)",
    )

    # 23. task.spawn uses .instrument(span) instead of span.enter() across await
    task_spawn = strip_test_module(read_text("crates/minicoding-tools/src/task/spawn.rs"))
    record(
        "task_spawn_no_enter_across_await",
        "let _enter = span.enter();" not in task_spawn and ".instrument(span)" in task_spawn,
        "task.spawn must use .instrument(span) instead of holding Entered guard across .await",
    )

    # 24. Deprecated async_rewake background hook scheduler removed
    record(
        "async_rewake_removed_sync_hooks_only",
        not (REPO_ROOT / "crates/minicoding-core/src/hooks/engine/async_rewake.rs").exists()
        and "AsyncRewakeScheduler" not in read_text("crates/minicoding-core/src/hooks/trait_def.rs"),
        "AsyncRewakeScheduler must stay removed so hooks remain deterministic and synchronous",
    )

    # 25. SSRF URL validation uses parsed.host() to handle bracketed IPv6 literals
    web_ssrf = strip_test_module(read_text("crates/minicoding-tools/src/web/ssrf.rs"))
    record(
        "ssrf_ipv6_host_parsed",
        "url::Host::Ipv6" in web_ssrf and "parsed.host()" in web_ssrf,
        "tools/web/ssrf.rs must match parsed.host() so bracketed IPv6 literals are validated directly",
    )

    # 26. ProjectDocLoader preserves Windows drive prefix across RootDir
    doc_loader = strip_test_module(read_text("crates/minicoding-store/src/memory/project_doc/loader.rs"))
    resolve_fn = doc_loader.split("fn resolve_lexical", 1)[-1].split("pub struct ProjectDocLoaderImpl", 1)[0]
    record(
        "project_doc_windows_drive_preserved",
        "let mut prefix: Option<String>" in resolve_fn
        and ("match (prefix, has_root)" in resolve_fn or "if let Some(p) = prefix" in resolve_fn),
        "resolve_lexical must preserve Windows drive Prefix independently from RootDir",
    )

    # 27. Hook audit logs real session_id from HookInput rather than hardcoded placeholder
    hook_reg = strip_test_module(read_text("crates/minicoding-core/src/hooks/engine/registry.rs"))
    record(
        "hook_audit_real_session_id",
        "&input.session_id" in hook_reg and 'session: "hook".to_string(),' not in hook_reg,
        "HookRegistryImpl must record HookInput.session_id in hook protocol error audit entries",
    )

    # 28. switch_workdir atomically synchronizes all workspace-scoped anchors
    workdir_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/workdir.rs"))
    record(
        "workdir_switch_syncs_all_anchors",
        "sandbox_policy" in workdir_rs
        and "policy_persist" in workdir_rs
        and ("ctx.set_workdir_hint(" in workdir_rs or "ctx.set_workdir_hint_async(" in workdir_rs)
        and "skill_store.set_workdir(" in workdir_rs,
        "Runtime::switch_workdir must synchronize sandbox_policy, policy_persist, ctx, and skill_store",
    )

    # 29. Subprocess env whitelists in hooks and MCP reuse core SAFE_ENV_WHITELIST
    hook_script = strip_test_module(read_text("crates/minicoding-core/src/hooks/engine/script.rs"))
    mcp_rmcp = strip_test_module(read_text("crates/minicoding-tools/src/mcp/client/rmcp.rs"))
    record(
        "unified_subprocess_env_whitelist",
        "SAFE_ENV_WHITELIST" in hook_script and "SAFE_ENV_WHITELIST" in mcp_rmcp,
        "hooks/script.rs and mcp/client/rmcp.rs must reuse minicoding_core::tool::SAFE_ENV_WHITELIST",
    )

    # 30. PostToolUse / PostToolUseFailure hooks consume extras and inject_contexts
    perm_rs = (
        strip_test_module(read_text("crates/minicoding-core/src/runtime/permission.rs"))
        + "\n"
        + strip_test_module(read_text("crates/minicoding-core/src/runtime/permission_exec.rs"))
    )
    record(
        "post_tool_hooks_full_lifecycle",
        "fn consume_post_hook_result(" in perm_rs and "for_event_with_tool(HookEvent::PostToolUse" in perm_rs,
        "Runtime post-tool hooks must query registry directly, pass extras, and buffer inject_contexts",
    )

    # 31. Event sourcing holds event_seq lock across append in both sourcing.rs and plan_handle.rs
    sourcing_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/sourcing.rs"))
    plan_handle = strip_test_module(read_text("crates/minicoding-core/src/runtime/plan_handle.rs"))
    record(
        "event_seq_atomic_append_no_gap",
        "*seq_guard = seq + 1;" in sourcing_rs and "*seq_guard = seq + 1;" in plan_handle,
        "sourcing.rs and plan_handle.rs must increment event_seq only after append succeeds while holding the seq lock",
    )

    # 32. Subagent re-anchors OS sandbox to effective workdir & worktree cherry-picks full range
    subagent_rs = strip_test_module(read_text("crates/minicoding-app/src/sdk/subagent.rs"))
    subagent_model_for_32 = strip_test_module(read_text("crates/minicoding-core/src/model/subagent.rs"))
    worktree_rs = strip_test_module(read_text("crates/minicoding-tools/src/worktree.rs"))
    record(
        "subagent_reanchors_sandbox_and_full_cherrypick",
        (
            "sandbox_policy.with_workdir(&workdir)" in subagent_rs
            or ("clamp_sandbox_policy(" in subagent_rs and "effective.with_workdir(workdir)" in subagent_model_for_32)
        )
        and 'format!("HEAD..{branch}")' in worktree_rs,
        "InProcessSubagentRunner must re-anchor sandbox_policy (via clamp_sandbox_policy) and WorktreeSubagentRunner must cherry-pick HEAD..branch",
    )

    # 33. Hook script uses bounded pipe reader & legacy JSONL reader has zero write/lock unlink
    legacy_jsonl_rs = strip_test_module(read_text("crates/minicoding-store/src/legacy_jsonl.rs"))
    record(
        "hook_script_bounded_pipe_and_no_flock_unlink",
        ("fn read_pipe_capped" in hook_script or "util::read_pipe_capped(" in hook_script)
        and "remove_file(" not in legacy_jsonl_rs
        and not (REPO_ROOT / "crates/minicoding-store/src/jsonl.rs").exists(),
        "hooks/script.rs must use bounded streaming pipe capture and legacy_jsonl.rs must be strictly read-only with no lock unlink",
    )

    # 34. Server runtime_builder reuses SDK single assembly root (tools, hooks, pipeline, subagent)
    server_builder = strip_test_module(read_text("crates/minicoding-app/src/server/runtime_builder.rs"))
    record(
        "server_reuses_sdk_assembly_root",
        "assemble_sdk_tool_registry" in server_builder
        and "build_hook_registry_with_audit" in server_builder
        and "build_prompt_pipeline" in server_builder
        and "InProcessSubagentRunner" in server_builder,
        "minicoding-app/src/server/runtime_builder.rs must delegate to sdk shared assembly primitives",
    )

    # 35. AutoMemory eviction precomputes entry metrics in O(N) instead of O(N^2) re-rendering
    auto_rs = strip_test_module(read_text("crates/minicoding-store/src/memory/auto.rs"))
    record(
        "auto_memory_linear_eviction",
        "fn render_single_entry(" in auto_rs and "fn exceeds_limits(" not in auto_rs,
        "AutoMemory::evict_until_fit must precompute per-entry line/byte stats once instead of O(N^2) re-rendering",
    )

    # 36. SSE EventCursor maps cursor_seq <-> durable_seq across ephemeral Token streams
    cursor_rs = strip_test_module(read_text("crates/minicoding-protocol/src/cursor.rs"))
    record(
        "sse_cursor_durable_seq_mapping",
        "fn push_with_durable(" in cursor_rs
        and "fn translate_cursor_to_durable(" in cursor_rs
        and "fn cursor_seq_for_durable(" in cursor_rs
        and "push_with_durable(" in session_mgr,
        "EventCursor and ServerSession must maintain cursor_seq <-> durable_seq checkpoint mapping",
    )

    # 37. Runtime exposes explicit lock-free TurnPhase FSM
    record(
        "runtime_explicit_turn_phase_fsm",
        "pub enum TurnPhase" in rt_rs and "TurnPhase::Cancelling" in rt_rs,
        "Runtime must track explicit TurnPhase FSM transitions including Preparing/Streaming/Compacting/ExecutingTools/Cancelling",
    )

    # 38. Read-only tool bucket enforces PermissionPolicy::check and PreToolUse hooks
    dispatch_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/dispatch.rs"))
    ro_section = dispatch_rs.split("async fn run_readonly_bucket", 1)[-1].split("fn emit_readonly_finished", 1)[0]
    record(
        "readonly_bucket_enforces_policy_check",
        "policy.check(&tool_name, &call.input, &perm_ctx)" in ro_section
        and "HookEvent::PreToolUse" in ro_section,
        "Runtime::run_readonly_bucket (dispatch.rs) must enforce PermissionPolicy::check and PreToolUse hooks",
    )

    # 39. web.fetch enforces SSRF via explicit flag (no cfg!(test) bypass in production path) & IPv6 host handling
    web_fetch = strip_test_module(read_text("crates/minicoding-tools/src/web/fetch.rs"))
    record(
        "web_fetch_no_cfg_test_bypass_and_ipv6_pin",
        "cfg!(test)" not in web_fetch
        and "fetch_and_convert_with_ssrf(&url, max_bytes, true)" in web_fetch
        and "url::Host::Ipv6" in web_fetch,
        "web.fetch must not use cfg!(test) to disable SSRF checks and must normalize IPv6 hosts",
    )

    # 40. web.search precompiles DDG regexes with LazyLock
    web_search = strip_test_module(read_text("crates/minicoding-tools/src/web/search.rs"))
    record(
        "web_search_lazylock_regex",
        "static DDG_TITLE_RE" in web_search and "regex::Regex::new" not in web_search.split("fn parse_ddg_results", 1)[-1],
        "web.search must precompile HTML extraction regexes using LazyLock",
    )

    # 41. MCP stdio/http transport blocks project-scoped host secret expansion and SSRF targets
    mcp_security = strip_test_module(read_text("crates/minicoding-tools/src/mcp/client/security.rs"))
    record(
        "mcp_env_expansion_blocks_host_secrets",
        "fn is_sensitive_host_env_var(" in mcp_security
        and "build_command_for_scope(" in mcp_rmcp
        and "validate_mcp_http_url(" in mcp_security,
        "RmcpClient + mcp/client/security.rs must block project-scoped sensitive host env expansion and validate HTTP MCP URLs",
    )

    # 42. Reverse `--as-mcp-server` tool exposure removed (ACP v1 + MCP client retained)
    record(
        "mcp_server_enforces_l0_policy_deny",
        not (REPO_ROOT / "crates/minicoding-tools/src/mcp/server").exists()
        and "as_mcp_server" not in serve_rs
        and "serve_as_mcp_server" not in serve_rs,
        "Reverse --as-mcp-server exposure and mcp/server module must stay removed while retaining MCP client and ACP v1",
    )

    # 43. Phase 3: SQLite WAL + FTS5 single-source-of-truth store implements all 4 storage traits
    sqlite_mod = "\n".join(
        strip_test_module(read_text(p))
        for p in (
            "crates/minicoding-store/src/sqlite/mod.rs",
            "crates/minicoding-store/src/sqlite/memory.rs",
            "crates/minicoding-store/src/sqlite/traits.rs",
        )
    )
    record(
        "phase3_sqlite_wal_fts5_unified_store",
        "PRAGMA journal_mode = WAL;" in sqlite_mod
        and "USING fts5(" in sqlite_mod
        and "impl Storage for SqliteStore" in sqlite_mod
        and "impl EventStore for SqliteStore" in sqlite_mod
        and "impl SnapshotStore for SqliteStore" in sqlite_mod
        and "impl AuditSink for SqliteStore" in sqlite_mod,
        "SqliteStore must enable WAL + FTS5 and implement Storage/EventStore/SnapshotStore/AuditSink",
    )

    # 44. Phase 3: Idempotent JSONL -> SQLite migration utility exists
    sqlite_mig = strip_test_module(read_text("crates/minicoding-store/src/sqlite/migrate.rs"))
    record(
        "phase3_sqlite_idempotent_jsonl_migration",
        "pub fn migrate_jsonl_to_sqlite(" in sqlite_mig and "INSERT OR IGNORE INTO events" in sqlite_mig,
        "minicoding-store must provide idempotent migrate_jsonl_to_sqlite utility",
    )

    # 45. Phase 3: Tower-like ToolPipeline middleware abstraction defined and wired into Runtime
    pipeline_rs = strip_test_module(read_text("crates/minicoding-core/src/tool/pipeline.rs"))
    record(
        "phase3_tool_middleware_pipeline",
        "pub trait ToolMiddleware" in pipeline_rs
        and "pub struct ToolPipeline" in pipeline_rs
        and "execute_with(" in dispatch_rs
        and "execute_with(" in perm_rs,
        "ToolMiddleware/ToolPipeline must be defined in core and wired into both readonly and side-effect dispatch via execute_with",
    )

    # 46. Phase 3: God-file decomposition of rt.rs -> dispatch.rs and builtin.rs -> shell_ast/patch_rules
    record(
        "phase3_god_file_decomposition",
        "async fn run_readonly_bucket" not in rt_rs
        and "async fn run_readonly_bucket" in dispatch_rs
        and len(builtin.splitlines()) <= 400,
        "rt.rs must delegate tool dispatch to dispatch.rs and builtin.rs production code must stay <= 400 LOC",
    )

    # 47. Phase 3: StorageBackend config + StorageBundle wired across SDK, Server, and CLI
    core_cfg = strip_test_module(read_text("crates/minicoding-core/src/config.rs")) + "\n" + strip_test_module(read_text("crates/minicoding-core/src/config_schema.rs"))
    bundle_rs = strip_test_module(read_text("crates/minicoding-store/src/bundle.rs"))
    sdk_builder = strip_test_module(read_text("crates/minicoding-app/src/sdk/builder.rs"))
    record(
        "phase3_storage_backend_bundle_wired",
        "pub enum StorageBackend" in core_cfg
        and "pub struct StorageBundle" in bundle_rs
        and "StorageBundle::open_default(config.storage.backend)" in sdk_builder
        and "StorageBundle::open_default(config.storage.backend)" in server_builder
        and "StorageBundle::open_default(backend)" in session_mgr,
        "StorageBackend and StorageBundle must be wired uniformly across core config, SDK, and Server",
    )

    # 48. Phase 3: CLI exposes `session migrate` subcommand for one-shot JSONL -> SQLite migration
    cli_main = strip_test_module(read_text("crates/minicoding-app/src/bin/cli.rs"))
    cli_migrate = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/migrate.rs"))
    session_cmd_rs_early = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/session_cmd.rs"))
    record(
        "phase3_cli_migrate_storage_subcommand",
        "Migrate(" in session_cmd_rs_early
        and "run_migrate_storage_command(" in session_cmd_rs_early
        and "migrate_jsonl_to_sqlite(" in cli_migrate
        and '#[command(name = "migrate-storage")]' not in cli_main,
        "minicoding-app CLI must expose `minicoding session migrate` calling migrate_jsonl_to_sqlite (without duplicate top-level migrate-storage)",
    )

    # 49. Phase 3: SDK builder.rs decomposed into session_load.rs and provider_setup.rs (<= 850 LOC)
    sdk_session_load = strip_test_module(read_text("crates/minicoding-app/src/sdk/session_load.rs"))
    sdk_provider_setup = strip_test_module(read_text("crates/minicoding-app/src/sdk/provider_setup.rs"))
    record(
        "phase3_sdk_builder_decomposed",
        "fn load_session_by_mode(" in sdk_session_load
        and "pub fn build_prompt_pipeline(" in sdk_provider_setup
        and len(sdk_builder.splitlines()) <= 850,
        "minicoding-app/src/sdk/builder.rs must delegate session_load & provider_setup and stay <= 850 LOC",
    )

    # 50. Phase 3: SubagentRunner uses trait-object Storage (compatible with both JSONL and SQLite)
    record(
        "phase3_subagent_uses_dyn_storage",
        "storage: Arc<dyn Storage>" in subagent_rs and "JsonlStorage" not in subagent_rs,
        "InProcessSubagentRunner must accept Arc<dyn Storage> instead of hardcoding JsonlStorage",
    )

    # 51. Phase 3: ToolPipeline execute_with wraps sandbox denial & fallback (no security bypass)
    record(
        "phase3_tool_pipeline_preserves_sandbox_denial",
        "if !self.tool_pipeline.is_empty()" not in perm_rs
        and "if tool_pipeline.is_empty()" not in dispatch_rs
        and "self.handle_sandbox_denial(" in perm_rs.split("execute_with(", 1)[-1]
        and "Self::build_denial_result(" in dispatch_rs.split("execute_with(", 1)[-1],
        "ToolPipeline must wrap dispatch + sandbox denial/fallback via execute_with so middlewares cannot bypass C-30",
    )

    # 52. Phase 3: CLI session_cmd, TUI load_sessions, and Server SessionManager all use shared StorageBundle
    cli_session_cmd = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/session_cmd.rs"))
    tui_main = strip_test_module(read_text("crates/minicoding-app/src/bin/tui.rs"))
    record(
        "phase3_storage_bundle_universal_and_shared",
        "StorageBundle::open_default(" in cli_session_cmd
        and "StorageBundle::open_default(" in tui_main
        and "build_runtime_with_storage(" in session_mgr
        and "build_runtime_with_storage(" in server_builder,
        "CLI session_cmd, TUI main, and Server SessionManager must all use StorageBundle (and share it in Server)",
    )

    # 53. RFC-0002 Track A: Zero-dependency pure-Rust recursive-descent Shell AST parser & analyzer
    shell_ast_parser = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/shell_ast/parser.rs"))
    shell_ast_lexer = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/shell_ast/lexer.rs"))
    record(
        "rfc0002_shell_ast_parser_and_analyzer",
        "pub(crate) fn parse_program(" in shell_ast_parser
        and "read_ansi_c_quote(" in shell_ast_lexer
        and "function_is_fork_bomb(" in shell_ast_analyzer
        and "malformed_command_fallback_blacklist(" in shell_ast_analyzer
        and not (REPO_ROOT / "crates/minicoding-policy").exists(),
        "minicoding-core::policy must use pure-Rust recursive-descent shell_ast instead of legacy lexical rules",
    )

    # 54. RFC-0002 Track B: Per-Session Actor model with WorkspaceSnapshot & lock-free watch SessionStatus
    actor_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/actor.rs"))
    record(
        "rfc0002_per_session_actor_and_workspace_snapshot",
        "pub struct SessionActor" in actor_rs
        and "pub struct SessionHandle" in actor_rs
        and "pub struct WorkspaceSnapshot" in actor_rs
        and "watch::channel(" in actor_rs
        and "pub actor: SessionHandle" in session_mgr
        and "actor.submit_turn(" in session_mgr
        and "workspace: std::sync::RwLock<WorkspaceSnapshot>" in rt_rs,
        "Runtime must unify workdir+sandbox_policy in WorkspaceSnapshot and run SessionActor across Server/TUI/SDK",
    )

    # 55. RFC-0002 Track C: 18 -> 7+1 Crate physical workspace consolidation
    root_cargo = read_text("Cargo.toml")
    members_block = root_cargo.split("members = [", 1)[-1].split("]", 1)[0]
    member_crates = re.findall(r'"crates/([^"]+)"', members_block)
    legacy_dirs = [
        "minicoding-context",
        "minicoding-policy",
        "minicoding-memory",
        "minicoding-hooks",
        "minicoding-journal",
        "minicoding-mcp",
        "minicoding-storage",
        "minicoding-server",
        "minicoding-extension-sdk",
        "minicoding-cli",
        "minicoding-tui",
        "minicoding-sdk",
    ]
    no_legacy_dirs = all(not (CRATES_DIR / d).exists() for d in legacy_dirs)
    record(
        "rfc0002_workspace_crate_consolidation",
        len(member_crates) == 8
        and set(member_crates)
        == {
            "minicoding-core",
            "minicoding-protocol",
            "minicoding-sandbox",
            "minicoding-providers",
            "minicoding-store",
            "minicoding-tools",
            "minicoding-app",
            "minicoding-desktop",
        }
        and no_legacy_dirs,
        "Workspace must be physically consolidated into 7 core crates + minicoding-desktop with no legacy crate directories",
    )

    # 56. RFC-0002 Shell AST adversarial hardening (find -exec/-delete/-fprintf, xargs flags, MAX_COMMAND_LEN)
    record(
        "rfc0002_shell_ast_adversarial_hardening",
        "const MAX_COMMAND_LEN" in shell_ast_analyzer
        and "fn find_args_hit_blacklist(" in shell_ast_analyzer
        and 'base == "xargs"' in shell_ast_analyzer,
        "Shell AST analyzer must inspect find -exec/-delete/-fprintf, xargs value flags, and bound input length",
    )

    # 57. MCP health supervisor holds Weak<dyn McpClient> + root_cancel_token (no detached Arc leak)
    mcp_setup_rs = strip_test_module(read_text("crates/minicoding-app/src/sdk/mcp_setup.rs"))
    record(
        "mcp_supervisor_no_arc_leak",
        "Arc::downgrade(&client)" in mcp_setup_rs
        and "rt.root_cancel_token()" in mcp_setup_rs
        and "weak_client.upgrade()" in mcp_setup_rs,
        "attach_mcp_tools health supervisor must hold Weak<dyn McpClient> and exit on shutdown/drop",
    )

    # 58. ToolRegistry uses BTreeMap for deterministic tool schema ordering (LLM prompt cache stability)
    tool_registry_rs = strip_test_module(read_text("crates/minicoding-core/src/tool/registry.rs"))
    record(
        "prompt_cache_deterministic_tool_order",
        "BTreeMap<String, Arc<dyn Tool>>" in tool_registry_rs
        and "HashMap<" not in tool_registry_rs,
        "ToolRegistry must use BTreeMap so schemas() emits deterministic ordering for prompt caching",
    )

    # 59. Shell AST blocks HereStr (sh <<< ...) and literal piped payloads (echo ... | sh)
    record(
        "rfc0002_shell_ast_herestring_and_pipe_payload",
        "fn here_string_hits_blacklist(" in shell_ast_analyzer
        and "fn pipeline_feeds_payload_to_shell(" in shell_ast_analyzer
        and "RedirectOp::HereStr" in shell_ast_analyzer,
        "Shell AST analyzer must inspect HereStr and echo/printf/cat piped payloads into shells/interpreters",
    )

    # 60. Flagship CLI ergonomics: shell.run head+tail truncation & exec --output json
    record(
        "flagship_shell_head_tail_and_exec_json",
        "let head_chars =" in shell_run
        and "let tail_chars =" in shell_run
        and "pub enum OutputFormat" in exec_rs
        and "OutputFormat::Json" in exec_rs,
        "shell.run must preserve head+tail on truncation and exec must support --output json",
    )

    # 61. Prompt Cache zero-invalidation: append ephemeral hook_context after delimiter, move AutoMemory to Extension, track hit ratio
    auto_contrib_rs = strip_test_module(read_text("crates/minicoding-store/src/memory/auto_contributor.rs"))
    metrics_rs = strip_test_module(read_text("crates/minicoding-core/src/metrics.rs"))
    record(
        "prompt_cache_zero_invalidation_and_hit_ratio",
        "req.system.insert_str(0," not in rt_rs
        and "EPHEMERAL_SYSTEM_DELIMITER" in rt_rs
        and "PromptSectionOrder::Extension" in auto_contrib_rs
        and "minicoding_llm_cache_hit_ratio_pct" in metrics_rs
        and "record_llm_cache_hit_ratio(" in rt_rs,
        "Ephemeral hook/memory contexts must not invalidate stable system prompt prefix and cache hit ratio must be recorded",
    )

    # 62. ToolOutputSpillMiddleware spills large tool outputs to 0600 temp files and wires into SDK + Server pipelines
    spill_rs = strip_test_module(read_text("crates/minicoding-core/src/tool/spill.rs"))
    record(
        "tool_output_spill_middleware_wired",
        "pub struct ToolOutputSpillMiddleware" in spill_rs
        and "write_private(" in spill_rs
        and 'tool_name == "fs.read"' in spill_rs
        and "ToolOutputSpillMiddleware::default()" in sdk_builder
        and "ToolOutputSpillMiddleware::default()" in server_builder,
        "ToolOutputSpillMiddleware must spill oversized outputs privately, skip fs.read/sandbox_denied, and wire into SDK & Server",
    )

    # 63. MCP Deferred Tool Discovery unified behind single tool.search (zero duplicate BM25 / McpCallTool)
    deferred_core_rs = strip_test_module(read_text("crates/minicoding-core/src/tool/deferred.rs"))
    record(
        "mcp_deferred_tool_discovery_wired",
        'name.starts_with("mcp__")' in deferred_core_rs
        and "pub struct ToolSearch" in deferred_core_rs
        and "rt.register_dynamic_tool(wrapper)" in mcp_setup_rs
        and not (REPO_ROOT / "crates/minicoding-tools/src/mcp/client/deferred.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-tools/src/mcp/server/tool_search.rs").exists(),
        "MCP tools must be registered directly and deferred through unified core tool.search without duplicate McpSearchToolsTool/McpCallTool",
    )

    # 64. Linux Bubblewrap (--unshare-net + read-only VCS overlay) sandbox backend integrated into driver detection
    bwrap_rs = strip_test_module(read_text("crates/minicoding-sandbox/src/bwrap.rs"))
    sbx_driver_rs = strip_test_module(read_text("crates/minicoding-sandbox/src/driver.rs"))
    record(
        "sandbox_bubblewrap_unshare_net_backend",
        '"--unshare-net"' in bwrap_rs
        and "vcs_protected_dirs(" in bwrap_rs
        and "DriverKind::Bubblewrap" in sbx_driver_rs
        and "BubblewrapDriver::new()" in sbx_driver_rs,
        "minicoding-sandbox must provide Bubblewrap (--unshare-net + RO VCS overlay) backend in driver detection",
    )

    # 65. Config JSON Schema exported & toolchain switched from rolling nightly to stable
    toolchain_toml = read_text("rust-toolchain.toml")
    ci_yml = read_text(".github/workflows/ci.yml")
    doctor_rs = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/doctor.rs"))
    record(
        "config_json_schema_and_stable_toolchain",
        "pub fn config_json_schema(" in core_cfg
        and (REPO_ROOT / "docs/config.schema.json").exists()
        and "config_json_schema()" in doctor_rs
        and 'channel = "stable"' in toolchain_toml
        and "toolchain: nightly" not in ci_yml,
        "config_json_schema + docs/config.schema.json + doctor --schema must exist and toolchain/CI must use stable",
    )

    # 66. ContextManagerImpl locks prompt_ctx_template mutex cleanly during post-compact recovery
    record(
        "context_manager_mutex_locked_on_post_compact",
        "self.prompt_ctx_template.as_ref()" not in ctx_mgr,
        "ContextManagerImpl must lock prompt_ctx_template Mutex before accessing workdir in post-compact recovery",
    )

    # 67. All subprocess sandbox callers apply driver BEFORE configuring stdio pipes / process groups (Bubblewrap safe)
    shell_bg = strip_test_module(read_text("crates/minicoding-tools/src/shell/background.rs"))
    def apply_before_stdout(src: str) -> bool:
        i_apply = src.find(".apply(")
        i_stdout = src.find(".stdout(")
        return 0 <= i_apply < i_stdout

    record(
        "sandbox_apply_before_stdio_and_pgid",
        apply_before_stdout(shell_run)
        and apply_before_stdout(shell_bg)
        and apply_before_stdout(git_apply)
        and apply_before_stdout(hook_script)
        and "wrapped.env_clear()" in bwrap_rs
        and "sanitized_env()" in bwrap_rs,
        "shell.run, shell.background, git.apply, and ScriptHook must invoke driver.apply before setting stdio/pgid so BubblewrapDriver never wipes pipes",
    )

    # 68. SpillRead provides session-sandboxed paginated read without weakening C-03 fs.read workdir boundary
    record(
        "spill_read_session_sandboxed_tool",
        "pub struct SpillRead" in spill_rs
        and "symlink_metadata(" in spill_rs
        and "is_symlink()" in spill_rs
        and "crate::policy::redact(" in spill_rs
        and 'tool_name == "spill.read"' in spill_rs
        and "use spill.read" in spill_rs
        and "SpillRead::new()" in sdk_builder,
        "ToolOutputSpillMiddleware must pair with session-sandboxed SpillRead (registered in SDK assembly root) instead of instructing fs.read outside workdir",
    )

    # 69. RFC-0003 Stage 1: Orthogonal V2 Compaction Pipeline (hysteresis low-watermark, prefix observation masking, contiguous structured handoff, no dead rolling.rs)
    budget_rs = strip_test_module(read_text("crates/minicoding-core/src/context/engine/budget.rs"))
    mask_rs = strip_test_module(read_text("crates/minicoding-core/src/context/engine/compress/mask.rs"))
    summarize_rs = strip_test_module(read_text("crates/minicoding-core/src/context/engine/compress/summarize.rs"))
    fallback_rs = strip_test_module(read_text("crates/minicoding-core/src/context/engine/compress/fallback.rs"))
    compress_mod = strip_test_module(read_text("crates/minicoding-core/src/context/engine/compress/mod.rs"))
    post_compact_rs = strip_test_module(read_text("crates/minicoding-core/src/context/engine/compress/post_compact.rs"))
    record(
        "compaction_v2_hysteresis_and_orthogonal_tiers",
        "pub fn target_threshold(" in budget_rs
        and "pub fn mask_old_observations(" in mask_rs
        and "protect_tail_messages" in mask_rs
        and "message_weight(" not in summarize_rs
        and "<transcript_data>" in fallback_rs
        and "m.full_text()" in fallback_rs.split("fn heuristic_summary", 1)[-1]
        and "EPHEMERAL_SYSTEM_DELIMITER" in post_compact_rs
        and "rolling_window" not in compress_mod
        and not (REPO_ROOT / "crates/minicoding-core/src/context/engine/compress/rolling.rs").exists(),
        "V2 compaction must use hysteresis target_threshold, prefix block masking, contiguous structured handoff with prompt-injection fencing, full_text heuristic fallback, and remove dead rolling.rs",
    )

    # 70. RFC-0003 Stage 1: /compact [focus] & /context breakdown wired across core, Actor, CLI, and TUI
    slash_rs = strip_test_module(read_text("crates/minicoding-core/src/util/slash.rs"))
    cli_repl = strip_test_module(read_text("crates/minicoding-app/src/cli/session/interactive.rs")) + "\n" + strip_test_module(read_text("crates/minicoding-app/src/cli/session/interactive_cmds.rs"))
    tui_app = strip_test_module(read_text("crates/minicoding-app/src/tui/app.rs"))
    record(
        "slash_compact_and_context_diagnostics",
        "Compact(Option<String>)" in slash_rs
        and "Context," in slash_rs
        and "fn compact_with_focus(" in ctx_mgr
        and "fn context_breakdown(" in ctx_mgr
        and "SlashCommand::Compact(" in cli_repl
        and "SlashCommand::Context" in cli_repl
        and "SlashCommand::Compact(" in tui_app
        and "SlashCommand::Context" in tui_app,
        "/compact [focus] and /context breakdown must be wired across ContextManagerImpl, SlashCommand, CLI REPL, and TUI",
    )

    # 71. RFC-0003 Stage 2: Hashline / Checksum line-addressed editing across fs.read, fs.edit, fs.multiedit
    hashline_rs = strip_test_module(read_text("crates/minicoding-tools/src/fs/hashline.rs"))
    fs_read_rs = strip_test_module(read_text("crates/minicoding-tools/src/fs/read.rs"))
    fs_edit_rs = strip_test_module(read_text("crates/minicoding-tools/src/fs/edit.rs"))
    fs_multi_rs = strip_test_module(read_text("crates/minicoding-tools/src/fs/multiedit.rs"))
    record(
        "hashline_checksum_editing",
        "pub fn file_checksum(" in hashline_rs
        and "pub fn apply_hashline_edits(" in hashline_rs
        and "E_STALE_CHECKSUM" in hashline_rs
        and "E_EDIT_CONFLICT" in hashline_rs
        and "with_hashes" in fs_read_rs
        and "apply_hashline_edits(" in fs_edit_rs
        and "apply_hashline_edits(" in fs_multi_rs,
        "fs.read, fs.edit, and fs.multiedit must support Hashline checksum line-addressed atomic editing with stale/conflict checks",
    )

    # 72. RFC-0003 Stage 3: SessionActor Mid-Turn Steering & bounded FollowUp queue across Runtime, Actor, TUI, and HTTP
    record(
        "session_actor_mid_turn_steering_and_followup",
        "steering_queue:" in rt_rs
        and "pub fn push_steering(" in rt_rs
        and "fn drain_steering_messages(" in rt_rs
        and "MAX_FOLLOW_UP_QUEUE" in actor_rs
        and "SessionCommand::Steer" in actor_rs
        and "SessionCommand::QueueFollowUp" in actor_rs
        and '"/sessions/{id}/steer"' in http_rs
        and "SlashCommand::Steer(" in tui_app,
        "Runtime, SessionActor, TUI, and HTTP server must support Mid-Turn Steering and bounded FollowUp turn queueing",
    )

    # 73. RFC-0003 Stage 4: Shadow Git Checkpoint + Session Tree (/rewind & /redo-rewind)
    cp_core_rs = strip_test_module(read_text("crates/minicoding-core/src/journal/checkpoint.rs"))
    cp_store_rs = strip_test_module(read_text("crates/minicoding-store/src/checkpoint.rs"))
    record(
        "shadow_git_checkpoint_and_rewind",
        "pub trait CheckpointStore" in cp_core_rs
        and "pub struct ShadowGitCheckpointStore" in cp_store_rs
        and '"GIT_DIR"' in cp_store_rs
        and "fn verify_branch_guard(" in cp_store_rs
        and "prev.tree_sha == tree_sha" in cp_store_rs
        and "SessionCommand::Rewind" in actor_rs
        and "SessionCommand::RedoRewind" in actor_rs
        and "SlashCommand::Rewind" in cli_repl
        and "SlashCommand::RedoRewind" in tui_app
        and "ShadowGitCheckpointStore::open_default()" in sdk_builder
        and "ShadowGitCheckpointStore::open_default()" in server_builder,
        "ShadowGitCheckpointStore must isolate GIT_DIR, enforce branch guard and tree-SHA dedup, and wire /rewind & /redo-rewind across Actor/CLI/TUI/Server",
    )

    # 74. RFC-0003 Stage 5: Agent LSP Client + Post-Edit Diagnostics Middleware + Pure-Rust RepoMap
    lsp_mgr_rs = strip_test_module(read_text("crates/minicoding-tools/src/lsp/manager.rs"))
    lsp_mw_rs = strip_test_module(read_text("crates/minicoding-tools/src/lsp/middleware.rs"))
    lsp_tr_rs = strip_test_module(read_text("crates/minicoding-tools/src/lsp/transport.rs"))
    repo_map_rs = strip_test_module(read_text("crates/minicoding-tools/src/repo_map.rs"))
    record(
        "agent_lsp_client_and_repo_map",
        "pub struct LspClientManager" in lsp_mgr_rs
        and "SAFE_ENV_WHITELIST" in lsp_mgr_rs
        and "pub struct LspDiagnosticsMiddleware" in lsp_mw_rs
        and "MAX_LSP_FRAME_BYTES" in lsp_tr_rs
        and "pub struct RepoMapTool" in repo_map_rs
        and "register_repo_map_tool(" in sdk_builder
        and "LspDiagnosticsMiddleware::new(" in sdk_builder
        and "LspDiagnosticsMiddleware::new(" in server_builder,
        "minicoding-tools must provide bounded stdio LSP client + post-edit diagnostics middleware + pure-Rust PageRank repo.map wired in SDK & Server",
    )

    # 75. RFC-0003 Stage 6: SQLite Atomic Outbox (Session Tree columns, dead TransactionEffects removed) & Sandboxed Verification Gate
    record(
        "sqlite_atomic_outbox_and_verification_gate",
        "pub fn append_message_and_event_atomic(" in sqlite_mod
        and "TransactionEffects" not in sqlite_mod
        and "fn ensure_session_tree_columns(" in sqlite_mod
        and "checkpoint_tree_sha" in sqlite_mod
        and "pub struct VerifyConfig" in core_cfg
        and "async fn run_verification_gate(" in rt_rs
        and "shell_hits_blacklist(" in rt_rs.split("async fn run_verification_gate(", 1)[-1],
        "SqliteStore must provide atomic message+event outbox & session-tree migration (without dead TransactionEffects), and Runtime must run sandboxed Verification Gate guarded by Shell AST",
    )

    # 76. RFC-0003 Stage 6: ProviderTransform + RoleRouter/FallbackProvider + Parameterized SKILL.md via `exec --skill` + pre-commit aligned
    transform_rs = strip_test_module(read_text("crates/minicoding-providers/src/common/transform.rs"))
    router_rs = strip_test_module(read_text("crates/minicoding-providers/src/common/router.rs"))
    pre_commit_yml = read_text(".pre-commit-config.yaml")
    record(
        "provider_transform_fallback_and_toml_recipes",
        "pub fn apply_request_transforms(" in transform_rs
        and "pub fn sanitize_tool_call_ids(" in transform_rs
        and "pub struct FallbackProvider" in router_rs
        and "pub struct RoleRouter" in router_rs
        and "pub fn render_skill_exec_prompt(" in exec_rs
        and "pub skill: Option<String>" in exec_rs
        and "pub list_skills: bool" in exec_rs
        and "--exclude minicoding-app" in pre_commit_yml
        and "--exclude minicoding-tui" not in pre_commit_yml,
        "Providers must expose ProviderTransform & FallbackProvider/RoleRouter, CLI `exec` must support parameterized `--skill` workflows, and .pre-commit-config.yaml must align with 7+1 crates",
    )

    # 77. RFC-0004 Track 1: CompactionPhase::MidTurn, ProviderTransform wired in OpenAI, FallbackProvider wired via ProviderConfig.fallbacks, ShadowGit orphan cleanup & persistence
    ctx_trait_rs = strip_test_module(read_text("crates/minicoding-core/src/context/trait.rs"))
    openai_rs = strip_test_module(read_text("crates/minicoding-providers/src/openai.rs"))
    provider_setup_rs = strip_test_module(read_text("crates/minicoding-app/src/sdk/provider_setup.rs"))
    checkpoint_rs = strip_test_module(read_text("crates/minicoding-store/src/checkpoint.rs"))
    record(
        "compaction_phase_and_fallback_provider_wired",
        "fn compact_phase(" in ctx_trait_rs
        and "CompactionPhase::MidTurn" in rt_rs
        and "apply_request_transforms(" in openai_rs
        and "pub fallbacks: Vec<FallbackProviderConfig>" in core_cfg
        and "FallbackProvider::new(" in provider_setup_rs
        and "fn remove_orphan_files(" in checkpoint_rs
        and "fn save_persisted_state(" in checkpoint_rs,
        "compact_phase(MidTurn), ProviderTransform, ProviderConfig.fallbacks -> FallbackProvider, and ShadowGit orphan cleanup + disk persistence must all be wired end-to-end",
    )

    # 78. RFC-0004 Track 1: SQLite AtomicSessionOutbox wired into Runtime + SDK + Server
    storage_trait_rs = strip_test_module(read_text("crates/minicoding-core/src/storage/trait.rs"))
    sourcing_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/sourcing.rs"))
    bundle_rs = strip_test_module(read_text("crates/minicoding-store/src/bundle.rs"))
    record(
        "sqlite_atomic_outbox_wired_in_runtime",
        "pub trait AtomicSessionOutbox" in storage_trait_rs
        and "impl minicoding_core::storage::AtomicSessionOutbox for SqliteStore" in sqlite_mod
        and "pub fn atomic_outbox(" in bundle_rs
        and "pub(crate) async fn persist_message_and_emit(" in sourcing_rs
        and "storage_bundle.atomic_outbox()" in sdk_builder
        and "storage_bundle.atomic_outbox()" in server_builder,
        "SQLite AtomicSessionOutbox must be wired through StorageBundle into Runtime::persist_message_and_emit across SDK and Server",
    )

    # 79. RFC-0004 Track 2: Dynamic model catalog + /cost + max_budget_usd guardrail + multimodal UserInput.attachments
    catalog_rs = strip_test_module(read_text("crates/minicoding-core/src/provider/catalog.rs"))
    harness_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/harness.rs"))
    slash_rs = strip_test_module(read_text("crates/minicoding-core/src/util/slash.rs"))
    exec_rs = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/exec.rs"))
    record(
        "model_catalog_cost_budget_and_multimodal_input",
        "pub fn lookup_model(" in catalog_rs
        and "pub struct SessionCostStats" in catalog_rs
        and "pub max_budget_usd: Option<f64>" in core_cfg
        and "Cost," in slash_rs
        and "pub max_budget_usd: Option<f64>" in exec_rs
        and "pub fn build_user_message_from_input(" in harness_rs
        and "pub fn encode_base64(" in harness_rs
        and "build_user_message_from_input(" in rt_rs
        and "resolve_context_window(" in openai_rs,
        "Dynamic model catalog, SessionCostStats (/cost), max_budget_usd fail-closed guardrail, and zero-dep multimodal UserInput.attachments must be wired",
    )

    # 80. RFC-0004 Track 3: Independent read-only Code Review Sensor + guarded Worktree setup hook
    review_rs = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/review.rs"))
    worktree_rs = strip_test_module(read_text("crates/minicoding-tools/src/worktree.rs"))
    record(
        "outer_harness_review_sensor_and_worktree_hook",
        "pub review_diff: bool" in core_cfg
        and "pub fn run_review_sensor(" in review_rs
        and '#[command(name = "review")]' in cli_main
        and "pub review: bool" in exec_rs
        and "pub const fn with_setup_hook(" in worktree_rs
        and "is_shell_command_blacklisted(" in worktree_rs,
        "Outer Harness must provide independent read-only Code Review Sensor (minicoding review / exec --review) and AST-guarded worktree setup hook",
    )

    # 81. RFC-0004 Track 4: 30s onboarding (`minicoding init`), colored Diff permission preview, HTTP/Web control API parity
    init_rs = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/init.rs"))
    prompter_rs = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/prompter.rs"))
    control_api_rs = strip_test_module(read_text("crates/minicoding-app/src/server/control_api.rs"))
    web_client_ts = read_text("crates/minicoding-web/src/api/client.ts")
    record(
        "onboarding_init_diff_preview_and_web_control_api",
        "pub fn run_init_command(" in init_rs
        and '#[command(name = "init")]' in cli_main
        and "pub fn build_permission_diff_preview(" in harness_rs
        and "[permission diff preview]" in prompter_rs
        and "pub async fn compact_session(" in control_api_rs
        and "pub async fn session_cost(" in control_api_rs
        and "export async function rewindSession(" in web_client_ts
        and "export async function getSessionCost(" in web_client_ts,
        "CLI must provide `minicoding init`, permission prompts must render colored diff previews, and HTTP/Web must expose compact/context/rewind/cost control APIs",
    )

    # 82. RFC-0004 Track 5: Modernized eval runner (minicoding-app + SQLite/cache metrics) & >=8 benchmark tasks
    runner_py = read_text("eval/runner.py")
    metrics_py = read_text("eval/metrics.py")
    task_dirs = [
        p for p in (REPO_ROOT / "eval" / "tasks").iterdir()
        if p.is_dir() and not p.name.startswith("_") and (p / "task.json").exists()
    ]
    record(
        "eval_runner_modernized_and_expanded_benchmarks",
        '"minicoding-app"' in runner_py
        and "minicoding-cli" not in runner_py
        and "sqlite3" in metrics_py
        and "cache_hit_pct" in metrics_py
        and len(task_dirs) >= 8,
        f"eval/runner.py must build minicoding-app, eval/metrics.py must support SQLite+cache metrics, and eval/tasks must have >=8 tasks (found {len(task_dirs)})",
    )

    # 83. RFC-0004 Deep Audit Closure: OpenAI vision image_url, FallbackProvider clears primary model on failover,
    # ModelSwitch + set_context_window, config review_diff + allow_worktree_setup_hook wired, zero storage.append bypass in rt.rs, Web mid-turn steer
    chat_input_tsx = read_text("crates/minicoding-web/src/components/chat/ChatInput.tsx")
    record(
        "v2_2_deep_audit_closure",
        '"type": "image_url"' in openai_rs
        and "candidate_req.params.model.clear()" in router_rs
        and "fn set_context_window(" in ctx_trait_rs
        and "CompactionPhase::ModelSwitch" in rt_rs
        and "rt.verify_review_diff()" in exec_rs
        and "allow_worktree_setup_hook" in core_cfg
        and ".with_setup_hook(config.tools.allow_worktree_setup_hook)" in sdk_builder
        and ".with_setup_hook(config.tools.allow_worktree_setup_hook)" in server_builder
        and "self.storage.append(" not in rt_rs
        and "onSteer?:" in chat_input_tsx,
        "Deep audit invariants: OpenAI vision image_url, FallbackProvider model clear, ModelSwitch compaction, review_diff & worktree hook config wiring, zero rt.rs Outbox bypass, and Web mid-turn steer",
    )

    # 84. RFC-0005 Track A: ThinkingBlock persistence & native OpenAI Responses API
    msg_rs = strip_test_module(read_text("crates/minicoding-core/src/model/message.rs"))
    acc_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/accumulator.rs"))
    responses_rs = strip_test_module(read_text("crates/minicoding-providers/src/openai_responses.rs"))
    record(
        "anthropic_thinking_block_and_openai_responses_api",
        "Thinking {" in msg_rs
        and "ThinkingSignature(" in acc_rs
        and "strip_thinking_blocks" in transform_rs
        and "pub struct OpenAiResponsesProvider" in responses_rs
        and "fn supports_remote_compaction(&self) -> bool" in responses_rs
        and "OPENAI_RESPONSES_PROVIDER_ID" in provider_setup_rs,
        "ContentBlock::Thinking + signature persistence must stay intact, and OpenAiResponsesProvider must implement /v1/responses with remote compaction",
    )

    # 85. RFC-0005 Track B: [provider.roles] -> RoleRouter & anti-bloat ToolProfile wired end-to-end
    tool_reg_rs = strip_test_module(read_text("crates/minicoding-core/src/tool/registry.rs"))
    subagent_rs = strip_test_module(read_text("crates/minicoding-app/src/sdk/subagent.rs"))
    record(
        "role_router_config_and_tool_profile_wired",
        "pub roles:" in core_cfg
        and "pub enum ToolProfile" in core_cfg
        and "pub fn schemas_for_profile(" in tool_reg_rs
        and "schemas_for_profile(config.tools.profile)" in ctx_mgr
        and "pub(crate) fn build_role_router(" in provider_setup_rs
        and "pub fn with_role_router(" in subagent_rs
        and ".with_role_router(role_router)" in sdk_builder
        and ".with_role_router(role_router)" in server_builder
        and "ModelRole::Reviewer" in review_rs,
        "ProviderConfig.roles -> RoleRouter and ToolProfile schema filtering must be wired across core, SDK, Server, Subagent, and Review Sensor",
    )

    # 86. RFC-0005 Track C: Stale Context Read Detection & L1 priority observation masking
    mask_rs = strip_test_module(read_text("crates/minicoding-core/src/context/engine/compress/mask.rs"))
    record(
        "stale_context_read_detection_and_priority_mask",
        "pub fn detect_stale_read_call_ids(" in mask_rs
        and "fn mask_stale_read_content(" in mask_rs
        and "modified in later turn" in mask_rs,
        "L1 observation masking must detect and prioritize masking stale fs.read results superseded by subsequent file writes/edits",
    )

    # 87. RFC-0005 Track D: HTTP/Web multimodal attachments & professional GridBackground branding
    http_rs = strip_test_module(read_text("crates/minicoding-app/src/server/http.rs"))
    session_mgr_rs = strip_test_module(read_text("crates/minicoding-app/src/server/session_mgr.rs"))
    app_tsx = read_text("crates/minicoding-web/src/App.tsx")
    grid_bg_exists = (REPO_ROOT / "crates/minicoding-web/src/components/GridBackground.tsx").exists()
    anime_bg_exists = (REPO_ROOT / "crates/minicoding-web/src/components/AnimeBackground.tsx").exists()
    record(
        "http_web_multimodal_and_professional_branding",
        "attachments: Vec<minicoding_core::model::Attachment>" in http_rs
        and "pub async fn send_user_input_boxed(" in session_mgr_rs
        and "handlePaste" in chat_input_tsx
        and "Paperclip" in chat_input_tsx
        and "GridBackground" in app_tsx
        and grid_bg_exists
        and not anime_bg_exists,
        "HTTP/Web must support multimodal image attachments with size limits and use professional GridBackground branding",
    )

    # 88. RFC-0005 Track E: Windows Job memory limit + doctor container probe + smart init + ablation.py + god-file split
    win_sandbox_rs = strip_test_module(read_text("crates/minicoding-sandbox/src/windows.rs"))
    doctor_rs = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/doctor.rs"))
    ablation_py = read_text("eval/ablation.py")
    builtin_loc = len((REPO_ROOT / "crates/minicoding-core/src/policy/engine/builtin.rs").read_text(encoding="utf-8").splitlines())
    record(
        "windows_job_memory_limit_smart_init_ablation_and_hygiene",
        "JOB_OBJECT_LIMIT_JOB_MEMORY" in win_sandbox_rs
        and "probe_command_exists" in doctor_rs
        and "pub fn detect_project_stack(" in init_rs
        and "def render_markdown_table(" in ablation_py
        and builtin_loc < 500,
        f"Windows sandbox must enforce Job memory cap, doctor must probe WSL/Docker, init must detect stack, ablation.py must exist, and builtin.rs must be <500 LOC (found {builtin_loc})",
    )

    # 89. RFC-0005 Deep Security & Telemetry Closure:
    # Host-Side Handoff + .minicoding/ + PowerShell -enc protection, unified Anthropic total input usage,
    # fallible SSE error mapping, subagent cost rollup into parent SessionCostStats, actionable Hashline errors,
    # profile-aware /context breakdown, and Web persisted Thinking rendering + zero .petal CSS residue
    patch_rules_rs = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/patch_rules.rs"))
    shell_analyzer_rs = (
        strip_test_module(read_text("crates/minicoding-core/src/policy/engine/shell_ast/analyzer.rs"))
        + "\n"
        + strip_test_module(read_text("crates/minicoding-core/src/policy/engine/shell_ast/analyzer_allow.rs"))
    )
    stream_runner_rs = strip_test_module(read_text("crates/minicoding-providers/src/common/stream_runner.rs"))
    spawn_rs = strip_test_module(read_text("crates/minicoding-tools/src/task/spawn.rs"))
    fs_mod_txt = strip_test_module(read_text("crates/minicoding-tools/src/fs/mod.rs"))
    fs_edit_rs = strip_test_module(read_text("crates/minicoding-tools/src/fs/edit.rs"))
    msg_bubble_tsx = read_text("crates/minicoding-web/src/components/chat/MessageBubble.tsx")
    index_css = read_text("crates/minicoding-web/src/index.css")
    record(
        "v2_3_deep_security_and_telemetry_closure",
        "in_harness_config_dir" in patch_rules_rs
        and "targets_host_exec_config" in patch_rules_rs
        and "-encodedcommand" in shell_analyzer_rs
        and "lines_to_deltas_fallible" in stream_runner_rs
        and "parse_fallible" in responses_rs
        and "saturating_sub(cached_write)" in catalog_rs
        and "pub fn merge(&mut self, other: &Self)" in catalog_rs
        and "parent_stats.merge(&result.cost_stats)" in spawn_rs
        and "format_actionable_hashline_error(" in fs_mod_txt
        and "format_hashline_error_redacted(" in fs_edit_rs
        and "context_breakdown_for_request" in rt_rs
        and "extractThinking" in msg_bubble_tsx
        and ".petal" not in index_css,
        "Deep v2.3 closure: Host-Side Handoff & PowerShell -enc protection, unified Anthropic usage, fallible SSE errors, subagent cost rollup, actionable Hashline errors, profile-aware /context, and Web Thinking + clean CSS",
    )

    # 90. RFC-0005 Zero-Trust & Harness Ergonomics Closure:
    # Encoded pipeline shell AST blocking (CVE-2026-1337), HTTP Host header DNS-rebinding guard (CVE-2026-82533),
    # extended stealth Host-Side Handoff (.husky/.npmrc/.gitmodules), RetryProvider::supports_remote_compaction forwarding,
    # Silent-Success passing test output compaction, and declarative .minicoding/permissions.toml
    retry_rs = strip_test_module(read_text("crates/minicoding-providers/src/common/retry.rs"))
    spill_rs = strip_test_module(read_text("crates/minicoding-core/src/tool/spill.rs"))
    proj_rules_rs = strip_test_module(read_text("crates/minicoding-core/src/policy/project_rules.rs"))
    perm_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/permission.rs"))
    http_guard_rs = strip_test_module(read_text("crates/minicoding-app/src/server/http_guard.rs"))
    record(
        "zero_trust_encoded_pipe_dns_rebinding_silent_success_and_project_rules",
        "DECODER_BINARIES" in shell_analyzer_rs
        and "saw_decoder" in shell_analyzer_rs
        and "is_allowed_host_header" in http_guard_rs
        and '".husky"' in patch_rules_rs
        and '".gitmodules"' in patch_rules_rs
        and "fn supports_remote_compaction(&self) -> bool" in retry_rs
        and "stream.next().await" in retry_rs
        and "pub fn try_compact_passing_test_output(" in spill_rs
        and "pub struct ProjectPermissions" in proj_rules_rs
        and "ProjectPermissions::load_from_workdir" in perm_rs
        and "render_starter_permissions_toml" in init_rs,
        "Zero-trust & harness ergonomics: encoded pipeline AST guard, HTTP Host DNS-rebinding guard, .husky/.gitmodules protection, RetryProvider remote-compaction forwarding, Silent-Success test compaction, and .minicoding/permissions.toml",
    )

    # 91. Deep Security, Redaction, Performance & Protocol Hardening Closure:
    # C-04 redaction across post_compact / Hashline error slices / git.diff / project_doc @import,
    # non-blocking fs.list(recursive), TUI mid-turn /steer, MCP InflightRemoveGuard & NotReady recovery,
    # and bounded Shell AST lexer input size
    post_compact_rs = strip_test_module(read_text("crates/minicoding-core/src/context/engine/compress/post_compact.rs"))
    fs_multi_rs = strip_test_module(read_text("crates/minicoding-tools/src/fs/multiedit.rs"))
    git_diff_rs = strip_test_module(read_text("crates/minicoding-tools/src/git/diff.rs"))
    proj_doc_rs = strip_test_module(read_text("crates/minicoding-store/src/memory/project_doc/loader.rs"))
    fs_list_rs = strip_test_module(read_text("crates/minicoding-tools/src/fs/list.rs"))
    tui_app_rs = strip_test_module(read_text("crates/minicoding-app/src/tui/app.rs"))
    shell_lexer_rs = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/shell_ast/lexer.rs"))
    record(
        "deep_redaction_and_runtime_hardening_closure",
        "crate::policy::redact(" in post_compact_rs
        and "MAX_POST_COMPACT_FILE_BYTES" in post_compact_rs
        and "minicoding_core::policy::redact(" in fs_mod_txt
        and "format_hashline_error_redacted(" in fs_edit_rs
        and "format_hashline_error_redacted(" in fs_multi_rs
        and "--no-ext-diff" in git_diff_rs
        and "--no-textconv" in git_diff_rs
        and "minicoding_core::policy::redact(" in git_diff_rs
        and "IMPORT_SKIP_SENSITIVE" in proj_doc_rs
        and "MAX_DOC_FILE_BYTES" in proj_doc_rs
        and "spawn_blocking" in fs_list_rs
        and "mid_turn_allowed" in tui_app_rs
        and "struct InflightRemoveGuard" in mcp_rmcp
        and "MAX_COMMAND_BYTES" in shell_lexer_rs,
        "Deep hardening: C-04 redaction in post_compact/Hashline/git.diff/@import, bounded file sizes, async fs.list, TUI mid-turn /steer, MCP inflight guard, and Shell AST input cap",
    )

    # 92. Shell AST Harmless Guard, Spill Non-Zero Safety & Base64 Multimodal Wire Protocol:
    # is_harmless_command blocks outside/sensitive paths and mutating git flags,
    # spill.rs refuses to compact non-zero exit logs and writes asynchronously via spawn_blocking,
    # and Attachment::Image supports Base64 wire serialization + backward-compatible deserialization
    session_model_rs = strip_test_module(read_text("crates/minicoding-core/src/model/session.rs"))
    harness_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/harness.rs"))
    chat_input_tsx = read_text("crates/minicoding-web/src/components/chat/ChatInput.tsx")
    record(
        "harmless_path_guard_spill_nonzero_safety_and_base64_attachments",
        "arg_targets_outside_or_sensitive" in shell_analyzer_rs
        and "is_harmless_git_command" in shell_analyzer_rs
        and '"--no-index"' in shell_analyzer_rs
        and '"[exit code:"' in spill_rs
        and "async fn write_spilled_log(" in spill_rs
        and "deserialize_bytes_or_base64" in session_model_rs
        and "serialize_base64_bytes" in session_model_rs
        and "pub fn decode_base64(" in harness_rs
        and "bytesToBase64(" in chat_input_tsx,
        "Shell harmless guard must reject outside/sensitive paths & mutating git flags, spill.rs must never compact non-zero exits and write off-thread, and Attachment::Image must use Base64 wire encoding with byte-array compatibility",
    )

    # 93. LSP Windows URI & Server-Request Safety, Worktree Hook Hardening, Sidecar Retention & Desktop File Guard:
    # lsp/manager.rs strips Windows \\?\ verbatim prefix & handles server-to-client requests without hijacking client IDs,
    # worktree.rs disables git hooks/fsmonitor, unified `minicoding serve` enforces /v1 & full-access confirmation,
    # sidecar.rs retains standalone child & bounds port heuristic, desktop open_workspace_file blocks executables/URLs,
    # and Web useChat gates 5s pending polling to active turns/dialogs
    desktop_sidecar_rs = strip_test_module(read_text("crates/minicoding-desktop/src/sidecar.rs"))
    desktop_main_rs = strip_test_module(read_text("crates/minicoding-desktop/src/main.rs"))
    use_chat_ts = read_text("crates/minicoding-web/src/hooks/useChat.ts")
    record(
        "lsp_windows_uri_worktree_hooks_sidecar_retention_and_desktop_guard",
        'strip_prefix("//?/")' in lsp_mgr_rs
        and "normalize_uri_key(" in lsp_mgr_rs
        and 'method == "workspace/configuration"' in lsp_mgr_rs
        and "core.hooksPath=/dev/null" in worktree_rs
        and '"https://api.openai.com/v1"' in serve_rs
        and "pub fn resolve_serve_provider_config(" in serve_rs
        and "pub fn validate_http_startup_guards(" in serve_rs
        and "STANDALONE_SIDECAR" in desktop_sidecar_rs
        and "BLOCKED_EXEC_EXTS" in desktop_main_rs
        and "shouldPollPending" in use_chat_ts,
        "LSP must strip Windows \\\\?\\ prefix and reply to server requests, worktree must disable git hooks, unified serve.rs must enforce /v1 config & C-22 guards, sidecar must retain standalone child, desktop must block opening executables, and Web must gate pending poll",
    )

    # 94. Consolidation Closure: legacy LSP-as-Agent/NDJSON/warm_up removed,
    # MemoryQuerySlot replaced by PromptContext::user_query, SQLite default backend,
    # unified undo_workspace / slash helpers / SKILL.md template engine / fs & shell helpers
    root_cargo_txt = read_text("Cargo.toml")
    app_cargo_txt = read_text("crates/minicoding-app/Cargo.toml")
    proto_event_txt = strip_test_module(read_text("crates/minicoding-protocol/src/event.rs"))
    mcp_trait_txt = strip_test_module(read_text("crates/minicoding-core/src/mcp/trait_def.rs"))
    prompt_ctx_txt = strip_test_module(read_text("crates/minicoding-core/src/prompt/context.rs"))
    slash_txt = strip_test_module(read_text("crates/minicoding-core/src/util/slash.rs"))
    skill_core_txt = strip_test_module(read_text("crates/minicoding-core/src/skill/mod.rs"))
    skill_tool_txt = strip_test_module(read_text("crates/minicoding-tools/src/skills/mod.rs"))
    shell_mod_txt = strip_test_module(read_text("crates/minicoding-tools/src/shell/mod.rs"))
    record(
        "arch_consolidation_legacy_removed_and_unified_abstractions",
        not (REPO_ROOT / "crates/minicoding-app/src/server/lsp.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-app/src/server/lsp_prompter.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-app/src/server/ndjson.rs").exists()
        and "tower-lsp" not in root_cargo_txt
        and "tower-lsp" not in app_cargo_txt
        and "NdjsonCommandKind" not in proto_event_txt
        and "fn warm_up(" not in mcp_trait_txt
        and "fn warm_up(" not in mcp_rmcp
        and "pub user_query: Option<String>" in prompt_ctx_txt
        and "MemoryQuerySlot" not in sdk_builder
        and "MemoryQuerySlot" not in server_builder
        and "MemoryQuerySlot" not in cli_repl
        and "pub const fn default_backend()" in bundle_rs
        and "pub async fn undo_workspace(" in rt_rs
        and "undo_workspace(" in actor_rs
        and "undo_workspace(" in cli_repl
        and "undo_workspace(" in http_rs
        and "pub fn help_lines()" in slash_txt
        and "slash::help_lines()" in cli_repl
        and "slash::help_lines()" in tui_app_rs
        and "pub fn render_template(" in skill_core_txt
        and "render_template(" in exec_rs
        and "render_template(" in skill_tool_txt
        and "read_editable_file(" in fs_mod_txt
        and "read_editable_file(" in fs_edit_rs
        and "read_editable_file(" in fs_multi_rs
        and "format_hashline_error_redacted(" in fs_mod_txt
        and "build_shell_command(" in shell_mod_txt
        and "build_shell_command(" in shell_run
        and "build_shell_command(" in shell_bg,
        "Legacy LSP-as-Agent/NDJSON/warm_up/MemoryQuerySlot must be removed, SQLite must be default backend, and undo/slash/skill-template/fs-edit/shell-spawn helpers must share single sources of truth",
    )

    # 95. Eval Check Pipefail, 8-Task Mock Coverage, Skill Symlink Guard & Shared Serve Config:
    # all eval check.sh enforce pipefail, mock_server.py covers all 8 tasks with valid schema & cross-platform fs.write,
    # skills/mod.rs routes reads through symlink_metadata guard, and serve.rs/bin/server.rs share resolve_serve_provider_config
    check_scripts = sorted((REPO_ROOT / "eval" / "tasks").glob("*/check.sh"))
    all_checks_pipefail = len(check_scripts) >= 8 and all(
        "set -euo pipefail" in p.read_text(encoding="utf-8") for p in check_scripts
    )
    mock_srv_py = read_text("eval/mock_server.py")
    skills_store_rs = strip_test_module(read_text("crates/minicoding-store/src/memory/skills/mod.rs"))
    record(
        "eval_pipefail_mock_all_8_skill_symlink_and_shared_serve_cfg",
        all_checks_pipefail
        and all(
            tid in mock_srv_py
            for tid in ("L1-001", "L2-001", "L2-010", "L2-011", "L3-001", "L4-001", "L4-010", "L4-011")
        )
        and '"old_string"' in mock_srv_py
        and "touch " not in mock_srv_py
        and "fn read_skill_file_safe(" in skills_store_rs
        and "symlink_metadata(" in skills_store_rs
        and "pub fn resolve_serve_provider_config(" in serve_rs
        and not (REPO_ROOT / "crates/minicoding-app/src/bin/server.rs").exists(),
        "All eval check.sh must enable pipefail, mock_server.py must cover all 8 tasks cross-platform, DiskSkillStore must reject symlinks via read_skill_file_safe, and unified serve.rs must own resolve_serve_provider_config without duplicate bin/server.rs",
    )

    # 96. Windows 10/11 Token Hardening, LSP RAII Cleanup, Legacy JSONL Fallback, MessageMeta Usage & Eval Safety:
    # windows.rs strips privileges & enforces Low Integrity MIC for ReadOnly + System32-only DLL probe,
    # LspClientManager exposes std::sync::Mutex + LspShutdownGuard wired into exec/review/tui/http & cli exit,
    # SessionManager & session_load transparently fallback/import legacy JSONL under default SQLite backend,
    # MessageMeta & StreamAccumulator persist input_tokens/cache_read_tokens, and eval scripts are Windows/WAL-safe
    win_sandbox = strip_test_module(read_text("crates/minicoding-sandbox/src/windows.rs"))
    eval_runner_py = read_text("eval/runner.py")
    eval_ablation_py = read_text("eval/ablation.py")
    eval_metrics_py = read_text("eval/metrics.py")
    tui_bin_rs = strip_test_module(read_text("crates/minicoding-app/src/bin/tui.rs"))
    session_load_rs = strip_test_module(read_text("crates/minicoding-app/src/sdk/session_load.rs"))
    accumulator_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/accumulator.rs"))
    record(
        "win10_11_token_hardening_lsp_cleanup_jsonl_fallback_and_eval_safety",
        "fn harden_child_token(" in win_sandbox
        and "SECURITY_MANDATORY_LOW_RID" in win_sandbox
        and "AdjustTokenPrivileges(" in win_sandbox
        and "LOAD_LIBRARY_SEARCH_SYSTEM32" in win_sandbox
        and "pub fn probe_capabilities()" in win_sandbox
        and "pub struct LspShutdownGuard" in lsp_mgr_rs
        and "pub fn shutdown_all_sync(&self)" in lsp_mgr_rs
        and "shutdown_guard()" in exec_rs
        and "shutdown_guard()" in review_rs
        and "shutdown_guard()" in tui_bin_rs
        and "shutdown_guard()" in http_rs
        and "shutdown_guard()" in cli_main
        and "legacy_jsonl" not in session_mgr
        and "load_messages_from_sqlite(" in session_load_rs
        and "cache_read_tokens" in accumulator_rs
        and "PRAGMA query_only = ON" in eval_metrics_py
        and "_find_bash(" in eval_runner_py
        and "ignore_cleanup_errors=True" in eval_runner_py
        and "ignore_cleanup_errors=True" in eval_ablation_py,
        "Windows sandbox must strip privileges & enforce Low Integrity MIC + System32 DLL probe, LSP must use RAII LspShutdownGuard across exit paths, SQLite must fallback/import legacy JSONL, usage must persist cache_read_tokens, and eval must be Windows/WAL-safe",
    )

    # 97. Windows CRLF Multi-Line Edit, Win32 TokenIntegrityLevel Length Spec, Shadow Git Hook Guard & ACP/CLI Parity:
    # fs.edit/fs.multiedit share replace_text_preserving_eol for Windows CRLF repos,
    # windows.rs computes TokenIntegrityLevel size with GetLengthSid,
    # checkpoint.rs disables core.hooksPath & core.fsmonitor, acp.rs binds LspShutdownGuard,
    # and CLI session_cmd lists legacy JSONL sessions under SQLite default
    acp_rs = strip_test_module(read_text("crates/minicoding-app/src/server/acp.rs"))
    session_cmd_rs = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/session_cmd.rs"))
    record(
        "crlf_edit_win32_sid_len_checkpoint_hooks_and_acp_cli_parity",
        "replace_text_preserving_eol(" in fs_mod_txt
        and "replace_text_preserving_eol(" in fs_edit_rs
        and "replace_text_preserving_eol(" in fs_multi_rs
        and "GetLengthSid(" in win_sandbox
        and "core.hooksPath=/dev/null" in checkpoint_rs
        and "core.fsmonitor=false" in checkpoint_rs
        and "shutdown_guard()" in acp_rs
        and "SessionAction::Migrate" in session_cmd_rs,
        "fs.edit/multiedit must preserve CRLF via replace_text_preserving_eol, windows.rs must add GetLengthSid to TokenIntegrityLevel size, checkpoint.rs must disable git hooks/fsmonitor, acp.rs must bind shutdown_guard, and CLI session subcommand must provide explicit `session migrate`",
    )

    # 98. RFC-0006 Flagship Consolidation: Win10/11 AppContainer + SeChangeNotifyPrivilege fix,
    # SQLite FTS5 memory retrieval (hand-rolled vector.rs removed), empty ExtensionHost removed,
    # shared util::terminal helpers, Shadow Git diff_session wired to Web /workspace/diff,
    # Subagent ToolProfile + read_only physical pruning (dead ToolGroup removed),
    # SKILL.md-only recipes, and outer-harness CI 8-task mock eval smoke
    win_ac_rs = strip_test_module(read_text("crates/minicoding-sandbox/src/windows_appcontainer.rs"))
    sqlite_mod_rs = sqlite_mod
    retrieval_rs = strip_test_module(read_text("crates/minicoding-store/src/memory/retrieval.rs"))
    terminal_util_rs = strip_test_module(read_text("crates/minicoding-core/src/util/terminal.rs"))
    workspace_srv_rs = strip_test_module(read_text("crates/minicoding-app/src/server/workspace.rs"))
    subagent_model_rs = strip_test_module(read_text("crates/minicoding-core/src/model/subagent.rs"))
    subagent_sdk_rs = strip_test_module(read_text("crates/minicoding-app/src/sdk/subagent.rs"))
    ci_yml = read_text(".github/workflows/ci.yml")
    record(
        "rfc0006_flagship_consolidation_fts5_appcontainer_shadow_diff_and_ci",
        not (REPO_ROOT / "crates/minicoding-store/src/memory/vector.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-core/src/extension").exists()
        and (REPO_ROOT / "crates/minicoding-core/src/prompt/contributors/mod.rs").exists()
        and "fn disable_privileges_except_change_notify(" in win_sandbox
        and "pub fn spawn_in_appcontainer(" in win_ac_rs
        and "fn prepare_appcontainer_env(" in win_ac_rs
        and "PROC_THREAD_ATTRIBUTE_HANDLE_LIST" in win_ac_rs
        and "fn spawn_sandboxed(" in win_sandbox
        and "spawn_sandboxed(" in shell_run
        and "pub fn replace_memory_corpus_if_changed(" in sqlite_mod_rs
        and "pub fn replace_memory_corpus(" in sqlite_mod_rs
        and "space_cjk_for_fts(" in sqlite_mod_rs
        and "from_sqlite_and_markdown(" in retrieval_rs
        and "spawn_blocking(" in auto_contrib_rs
        and "pub fn load_input_history(" in terminal_util_rs
        and "pub fn permission_shortcuts_hint(" in terminal_util_rs
        and "fn diff_session(" in checkpoint_rs
        and "pub async fn workspace_diff(" in rt_rs
        and "runtime.workspace_diff()" in workspace_srv_rs
        and "pub tool_profile: ToolProfile" in subagent_model_rs
        and "pub read_only: bool" in subagent_model_rs
        and "fn build_child_registry_for(" in subagent_sdk_rs
        and "enum ToolGroup" not in tool_reg_rs
        and not (REPO_ROOT / "crates/minicoding-app/src/cli/commands/recipe.rs").exists()
        and "eval/mock_server.py" in ci_yml
        and "eval/runner.py" in ci_yml,
        "RFC-0006: must remove vector.rs/ExtensionHost/ToolGroup/legacy TOML recipes, wire SQLite FTS5 memory, Win10/11 AppContainer + SeChangeNotify fix, util::terminal, Shadow Git workspace_diff, Subagent ToolProfile pruning, and CI 8-task eval smoke",
    )

    # 99. RFC-0007 Wave 1: Win10/11 AppContainer LPAC + HANDLE_LIST + Toolchain RO Policy,
    # zero-fs2 storage, toml 1.x, First-Launch auto-init,
    # and AutoMemory single-source state.db::auto_memories
    store_cargo_txt = read_text("crates/minicoding-store/Cargo.toml")
    auto_mem_rs = strip_test_module(read_text("crates/minicoding-store/src/memory/auto.rs"))
    record(
        "rfc0007_wave1_lpac_native_lock_toml1_first_launch_and_sqlite_auto_memory",
        "PROC_THREAD_ATTRIBUTE_HANDLE_LIST" in win_ac_rs
        and "PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY" in win_ac_rs
        and "prepare_appcontainer_env(" in win_ac_rs
        and "discover_safe_toolchain_ro_dirs(" in win_ac_rs
        and "assign_process_handle_to_job(" in win_ac_rs
        and "fs2" not in root_cargo_txt
        and "fs2" not in store_cargo_txt
        and not (REPO_ROOT / "crates/minicoding-store/src/lock.rs").exists()
        and 'toml = "1' in root_cargo_txt
        and "fn maybe_run_first_launch_init(" in cli_main
        and "CREATE TABLE IF NOT EXISTS auto_memories" in sqlite_mod_rs
        and "pub fn load_auto_memories(" in sqlite_mod_rs
        and "pub fn default_with_bundle(" in auto_mem_rs
        and "AutoMemory::default_with_bundle(" in sdk_builder
        and "AutoMemory::default_with_bundle(" in server_builder
        and (
            "tokio::fs::canonicalize(" in http_rs
            or "tokio::fs::canonicalize(" in http_guard_rs
        ),
        "RFC-0007 Wave 1: AppContainer must enforce HANDLE_LIST + LPAC + LOCALAPPDATA env + safe toolchain RO dirs, fs2 & legacy lock.rs must be removed, toml must be 1.x, CLI must guide first-launch init, AutoMemory must use state.db::auto_memories, and HTTP create_session must use async canonicalize",
    )

    # 100. RFC-0007 Wave 2: SQLite sole runtime backend (legacy JSONL confined to explicit `session migrate` + `session export`),
    # Shadow Git sole undo & diff engine,
    # and ablation.py enforces explicit 3-mode (dry-run/mock/real) banners with real-baseline overwrite guard
    ablation_md = read_text("eval/ablation_report.md")
    record(
        "rfc0007_wave2_shadow_git_primary_jsonl_readonly_export_and_eval_honesty",
        "open_legacy_jsonl_readonly" not in bundle_rs
        and "open_legacy_jsonl_readonly" not in session_load_rs
        and "open_legacy_jsonl_readonly" not in session_mgr
        and "open_legacy_jsonl_readonly" not in session_cmd_rs
        and "open_legacy_jsonl_readonly" not in tui_bin_rs
        and "SessionAction::Migrate" in session_cmd_rs
        and "SessionAction::Export" in session_cmd_rs
        and "export_session_jsonl(" in session_cmd_rs
        and "self.undo_via_checkpoint_fallback(steps).await" in rt_rs
        and "let Ok(cp_store) = minicoding_store::ShadowGitCheckpointStore::open_default()" in sdk_builder
        and "let Ok(cp_store) = minicoding_store::ShadowGitCheckpointStore::open_default()" in server_builder
        and "def _existing_report_is_real(" in eval_ablation_py
        and "Benchmark Mode:" in eval_ablation_py
        and "Benchmark Mode:" in ablation_md,
        "RFC-0007 Wave 2: hot paths must use SQLite exclusively while keeping `session migrate` & `session export`, Shadow Git must be sole undo/diff engine in Runtime/builders, and ablation.py must enforce explicit 3-mode banners & real-baseline protection",
    )

    # 101. RFC-0008: Deferred Tool Loading (tool.search), Session Hygiene (limit/prune/ephemeral),
    # Always-On PromptPipeline (no extensions feature gate), Mandatory SQLite Core,
    # NonInteractivePrompter in exec/review, ReadOnly shadow-checkpoint skip, & zero-poll background shell
    deferred_tool_rs = strip_test_module(read_text("crates/minicoding-core/src/tool/deferred.rs"))
    perm_exec_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/permission_exec.rs"))
    perm_exec_early_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/permission_exec.rs"))
    record(
        "rfc0008_deferred_tools_session_hygiene_mandatory_sqlite_and_zero_poll_bg",
        "pub struct ToolSearch" in deferred_tool_rs
        and "pub fn is_deferrable_tool(" in deferred_tool_rs
        and "pub fn register_tool_search(" in tool_reg_rs
        and "pub fn schemas_for_request(" in tool_reg_rs
        and "tools.register_tool_search()" in sdk_builder
        and "schemas_for_request(" in ctx_mgr
        and "deferred_tool_names(" in ctx_mgr
        and "SessionAction::Prune" in session_cmd_rs
        and "pub fn prune_sessions_older_than_sync(" in sqlite_mod_rs
        and "pub fn in_memory()" in bundle_rs
        and "pub ephemeral: bool" in exec_rs
        and "NonInteractivePrompter::new()" in exec_rs
        and "NonInteractivePrompter::new()" in review_rs
        and "build_runtime_fail_closed_with_ephemeral(" in review_rs
        and '"extensions"' not in app_cargo_txt
        and 'feature = "extensions"' not in provider_setup_rs
        and "rusqlite = { workspace = true }" in store_cargo_txt
        and ":(exclude,glob)**/node_modules" in checkpoint_rs
        and (
            "SandboxPolicy::ReadOnly" in rt_rs
            or "SandboxPolicy::ReadOnly" in perm_exec_early_rs
        )
        and "tokio::select!" in shell_bg
        and "try_wait(" not in shell_bg
        and "WARNED_UNKNOWN_MODELS" in catalog_rs,
        "RFC-0008: must wire tool.search deferred loading, session list/prune + exec --ephemeral, remove extensions gate, make rusqlite mandatory, force NonInteractivePrompter in exec/review, skip ReadOnly shadow capture, recursively exclude **/node_modules, deduplicate unknown model warnings, and use zero-poll tokio::select! for background shells",
    )

    # 102. Schema Parity, Zero-Side-Effect Legacy JSONL, True Ephemeral Zero-Footprint,
    # Context Breakdown Deferred Parity, Windows `dir` Harmless Switch & Fresh README
    config_schema_json = read_text("docs/config.schema.json")
    readme_md = read_text("README.md")
    record(
        "schema_parity_readonly_legacy_jsonl_true_ephemeral_and_context_parity",
        '"deferred_tools"' in core_cfg
        and '"deferred_tools"' in config_schema_json
        and '"default": "sqlite"' in core_cfg
        and '"default": "sqlite"' in config_schema_json
        and "pub const fn open_readonly(" in legacy_jsonl_rs
        and "LegacyJsonlReader::open_readonly(" in sqlite_mig
        and ("if !ephemeral {" in sdk_builder or "if !ephemeral &&" in sdk_builder)
        and "fn context_breakdown_for_request(" in ctx_mgr
        and "context_breakdown_for_request(" in rt_rs
        and "fn is_safe_windows_dir_switch(" in shell_ast_analyzer
        and "NDJSON" not in readme_md
        and "参数化 TOML Recipe" not in readme_md
        and "RFC (0001–0010)" in readme_md,
        "config_json_schema & docs/config.schema.json must stay in sync (deferred_tools + sqlite default), legacy JSONL readonly open must never mkdir sessions/, ephemeral runs must skip shadow checkpoint writes, /context must honor deferred_tools, Windows dir switches must be harmless, and README must not advertise removed NDJSON/TOML recipes",
    )

    # 103. RFC-0009: Auto Mode safety classifier, HookDecision::Defer + actionable errors,
    # supply-chain MCP SHA-256 pinning & ScanMcpInjection PostToolUse hook,
    # cross-session ProgressContributor + progress.update, empty feature/legacy cleanup,
    # and flagship Web/Desktop UX (CommandPalette, Toaster, Auto Mode UI, session search/delete, keyboard approval)
    hooks_trait_rs = strip_test_module(read_text("crates/minicoding-core/src/hooks/trait_def.rs"))
    hooks_builtin_rs = strip_test_module(read_text("crates/minicoding-core/src/hooks/engine/builtin.rs"))
    hooks_registry_rs = strip_test_module(read_text("crates/minicoding-core/src/hooks/engine/registry.rs"))
    mcp_trait_rs = strip_test_module(read_text("crates/minicoding-core/src/mcp/trait_def.rs"))
    progress_contrib_rs = strip_test_module(read_text("crates/minicoding-core/src/prompt/contributors/progress.rs"))
    task_mod_rs = strip_test_module(read_text("crates/minicoding-tools/src/task/mod.rs"))
    web_app_tsx = read_text("crates/minicoding-web/src/App.tsx")
    web_sidebar_tsx = read_text("crates/minicoding-web/src/components/layout/Sidebar.tsx")
    web_perm_tsx = read_text("crates/minicoding-web/src/components/permission/PermissionDialog.tsx")
    web_ui_ts = read_text("crates/minicoding-web/src/stores/ui.ts")
    record(
        "rfc0009_auto_mode_defer_supply_chain_progress_and_flagship_web_ux",
        "PermissionMode::Auto" in builtin
        and "Defer" in hooks_trait_rs
        and "pub struct ScanMcpInjection" in hooks_builtin_rs
        and "ScanMcpInjection::new()" in hooks_registry_rs
        and "pub sha256: Option<String>" in mcp_trait_rs
        and "fn verify_stdio_binary_sha256(" in mcp_security
        and "pub struct ProgressContributor" in progress_contrib_rs
        and not (REPO_ROOT / "crates/minicoding-core/src/tool/progress.rs").exists()
        and "fn sync_tasks_to_progress(" in task_mod_rs
        and "ProgressContributor" in provider_setup_rs
        and "pub supports_vision: Option<bool>" in core_cfg
        and '"memory"' not in app_cargo_txt
        and '"hooks"' not in app_cargo_txt
        and '"file-undo"' not in app_cargo_txt
        and "set_cancel_token" not in tui_app_rs
        and not (REPO_ROOT / "crates/minicoding-app/src/sdk/store.rs").exists()
        and (REPO_ROOT / "crates/minicoding-web/src/components/layout/CommandPalette.tsx").exists()
        and (REPO_ROOT / "crates/minicoding-web/src/components/ui/Toaster.tsx").exists()
        and "window.alert(" not in web_app_tsx
        and "CommandPalette" in web_app_tsx
        and "Toaster" in web_app_tsx
        and 'key: "auto"' in web_ui_ts
        and "useDeleteSession" in web_sidebar_tsx
        and "onKeyDown" in web_perm_tsx,
        "RFC-0009: must implement Auto Mode classifier, HookDecision::Defer, MCP SHA-256 pinning & ScanMcpInjection hook, ProgressContributor synced from task.*, supports_vision override, empty feature & deprecated cleanup, and flagship Web/Desktop UX (CommandPalette, Toaster without window.alert, Auto Mode, session search/delete, keyboard permission approval)",
    )

    # 104. RFC-0010: Internal Structural Debt Reduction (SSE sync subscribe before spawn,
    # 5-in-1 read-only legacy_jsonl.rs, God-File decomposition of rt.rs & sqlite/mod.rs,
    # and zero/minimal non-test .unwrap()/.expect() hygiene)
    sse_rs = strip_test_module(read_text("crates/minicoding-app/src/server/sse.rs"))
    rt_core_loc = len(read_text("crates/minicoding-core/src/runtime/rt.rs").splitlines())
    sqlite_core_loc = len(read_text("crates/minicoding-store/src/sqlite/mod.rs").splitlines())
    sse_live_body = sse_rs.split("pub fn sse_live(", 1)[-1]
    sse_sub_before_spawn = 0 <= sse_live_body.find("subscribe_sequenced()") < sse_live_body.find("tokio::spawn(")
    hygiene_snap = collect_size_and_hygiene_metrics()
    unwrap_cnt = hygiene_snap["non_test_unwrap_expect_calls"]
    unwrap_top = hygiene_snap["top_unwrap_expect_files"]
    record(
        "rfc0010_legacy_jsonl_consolidation_god_file_split_sse_sync_and_unwrap_hygiene",
        sse_sub_before_spawn
        and (REPO_ROOT / "crates/minicoding-store/src/legacy_jsonl.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-store/src/jsonl.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-store/src/event_store.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-store/src/snapshot_store.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-store/src/index.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-store/tests/storage_contract_jsonl.rs").exists()
        and (REPO_ROOT / "crates/minicoding-core/src/runtime/rt_checkpoint.rs").exists()
        and (REPO_ROOT / "crates/minicoding-core/src/runtime/rt_stream.rs").exists()
        and (REPO_ROOT / "crates/minicoding-core/src/runtime/rt_turn.rs").exists()
        and (REPO_ROOT / "crates/minicoding-store/src/sqlite/memory.rs").exists()
        and (REPO_ROOT / "crates/minicoding-store/src/sqlite/traits.rs").exists()
        and rt_core_loc <= 800
        and sqlite_core_loc <= 800
        and unwrap_cnt <= 10,
        f"RFC-0010: sse_live must subscribe before tokio::spawn, legacy JSONL must be consolidated into single legacy_jsonl.rs, rt.rs ({rt_core_loc} LOC) and sqlite/mod.rs ({sqlite_core_loc} LOC) must be <=800 LOC, and non-test unwrap/expect must be <=10 (found {unwrap_cnt}: {unwrap_top})",
    )

    # 105. Production Audit & Hardening: Live LlmRetrying countdown, 429 Retry-After multi-format + 4x backoff,
    # soft message-count L1 micro-compaction, EventCursor ephemeral zero-flush fast path,
    # O(1) persistent SQLite session delete, dead protocol/command.rs removal,
    # pure-Rust incremental symbol index (repo.symbol + LSP fallback), & unified live long-term memory injection
    event_core_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/event.rs"))
    cursor_rs = strip_test_module(read_text("crates/minicoding-protocol/src/cursor.rs"))
    providers_common_rs = strip_test_module(read_text("crates/minicoding-providers/src/common/mod.rs"))
    symbol_index_rs = strip_test_module(read_text("crates/minicoding-tools/src/symbol_index.rs"))
    lsp_tools_rs = strip_test_module(read_text("crates/minicoding-tools/src/lsp/tools.rs"))
    auto_contrib_rs = strip_test_module(read_text("crates/minicoding-store/src/memory/auto_contributor.rs"))
    record(
        "production_hardening_retry_countdown_symbol_index_micro_compact_and_unified_memory",
        "LlmRetrying" in event_core_rs
        and "pub fn with_event_bus(" in retry_rs
        and "parse_retry_after_ms(" in providers_common_rs
        and "retryNotice" in web_app_tsx
        and "llm_retrying" in use_chat_ts
        and "pub fn allocate_ephemeral_seq(" in cursor_rs
        and "allocate_ephemeral_seq()" in session_mgr_rs
        and "pub soft_compact_messages: usize" in core_cfg
        and '"soft_compact_messages"' in config_schema_json
        and "last_micro_compact_msg_count" in ctx_mgr
        and "pub fn delete_session_returning_deleted_sync(" in sqlite_mod_rs
        and "delete_persistent(" in http_rs
        and not (REPO_ROOT / "crates/minicoding-protocol/src/command.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-core/src/runtime/checkpoint_ops.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-core/src/runtime/llm_stream.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-store/src/sqlite/sessions.rs").exists()
        and "pub(crate) async fn execute_symbol_action(" in symbol_index_rs
        and "builtin_symbol_index_fallback" in lsp_tools_rs
        and not (REPO_ROOT / "crates/minicoding-store/src/memory/long_term.rs").exists()
        and "LEGACY_LONG_TERM_FILE" in auto_mem_rs
        and "load_long_term_content_sync" not in provider_setup_rs,
        "Must wire live LlmRetrying countdown (backend+Web), parse_retry_after_ms, EventCursor::allocate_ephemeral_seq, soft_compact_messages L1 micro-compaction, O(1) delete_persistent, remove dead command.rs & unmounted split files, provide repo.symbol + LSP fallback, and consolidate memory into single-source SQLite AutoMemory",
    )

    # 106. Context Engineering Excellence: Incremental delta structured compaction (anti-Context-Collapse),
    # priority-top cacheable ProjectRules (slot 3), Path-Scoped Rules (.minicoding/rules/*.md with paths/globs),
    # EventCursor evicted_through accurate boundary, CLI LlmRetrying notice, & symbol_index idents pruning
    prompt_trait_rs = strip_test_module(read_text("crates/minicoding-core/src/prompt/trait_def.rs"))
    proj_rules_contrib = strip_test_module(
        read_text("crates/minicoding-core/src/prompt/contributors/project_rules.rs")
    )
    scoped_rules_rs = strip_test_module(
        read_text("crates/minicoding-core/src/prompt/contributors/scoped_rules.rs")
    )
    prompt_ctx_rs = strip_test_module(read_text("crates/minicoding-core/src/prompt/context.rs"))
    record(
        "incremental_compaction_priority_project_rules_scoped_rules_and_cursor_eviction",
        "fn split_previous_checkpoint" in fallback_rs
        and "heuristic_summary_incremental(" in fallback_rs
        and "<previous_checkpoint>" in fallback_rs
        and "parse_summary_generation(" in summarize_rs
        and "ProjectRules = 3" in prompt_trait_rs
        and "fn cacheable(&self) -> bool {\n        true" in proj_rules_contrib
        and "pub struct ScopedRulesContributor" in scoped_rules_rs
        and "pub fn glob_matches(" in scoped_rules_rs
        and "pub active_files: Vec<String>" in prompt_ctx_rs
        and "active_files_scan" in ctx_mgr
        and "ScopedRulesContributor" in provider_setup_rs
        and "evicted_through: u64" in cursor_rs
        and "Event::LlmRetrying" in cli_repl
        and "Event::LlmRetrying" in cli_main
        and "idents: Arc<HashSet<String>>" in symbol_index_rs,
        "Must implement incremental delta compaction (split_previous_checkpoint + generation counter), promote cacheable ProjectRules to slot 3, wire ScopedRulesContributor (.minicoding/rules/*.md paths/globs + active_files), track EventCursor::evicted_through, print LlmRetrying in CLI, and prune symbol_index references via cached idents",
    )

    # 107. Flagship Consolidation & Hygiene Closure:
    # zero non-test unwrap/expect, unified `minicoding serve` (no duplicate bin/server.rs),
    # `minicoding models list|sync` (models.dev), ACP v1 standard methods (`session/new|load|prompt|cancel|set_mode`),
    # dead weight.rs/clip.rs/user_rules.rs removed, SessionSummarizerImpl delegating to core fallback,
    # shell/run.rs single redaction source, 3-tier Web permission modes + Full Access switch,
    # ScopedRules `.agents/rules` + priority, parallel symbol_index, cargo-binstall & god-file reduction
    acp_rs = strip_test_module(read_text("crates/minicoding-app/src/server/acp.rs")) + "\n" + strip_test_module(read_text("crates/minicoding-app/src/server/acp_handlers.rs"))
    models_cmd_rs = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/models.rs"))
    catalog_sync_rs = strip_test_module(read_text("crates/minicoding-providers/src/catalog_sync.rs"))
    dist_ws_toml = read_text("dist-workspace.toml")
    prod_god_count = hygiene_snap["prod_god_files_gt_1000_loc"]
    prod_god_list = hygiene_snap["prod_god_files_list"]
    record(
        "flagship_consolidation_acp_v1_models_sync_zero_unwrap_and_god_file_reduction",
        unwrap_cnt == 0
        and prod_god_count == 0
        and not (REPO_ROOT / "crates/minicoding-app/src/bin/server.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-core/src/context/engine/weight.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-core/src/context/engine/compress/clip.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-core/src/prompt/contributors/user_rules.rs").exists()
        and "fn redact_secrets(" not in shell_run
        and not (REPO_ROOT / "crates/minicoding-store/src/memory/session_sum.rs").exists()
        and "summarize_with_fallback_focus(" in rt_rs
        and '"session/new"' in acp_rs
        and '"session/prompt"' in acp_rs
        and '"session/set_mode"' in acp_rs
        and "pub struct ModelsCommand" in models_cmd_rs
        and "parse_models_dev_payload(" in catalog_sync_rs
        and "[package.metadata.binstall]" in app_cargo_txt
        and '"homebrew"' in dist_ws_toml
        and '".agents/rules"' in scoped_rules_rs
        and "build_parallel()" in symbol_index_rs
        and "FULL_ACCESS_MODE_OPTION" in web_ui_ts,
        f"Must achieve 0 non-test unwrap/expect (found {unwrap_cnt}), 0 production files >1000 LOC (found {prod_god_count}: {prod_god_list}), remove duplicate bin/server.rs & dead weight/clip/user_rules/shell redact_secrets/session_sum, invoke summarize_with_fallback_focus directly in Runtime, support ACP v1, add `minicoding models sync`, configure binstall+homebrew, support `.agents/rules` + parallel symbol_index, and ship 3-tier Web permission modes",
    )

    # 108. RFC-0011 Audit & Flagship Hardening Closure:
    # `.agents/` C-23 harness protection, ACP v1 NDJSON dual-frame + `locations` + bidirectional permission/elicitation,
    # parallel lock-free symbol_index + mtime-cached models.json, OnHookError abort alias & fail schema,
    # slimmed ContextConfig & SQLite-only StorageBackend, AcceptEdits folded into Auto alias,
    # Subagent monotonic sandbox clamping + max_cost_usd + controlled shared_state, and 0 >1000 LOC files workspace-wide
    acp_wire_rs = strip_test_module(read_text("crates/minicoding-app/src/server/acp_wire.rs"))
    subagent_model_rs = strip_test_module(read_text("crates/minicoding-core/src/model/subagent.rs"))
    subagent_sdk_rs = strip_test_module(read_text("crates/minicoding-app/src/sdk/subagent.rs"))
    catalog_rs = strip_test_module(read_text("crates/minicoding-core/src/provider/catalog.rs"))
    policy_trait_rs = strip_test_module(read_text("crates/minicoding-core/src/policy/trait.rs"))
    all_god_count = hygiene_snap["god_files_gt_1000_loc"]
    record(
        "rfc0011_agents_c23_acp_ndjson_bidirectional_subagent_clamping_and_zero_god_files",
        all_god_count == 0
        and '".agents"' in patch_rules_rs
        and "fn read_ndjson_message" in acp_wire_rs
        and "ContentLength" not in acp_wire_rs
        and "session/request_permission" in acp_wire_rs
        and "elicitation/create" in acp_wire_rs
        and "extract_acp_locations(" in acp_wire_rs
        and "BatchFlusher" in symbol_index_rs
        and "stat_models_json(" in catalog_rs
        and '#[serde(alias = "abort")]' in hooks_trait_rs
        and '#[serde(alias = "accept_edits")]' in policy_trait_rs
        and "AcceptEdits," not in policy_trait_rs
        and "pub struct FmtOnWrite" not in hooks_builtin_rs
        and "pub fn clamp_sandbox_policy(" in subagent_model_rs
        and "clamp_sandbox_policy(" in subagent_sdk_rs
        and "read_shared_state_snapshot(" in subagent_sdk_rs
        and "append_shared_state_entry(" in subagent_sdk_rs
        and "pub user_rules:" not in prompt_ctx_rs
        and not (REPO_ROOT / "crates/minicoding-core/src/context/engine/compress/predictive.rs").exists(),
        f"RFC-0011 closure failed: god_files_gt_1000_loc={all_god_count} (expected 0), must protect .agents/ under C-23, ship ACP v1 NDJSON + bidirectional permission/elicitation + locations, lock-free symbol_index, mtime catalog cache, slimmed hooks/config/storage/AcceptEdits, and Subagent sandbox clamping + shared state",
    )

    # 109. Post-RFC-0011 Consolidation & Precision Hardening:
    # quote/token-bounded redact.rs (JSON-safe + spaced TOML secrets + Rust `::` skip),
    # unified default memory.write pool (optional `target`, C-27 check on None|auto),
    # `exec --skill` folding standalone `recipe`, single ContextManagerImpl + core CharCountTokenizer
    # (SimpleContextManager removed), direct Runtime::summarize_session (SessionSummarizer removed),
    # and isolated `#[ignore]` ts-rs export with zero duplicate `crates/*/bindings` dirs
    redact_rs = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/redact.rs"))
    memory_write_rs = strip_test_module(read_text("crates/minicoding-tools/src/memory/write.rs"))
    policy_builtin_rs = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/builtin.rs"))
    provider_trait_rs = strip_test_module(read_text("crates/minicoding-core/src/provider/trait.rs"))
    memory_trait_rs = strip_test_module(read_text("crates/minicoding-core/src/memory/trait.rs"))
    core_lib_rs = read_text("crates/minicoding-core/src/lib.rs")
    proto_lib_rs = read_text("crates/minicoding-protocol/src/lib.rs")
    http_full_rs = read_text("crates/minicoding-app/src/server/http.rs")
    web_pkg_json = read_text("crates/minicoding-web/package.json")
    no_auto_ts_export = all(
        "ts(export," not in p.read_text(encoding="utf-8", errors="replace")
        for p in (REPO_ROOT / "crates").rglob("*.rs")
    )
    record(
        "post_rfc0011_redact_precision_unified_memory_exec_skill_single_context_and_ts_export_isolation",
        'starts_with("::")' in redact_rs
        and "if let q @ (b'\"' | b'\\'')" in redact_rs
        and "SHARED_STATE_LOCK" in subagent_sdk_rs
        and '"mode": "form"' in acp_wire_rs
        and "list_sessions_async()" in acp_rs
        and "search_symbols_in_indexed(" in symbol_index_rs
        and "#[default]" in memory_write_rs
        and 'None | Some("auto")' in policy_builtin_rs
        and not (REPO_ROOT / "crates/minicoding-app/src/cli/commands/recipe.rs").exists()
        and '#[command(name = "recipe")]' not in cli_main
        and not (REPO_ROOT / "crates/minicoding-core/src/context/engine/simple.rs").exists()
        and "pub struct CharCountTokenizer;" in provider_trait_rs
        and not (REPO_ROOT / "crates/minicoding-store/src/memory/session_sum.rs").exists()
        and "pub trait SessionSummarizer" not in memory_trait_rs
        and no_auto_ts_export
        and "fn export_ts_bindings()" in core_lib_rs
        and "fn export_ts_bindings()" in proto_lib_rs
        and "fn export_ts_bindings()" in http_full_rs
        and "export_ts_bindings -- --ignored" in web_pkg_json
        and not (REPO_ROOT / "crates/minicoding-core/bindings").exists()
        and not (REPO_ROOT / "crates/minicoding-protocol/bindings").exists()
        and not (REPO_ROOT / "crates/minicoding-app/bindings").exists(),
        "Post-RFC-0011 consolidation must enforce precise JSON/TOML redaction, synchronized async subagent shared_state, ACP v1 explicit elicitation mode + async session/list, single-walk symbol_index, unified memory.write default pool, exec --skill replacing recipe, single ContextManagerImpl + CharCountTokenizer, direct Runtime::summarize_session without SessionSummarizer, and isolated #[ignore] ts-rs exports with zero duplicate crates/*/bindings dirs",
    )

    # 110. Verification-First Hardening & Final Architecture Deduplication:
    # Read-only bucket PostToolUse/PostToolUseFailure (closing ScanMcpInjection bypass for read-only MCP),
    # no double PostToolUse on tool failure, Stop/UserPromptSubmit/SubagentStop lifecycle hooks wired,
    # ACP v1 session/load history replay, unified supports_vision across all 4 providers (incl. Ollama images),
    # non-blocking spawn_blocking permission diff preview, worktree_tests split,
    # progress.update folded into task.*, FileChangeJournal removed (Shadow Git sole undo/diff),
    # LongTermMemory consolidated into SQLite AutoMemory, --as-mcp-server removed,
    # dead core/provider/router.rs removed, and 45-turn compaction + Python/JS eval tasks added
    dispatch_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/dispatch.rs"))
    rt_turn_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/rt_turn.rs"))
    responses_rs = strip_test_module(read_text("crates/minicoding-providers/src/openai_responses.rs"))
    comp_eval_rs = read_text("crates/minicoding-core/tests/compression_eval.rs")
    mock_srv_py = read_text("eval/mock_server.py")
    record(
        "verification_first_bugfixes_single_undo_single_memory_task_progress_and_multilang_eval",
        "HookEvent::PostToolUse" in dispatch_rs
        and "HookEvent::PostToolUseFailure" in dispatch_rs
        and "tool_failed_term" in perm_exec_rs
        and "HookEvent::SubagentStop" in perm_exec_rs
        and "HookEvent::Stop" in rt_turn_rs
        and "HookEvent::UserPromptSubmit" in rt_turn_rs
        and '"user_message_chunk"' in acp_rs
        and "with_supports_vision(" in openai_rs
        and "with_supports_vision(" in responses_rs
        and "spawn_blocking(move || {" in perm_rs
        and (REPO_ROOT / "crates/minicoding-tools/src/worktree_tests.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-core/src/provider/router.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-core/src/tool/progress.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-core/src/journal/journal_impl.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-store/src/memory/long_term.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-tools/src/mcp/server").exists()
        and "long_horizon_45_turn_incremental_compaction_retains_early_constraints" in comp_eval_rs
        and (REPO_ROOT / "eval/tasks/L4_py_bugfix/fixtures/limiter.py").exists()
        and (REPO_ROOT / "eval/tasks/L4_ts_bugfix/fixtures/config_merge.mjs").exists()
        and '"L4-012"' in mock_srv_py
        and '"L4-013"' in mock_srv_py,
        "Must enforce read-only PostToolUse (ScanMcpInjection), no double PostToolUse on failure, Stop/UserPromptSubmit/SubagentStop hooks, ACP session/load replay, supports_vision across all 4 providers, async permission diff preview, worktree_tests split, single Shadow Git undo, single SQLite AutoMemory, task.* progress sync, no --as-mcp-server, and 45-turn compaction + Python/JS eval tasks",
    )

    # 111. Deep Audit & Index-First Harness Hardening:
    # shell.run nonzero exit sets is_error=true + run_verification_gate dual check,
    # Auto Mode blocks outside paths & config-override flags + matches_pre_approved blocks dynamic expansion,
    # fs.read streaming large-file segment reader, fs.grep trailing context with head_limit,
    # ShadowGitCheckpointStore async ensure_session_loaded + ConversationOnly redo alignment + unified Runtime rewind audit,
    # Index-First AutoMemoryContributor (topic index + memory.read on-demand) + single-corpus MemoryRetrieval + zero auto.md dual-write,
    # cross-language ablation verify_command_for_workspace, and symbol_index_extract split
    rt_stream_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/rt_stream.rs"))
    rt_checkpoint_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/rt_checkpoint.rs"))
    shell_analyzer_rs = (
        strip_test_module(read_text("crates/minicoding-core/src/policy/engine/shell_ast/analyzer.rs"))
        + "\n"
        + strip_test_module(read_text("crates/minicoding-core/src/policy/engine/shell_ast/analyzer_allow.rs"))
    )
    fs_read_rs = strip_test_module(read_text("crates/minicoding-tools/src/fs/read.rs"))
    memory_read_rs = strip_test_module(read_text("crates/minicoding-tools/src/memory/read.rs"))
    record(
        "deep_audit_verify_gate_auto_mode_index_first_memory_and_cross_lang_ablation",
        "let is_error = exit_code != Some(0);" in shell_run
        and "ToolResult::err_text(result_text)" in shell_run
        and 'trimmed.starts_with("[exit code:")' in rt_stream_rs
        and "has_unsafe_auto_arg" in shell_analyzer_rs
        and "w.has_dynamic_expansion" in shell_analyzer_rs
        and "async fn read_large_file_segment(" in fs_read_rs
        and "async fn ensure_session_loaded(" in checkpoint_rs
        and "pub fn remove_session_index_default(" in checkpoint_rs
        and "RewindMode::ConversationOnly" in checkpoint_rs
        and "AuditKind::FileUndone" in rt_checkpoint_rs
        and "pub async fn load_index(" in auto_mem_rs
        and "fn write_private_async(" not in auto_mem_rs
        and "memory.load_index()" in auto_contrib_rs
        and "pub struct MemoryRead" in memory_read_rs
        and "pub fn from_markdown(corpus_md: &str)" in retrieval_rs
        and "pub fn from_sqlite_and_markdown(\n        store: std::sync::Arc<crate::SqliteStore>,\n        corpus_md: &str," in retrieval_rs
        and "def verify_command_for_workspace(" in eval_ablation_py
        and (REPO_ROOT / "crates/minicoding-tools/src/symbol_index_extract.rs").exists()
        and (REPO_ROOT / "crates/minicoding-store/src/checkpoint_tests.rs").exists(),
        "Deep audit invariant failed: must set shell.run is_error on nonzero exit + dual verify gate check, harden Auto Mode & matches_pre_approved, stream large fs.read segments, load Shadow Git checkpoints off async worker with ConversationOnly redo & Runtime audit, use Index-First AutoMemoryContributor + memory.read + single-corpus MemoryRetrieval without auto.md dual-write, auto-match cross-language verify in ablation.py, and keep symbol_index_extract/checkpoint_tests split",
    )

    # 112. Second-Pass Deep Security, Concurrency & Hygiene Audit:
    # C-quoted patch L0 blacklist + git.apply concurrent stdin/capped pipes/cancel,
    # catalog_sync per-hop redirect SSRF validation & zero full-DOM clone,
    # atomic_write failure tmp cleanup + fs.delete symlink-safe unlink,
    # bwrap RO overlay for .minicoding/.agents, HTTP SSE GET-only + percent-decoded token auth,
    # AutoMemoryContributor index fallback on empty BM25 hits, and analyzer_allow.rs split
    tools_util_rs = strip_test_module(read_text("crates/minicoding-tools/src/util.rs"))
    fs_delete_rs = strip_test_module(read_text("crates/minicoding-tools/src/fs/delete.rs"))
    record(
        "second_pass_patch_ssrf_deadlock_atomic_write_bwrap_c23_sse_token_and_analyzer_split",
        "fn patch_has_quoted_or_escaped_target(" in patch_rules_rs
        and '"deleted file mode 120000"' in patch_rules_rs
        and "async fn read_pipe_capped" in git_apply
        and "canceller.cancelled()" in git_apply
        and "Policy::custom(" in catalog_sync_rs
        and "root.clone()" not in catalog_sync_rs
        and "tokio::fs::remove_file(&tmp).await" in tools_util_rs
        and "symlink_metadata(&raw_candidate)" in fs_delete_rs
        and '".minicoding"' in bwrap_rs
        and '".agents"' in bwrap_rs
        and '"--ro-bind"' in bwrap_rs
        and "fn percent_decode_query_value(" in http_guard_rs
        and "req.method() != axum::http::Method::GET" in http_guard_rs
        and "no BM25 hits" in auto_contrib_rs
        and (REPO_ROOT / "crates/minicoding-core/src/policy/engine/shell_ast/analyzer_allow.rs").exists(),
        "Second-pass audit invariant failed: must block C-quoted/symlink patches at L0, prevent git.apply pipe deadlock with capped reads & cancellation, validate redirects & avoid DOM clone in catalog_sync, clean up failed atomic_write temps, avoid symlink-deref deletion in fs.delete, overlay .minicoding/.agents RO in bwrap, restrict SSE query token to GET with percent-decoding, fall back to topic index on empty BM25 hits, and split analyzer_allow.rs",
    )

    # 113. Hot-Path SQLite Purity (`minicoding session migrate`), Single-Line OOM Guard,
    # Async AutoMemory/FTS5 Atomicity, Git Symlink/Bounded-Diff Hardening & ACP v1 Multimodal Closure:
    # - Remove FileAuditSink (audit.rs), SessionLock (lock.rs) & all hot-path legacy JSONL fallbacks;
    #   consolidate migration strictly under `minicoding session migrate`;
    # - Bound single-line reads in fs.read (`read_line_capped`), cancel fs.grep/fs.glob loops,
    #   move AutoMemory stat/eviction off async workers, atomically clear memory_docs/memory_fts;
    # - Enforce symlink-escape & 4 MiB patch cap in git.apply, bounded pipe + cancel in git.diff,
    #   complete IMDSv2 IPv6/0.0.0.0 SSRF guard in catalog_sync;
    # - Parse ACP v1 image & embedded resource blocks (`into_user_input`) and reply on all non-IO/Shutdown errors.
    fs_grep_rs = strip_test_module(read_text("crates/minicoding-tools/src/fs/grep.rs"))
    fs_glob_rs = strip_test_module(read_text("crates/minicoding-tools/src/fs/glob.rs"))
    acp_wire_rs = strip_test_module(read_text("crates/minicoding-app/src/server/acp_wire.rs"))
    session_restore_rs = strip_test_module(read_text("crates/minicoding-app/src/server/session_restore.rs"))
    record(
        "hotpath_sqlite_only_session_migrate_acp_multimodal_and_git_hardening",
        not (REPO_ROOT / "crates/minicoding-store/src/audit.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-store/src/lock.rs").exists()
        and "BackendKind" not in bundle_rs
        and "impl Storage for LegacyJsonlReader" not in legacy_jsonl_rs
        and "legacy_jsonl" not in session_restore_rs
        and "SessionAction::Migrate" in session_cmd_rs
        and "async fn read_line_capped" in fs_read_rs
        and "canceller.is_cancelled()" in fs_grep_rs
        and "canceller.is_cancelled()" in fs_glob_rs
        and "DELETE FROM memory_fts" in sqlite_mod_rs
        and "validate_patch_targets_no_symlink_escape(" in git_apply
        and "MAX_PATCH_BYTES" in git_apply
        and "read_pipe_capped(" in git_diff_rs
        and "canceller.cancelled()" in git_diff_rs
        and ("is_aws_imds_v6" in catalog_sync_rs or "is_blocked_gateway_ip(" in catalog_sync_rs)
        and "fn into_user_input(" in acp_wire_rs
        and "<embedded_context" in acp_wire_rs
        and "send_user_input_boxed(" in acp_rs
        and "AcpError::Session(_) => RpcError::internal" in acp_rs,
        "Invariant #113 failed: must remove audit.rs/lock.rs/hot-path legacy JSONL fallbacks in favor of `minicoding session migrate`, add read_line_capped/grep-glob cancel/atomic FTS5 clear, enforce git.apply symlink+cap & git.diff bounded pipe+cancel, guard IMDSv2 IPv6 in catalog_sync, and parse ACP v1 image/resource blocks with full error replies",
    )

    # 114. Fourth-Pass Deep Audit: Review Sensor Git RCE & C-05 Escape, macOS Seatbelt C-23 Protection,
    # NDJSON O(N) Incremental Scan + Sticky Overflow Latch, Credential TTL Refresh on None,
    # Lock-Free Concurrent MCP Shutdown, LSP Cold-Race Child Cleanup, & Web PermissionDialog D Shortcut
    macos_sb_rs = strip_test_module(read_text("crates/minicoding-sandbox/src/macos.rs"))
    cred_rs = strip_test_module(read_text("crates/minicoding-providers/src/common/credential.rs"))
    rmcp_rs = strip_test_module(read_text("crates/minicoding-tools/src/mcp/client/rmcp.rs"))
    record(
        "fourth_pass_review_rce_macos_c23_ndjson_cred_mcp_lsp_and_web_d_shortcut",
        "core.fsmonitor=false" in review_rs
        and "--no-ext-diff" in review_rs
        and "&lt;/git_diff&gt;" in review_rs
        and review_rs.count("LspClientManager::shutdown_guard()") == 1
        and "for harness_dir in [" in macos_sb_rs
        and '".minicoding"' in macos_sb_rs
        and '".agents"' in macos_sb_rs
        and "c.fetched_at = Instant::now();" in cred_rs
        and "futures::future::join_all(futs).await" in rmcp_rs
        and "unused.kill_sync();" in lsp_mgr_rs
        and 'key === "d" && choices.some((c) => c.value === "deny_always")' in web_perm_tsx,
        "Invariant #114 failed: review.rs must disable git hooks/ext-diff, escape </git_diff> & bind single shutdown_guard; macos.rs must deny writes to .minicoding/.agents; credential.rs must refresh TTL on None; rmcp.rs must drop lock & join_all shutdown; lsp/manager.rs must kill_sync raced spawns; PermissionDialog.tsx must handle D shortcut for deny_always",
    )

    # 115. Fifth-Pass Pure ACP v1 NDJSON, Dead Code Removal & High-LOC File Decomposition:
    # - Remove unused TransactionEffects from minicoding-store;
    # - Enforce fail-closed error propagation for required=true MCP servers in mcp_setup.rs;
    # - Retire legacy Content-Length & newConversation/resolvePermission dual-track in ACP (pure ACP v1 NDJSON);
    # - Decompose 6 approaching-1000-LOC files (acp_handlers.rs, http_guard.rs, config_schema.rs,
    #   mcp/client/security.rs, manager_helpers.rs, builtin_shell_adv_tests.rs, session_restore.rs).
    mcp_setup_rs = strip_test_module(read_text("crates/minicoding-app/src/sdk/mcp_setup.rs"))
    store_lib_rs = strip_test_module(read_text("crates/minicoding-store/src/lib.rs"))
    record(
        "fifth_pass_pure_acp_v1_ndjson_dead_code_cleanup_and_high_loc_splits",
        "TransactionEffects" not in store_lib_rs
        and "TransactionEffects" not in sqlite_mod
        and 'Err(anyhow::anyhow!("required MCP server failed to start' in mcp_setup_rs
        and "ContentLength" not in acp_wire_rs
        and '"newConversation"' not in acp_rs
        and '"resolvePermission"' not in acp_rs
        and (REPO_ROOT / "crates/minicoding-app/src/server/acp_handlers.rs").exists()
        and (REPO_ROOT / "crates/minicoding-app/src/server/http_guard.rs").exists()
        and (REPO_ROOT / "crates/minicoding-core/src/config_schema.rs").exists()
        and (REPO_ROOT / "crates/minicoding-tools/src/mcp/client/security.rs").exists()
        and (REPO_ROOT / "crates/minicoding-core/src/context/engine/manager_helpers.rs").exists()
        and (REPO_ROOT / "crates/minicoding-core/src/policy/engine/builtin_shell_adv_tests.rs").exists(),
        "Invariant #115 failed: must remove dead TransactionEffects, fail-closed required MCP startup in mcp_setup.rs, retire legacy Content-Length/newConversation/resolvePermission in ACP, and maintain all 6 high-LOC module splits",
    )

    # 116. Sixth-Pass Regression & Deep Audit Closure + ACP v1/v2 `ui.ask -> elicitation/create`:
    # - Fix NdjsonStream/SseStream EOF scan_offset reset + blank-line loop + SSE overflow buffer clear;
    # - Fix Windows AppContainer rustup settings.toml (`is_file()`) & split windows/windows_appcontainer tests;
    # - Guard Anthropic cache_control against thinking/redacted_thinking blocks;
    # - Harden worktree.rs (branch_prefix sanitization, bounded setup hook stderr, git kill_on_drop + timeout);
    # - Wire cancellation & full-pipeline timeout in web.fetch / web.search;
    # - Preserve multi-byte UTF-8 across 4 KiB chunks in shell.background & log detached Steer errors in actor.rs;
    # - Wire ACP initialize clientCapabilities negotiation & `ui.ask` -> `elicitation/create` (form/url, zero dead_code).
    sse_common_rs = strip_test_module(read_text("crates/minicoding-providers/src/common/sse.rs"))
    web_fetch_rs = strip_test_module(read_text("crates/minicoding-tools/src/web/fetch.rs"))
    web_search_rs = strip_test_module(read_text("crates/minicoding-tools/src/web/search.rs"))
    actor_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/actor.rs"))
    record(
        "sixth_pass_ndjson_appcontainer_worktree_web_cancel_utf8_and_acp_elicitation_wiring",
        "self.buffer.clear();" in sse_common_rs
        and "settings.is_file()" in win_ac_rs
        and (REPO_ROOT / "crates/minicoding-sandbox/src/windows_appcontainer_tests.rs").exists()
        and (REPO_ROOT / "crates/minicoding-sandbox/src/windows_tests.rs").exists()
        and "fn sanitize_branch_prefix(" in worktree_rs
        and "async fn run_git_with_timeout(" in worktree_rs
        and "canceller.cancelled()" in web_fetch_rs
        and "canceller.cancelled()" in web_search_rs
        and "pending_utf8" in shell_bg
        and "detached idle steer turn failed" in actor_rs
        and "pub(super) fn parse_client_capabilities(" in acp_wire_rs
        and "allow(dead_code)" not in acp_wire_rs
        and "build_acp_elicitation_request(" in acp_rs
        and "build_acp_url_elicitation_request(" in acp_rs,
        "Invariant #116 failed: must clear SSE overflow buffer, fix rustup settings.toml & split windows tests, sanitize worktree branch_prefix + timeout, wire cancel/timeout in web tools, preserve UTF-8 in shell.background, log detached steer errors, and wire ui.ask -> ACP elicitation/create with zero dead_code",
    )

    # 117. Seventh & Eighth-Pass Deep Security, Provider Streaming, Hashline & Concurrency Hardening:
    # - Extend ScanMcpInjection to web.fetch/web.search, strip zero-width Cf chars, case-insensitive </tool_output> escape;
    # - Surface in-stream JSON errors in OpenAiProvider & OllamaProvider (`lines_to_deltas_fallible`),
    #   strip namespaced model prefixes for reasoning detection & evaluate Ollama vision against active req model;
    # - Block high-impact tools & wildcard/bare fs.write allow rules in ProjectPermissions;
    # - Trim split UTF-8 tails in workspace_read & redact/escape </lsp_diagnostics> in LspDiagnosticsMiddleware;
    # - Fix Hashline trailing-newline spurious blank line, SSRF multicast/Teredo/IPv4-compat IPv6 gaps,
    #   harness.rs symlink redaction bypass & </file_attachment> escape, DeltaAccumulator empty tool_call_id synthesis,
    #   PolicyPersist in-process write mutex + symlink/size cap + slash normalization, and Desktop atomic tmp + stale cred cleanup.
    providers_common_rs = strip_test_module(read_text("crates/minicoding-providers/src/common/mod.rs"))
    openai_rs = strip_test_module(read_text("crates/minicoding-providers/src/openai.rs"))
    workspace_rs = strip_test_module(read_text("crates/minicoding-app/src/server/workspace.rs"))
    lsp_mw_rs = strip_test_module(read_text("crates/minicoding-tools/src/lsp/middleware.rs"))
    harness_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/harness.rs"))
    acc_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/accumulator.rs"))
    hashline_rs = strip_test_module(read_text("crates/minicoding-tools/src/fs/hashline.rs"))
    ssrf_rs = strip_test_module(read_text("crates/minicoding-tools/src/web/ssrf.rs"))
    persist_rs = strip_test_module(read_text("crates/minicoding-core/src/policy/persist.rs"))
    desktop_cfg_rs = strip_test_module(read_text("crates/minicoding-desktop/src/config.rs"))
    record(
        "seventh_eighth_pass_stream_errors_injection_ssrf_hashline_harness_and_persist_hardening",
        '"web.fetch"' in hooks_builtin_rs
        and '"</tool_output>"' in hooks_builtin_rs
        and "escape_closing_tag_ci(" in providers_common_rs
        and "fn parse_chunk_fallible(" in openai_rs
        and "fn is_never_project_allow_tool(" in proj_rules_rs
        and "fn trim_incomplete_utf8_tail(" in workspace_rs
        and "escape_closing_tag_ci(" in lsp_mw_rs
        and "is_sensitive_path(&resolved)" in harness_rs
        and "escape_closing_tag_ci(" in harness_rs
        and 'format!("call-{index}-' in acc_rs
        and 'strip_suffix("\\r\\n")' in hashline_rs
        and "fn is_teredo(" in ssrf_rs
        and "fn is_ipv4_compatible(" in ssrf_rs
        and "v6.is_multicast()" in ssrf_rs
        and "POLICY_WRITE_LOCK" in persist_rs
        and "fn unique_tmp_path(" in desktop_cfg_rs,
        "Invariant #117 failed: must harden ScanMcpInjection/wrap_tool_output, OpenAI/Ollama in-stream error handling, ProjectPermissions allow scoping, workspace_read UTF-8 truncation, LSP diagnostics redaction/escape, harness symlink redaction & tag escape, DeltaAccumulator call_id synthesis, Hashline trailing-newline handling, SSRF multicast/Teredo/IPv4-compat IPv6, PolicyPersist mutex, and Desktop unique tmp/cred cleanup",
    )

    # 118. Eighth & Ninth-Pass Subagent Security Inheritance, Bounded UTF-8 Readers, Prompt Boundary Escape,
    # Async Sandbox Spawn, Chronological Hard-Truncate & Multi-Session Eval Metrics:
    # - Redact & truncate malformed tool args in DeltaAccumulator;
    # - Inherit hook_registry & sandbox_fail_closed in InProcessSubagentRunner (SDK + Server);
    # - Skip failed write/edit/delete/apply calls in detect_stale_read_call_ids (mask.rs);
    # - Stream spill.read line-by-line instead of loading up to 16 MiB into heap;
    # - Aggregate all changed sessions (incl. subagent sessions) in eval/metrics.py;
    # - Escape closing boundary tags centrally in PromptPipeline::build (C-05);
    # - Use shared bounded UTF-8 reader (`read_file_bounded_utf8`) in progress.rs, scoped_rules.rs & subagent.rs;
    # - Move `driver.spawn_sandboxed` to `spawn_blocking` in shell/run.rs, wire cancellation in repo_map.rs,
    #   strip gateway namespace prefixes + `o5` in TiktokenTokenizer, and preserve pinned chronology in hard_truncate.rs.
    util_mod_rs = strip_test_module(read_text("crates/minicoding-core/src/util/mod.rs"))
    pipeline_rs = strip_test_module(read_text("crates/minicoding-core/src/prompt/pipeline.rs"))
    scoped_rules_rs = strip_test_module(read_text("crates/minicoding-core/src/prompt/contributors/scoped_rules.rs"))
    mask_rs = strip_test_module(read_text("crates/minicoding-core/src/context/engine/compress/mask.rs"))
    hard_trunc_rs = strip_test_module(read_text("crates/minicoding-core/src/context/engine/compress/hard_truncate.rs"))
    repo_map_rs = strip_test_module(read_text("crates/minicoding-tools/src/repo_map.rs"))
    tokenizer_rs = strip_test_module(read_text("crates/minicoding-providers/src/tokenizer.rs"))
    eval_metrics_py = read_text("eval/metrics.py")
    record(
        "eighth_ninth_pass_subagent_hooks_bounded_utf8_prompt_escape_streaming_spill_and_chronology",
        "args_preview" in acc_rs
        and "pub fn with_hook_registry(" in subagent_sdk_rs
        and "pub const fn with_sandbox_fail_closed(" in subagent_sdk_rs
        and "failed_call_ids" in mask_rs
        and "async fn read_spilled_page_streaming(" in spill_rs
        and "changed_sessions" in eval_metrics_py
        and "pub fn read_file_bounded_utf8(" in util_mod_rs
        and "pub fn escape_closing_tag_ci(" in util_mod_rs
        and "escape_closing_tag_ci(" in pipeline_rs
        and "read_file_bounded_utf8(" in progress_contrib_rs
        and "read_file_bounded_utf8(" in scoped_rules_rs
        and "read_file_bounded_utf8(" in subagent_sdk_rs
        and "driver_bg.spawn_sandboxed(" in shell_run
        and "canceller.cancelled()" in repo_map_rs
        and 'base.starts_with("o5")' in tokenizer_rs
        and "protected.sort_by_key(|(orig_idx, _)| *orig_idx);" in hard_trunc_rs,
        "Invariant #118 failed: must redact malformed args in accumulator, inherit hooks/sandbox_fail_closed in subagents, skip failed edits in stale-read mask, stream spill.read, aggregate multi-session eval metrics, escape prompt boundary tags in PromptPipeline, use read_file_bounded_utf8 across prompt/subagent readers, move spawn_sandboxed to spawn_blocking, cancel repo.map, strip namespace prefixes in tokenizer, and keep pinned chronology in hard_truncate",
    )

    # 119. Tenth-Pass Fail-Closed Required MCP CLI/Exec Propagation, Sandbox Wait Kill & Cap UTF-8 Trim,
    # Repo-Map Focus Priority, Compact Focus Bound, Web Session-Switch Permission Guard & Anti-Cheat Eval Runner:
    # - Propagate required=true MCP startup failure as exit code 1 in both `exec.rs` and `bin/cli.rs`;
    # - Kill sandboxed process handle on wait error & trim split UTF-8 tails at byte cap in `shell/run.rs`;
    # - Prioritize `focus_files` before `max_files` truncation in `symbol_index::snapshot_repo_map_entries`;
    # - Bound `POST /sessions/{id}/compact` `focus` length (`MAX_COMPACT_FOCUS_CHARS`) in `control_api.rs`;
    # - Guard `useChat.ts` async pending-permission snapshots against rapid session-switch race (`activeSessionIdRef`);
    # - Restore immutable dedicated test files before `run_check` in `eval/runner.py` and simplify tilde guard in `path_sandbox.rs`.
    exec_cmd_rs = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/exec.rs"))
    control_api_rs = strip_test_module(read_text("crates/minicoding-app/src/server/control_api.rs"))
    path_sandbox_rs = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/path_sandbox.rs"))
    web_use_chat_ts = read_text("crates/minicoding-web/src/hooks/useChat.ts")
    eval_runner_py = read_text("eval/runner.py")
    record(
        "tenth_pass_mcp_fail_closed_cli_shell_utf8_repomap_focus_web_race_and_eval_anticheat",
        "required server 未满足" in exec_cmd_rs
        and "required server 未满足" in cli_main
        and "fn trim_incomplete_utf8_tail(" in shell_run
        and "focus_files: &[String]" in symbol_index_rs
        and "MAX_COMPACT_FOCUS_CHARS" in control_api_rs
        and "input.trim_start().starts_with('~')" in path_sandbox_rs
        and "activeSessionIdRef" in web_use_chat_ts
        and "def _restore_immutable_fixture_tests(" in eval_runner_py,
        "Invariant #119 failed: must fail-closed on required MCP error in exec.rs/cli.rs, trim UTF-8 & kill on wait error in shell/run.rs, prioritize focus_files in symbol_index/repo_map, bound compact focus in control_api.rs, trim tilde check in path_sandbox.rs, guard session-switch pending permission race in useChat.ts, and restore immutable fixture tests in eval/runner.py",
    )

    # 120. Eleventh-Pass Dead-Code & Duplicate Elimination, Zero-Clone Compaction, Bounded Spill & Symlink Redaction:
    # - Remove dead `lines_to_deltas` in stream_runner.rs, dead `effective_context_window` in providers/common/mod.rs
    #   (replaced by `resolve_context_window_with_override` in catalog.rs + ollama.rs), and dead `policy/engine/ssrf.rs`
    #   (dropping unused `url` dependency from minicoding-core/Cargo.toml);
    # - Deduplicate `escape_closing_tag_ci` onto `minicoding_core::util::escape_closing_tag_ci` across
    #   providers/common, harness.rs, lsp/middleware.rs & review.rs;
    # - Eliminate `non_system_only` Vec<Message> clone in hard_truncate.rs via `extend_prefix_to_group_boundary_by`;
    # - Close symlink-named `.env` redaction gap & remove wasted `content.lines().collect()` in fs/read.rs;
    # - Enforce O(1) bounded single-line streaming in spill.rs (`read_or_skip_line_bounded`), drain stderr in review.rs,
    #   and unconditionally clear `redo_messages_stack` at new turn start in rt_turn.rs.
    tool_group_rs = strip_test_module(read_text("crates/minicoding-core/src/context/engine/compress/tool_group.rs"))
    core_cargo_toml = read_text("crates/minicoding-core/Cargo.toml")
    record(
        "eleventh_pass_dead_code_ssrf_url_dedup_zero_clone_spill_and_fs_read_hardening",
        "fn lines_to_deltas(" not in stream_runner_rs
        and "effective_context_window" not in providers_common_rs
        and "pub fn resolve_context_window_with_override(" in catalog_rs
        and "fn escape_closing_tag_ci(" not in providers_common_rs
        and "fn escape_closing_tag_ci(" not in harness_rs
        and "escape_closing_tag_ci(" in review_rs
        and "fn extend_prefix_to_group_boundary_by" in tool_group_rs
        and "non_system_only" not in hard_trunc_rs
        and not (REPO_ROOT / "crates/minicoding-core/src/policy/engine/ssrf.rs").exists()
        and "\nurl = " not in core_cargo_toml
        and "is_sensitive_path(camino::Utf8Path::new(&args.path))" in fs_read_rs
        and "content.lines().collect()" not in fs_read_rs
        and "async fn read_or_skip_line_bounded" in spill_rs
        and (
            "const STDERR_CAP: usize = 32 * 1024;" in review_rs
            or "read_std_pipe_capped(stderr_pipe, 32 * 1024)" in review_rs
        )
        and "self.redo_messages_stack" in rt_turn_rs,
        "Invariant #120 failed: must remove dead lines_to_deltas, effective_context_window & policy/engine/ssrf.rs (+ unused url dep in core), deduplicate escape_closing_tag_ci across core/providers/tools/review, use zero-clone extend_prefix_to_group_boundary_by, fix fs.read symlink redaction & lines Vec alloc, bound single-line streaming in spill.rs, drain review stderr, and clear redo_messages_stack on every new turn",
    )

    # 121. Twelfth-Pass Sensitive Hashline Guard, Zero-Copy Symbol Index, LSP Notify,
    # Windows Shell AST Normalization, SQLite Memory Lock-Order & Checkpoint Symlink Ancestor Guard:
    # - Guard redacted sensitive files from Hashline checksum deadlock in fs/{mod,read,edit,multiedit}.rs;
    # - Use Arc<[SymbolEntry]> & Arc<HashSet<String>> zero-copy snapshots in symbol_index.rs & repo_map.rs;
    # - Enable LSP Notify waiter before sync_document & cap doc size (`MAX_LSP_SYNC_DOC_BYTES`) in lsp/manager.rs;
    # - Enforce symlink + size caps on models.json (`MAX_MODELS_JSON_BYTES`) & checkpoint index (`MAX_CHECKPOINT_INDEX_BYTES`),
    #   clear checkpoint redo_stack on deduplicated turns, and guard orphan file deletion against symlink ancestors;
    # - Normalize Windows paths & `.exe`/`.cmd`/`.bat`/`.com` suffixes + `cmd /c` unpacking in shell_ast/analyzer.rs;
    # - Enforce consistent `conn -> memory_corpus_hash` lock order in sqlite/memory.rs (`replace_memory_corpus_on_conn`)
    #   and check cancellation inside fs.grep inner line loops.
    fs_mod_rs = strip_test_module(read_text("crates/minicoding-tools/src/fs/mod.rs"))
    fs_edit_rs = strip_test_module(read_text("crates/minicoding-tools/src/fs/edit.rs"))
    fs_multiedit_rs = strip_test_module(read_text("crates/minicoding-tools/src/fs/multiedit.rs"))
    checkpoint_rs = strip_test_module(read_text("crates/minicoding-store/src/checkpoint.rs"))
    sqlite_mem_rs = strip_test_module(read_text("crates/minicoding-store/src/sqlite/memory.rs"))
    record(
        "twelfth_pass_sensitive_hashline_guard_zero_copy_symbol_index_lsp_notify_and_checkpoint_sync",
        "pub(crate) fn sensitive_redacted_hashline_guard(" in fs_mod_rs
        and "sensitive_redacted_hashline_guard(" in fs_edit_rs
        and "sensitive_redacted_hashline_guard(" in fs_multiedit_rs
        and "# note: sensitive values redacted" in fs_read_rs
        and "symbols: Arc<[SymbolEntry]>" in symbol_index_rs
        and "idents: Arc<HashSet<String>>" in symbol_index_rs
        and "notified.as_mut().enable();" in lsp_mgr_rs
        and "MAX_LSP_SYNC_DOC_BYTES" in lsp_mgr_rs
        and "MAX_MODELS_JSON_BYTES" in catalog_rs
        and "MAX_CHECKPOINT_INDEX_BYTES" in checkpoint_rs
        and "fn has_symlink_ancestor(" in checkpoint_rs
        and "fn normalize_verb_base(" in shell_analyzer_rs
        and 'verb_base == "cmd"' in shell_analyzer_rs
        and "fn replace_memory_corpus_on_conn(" in sqlite_mem_rs
        and "i.trailing_zeros() >= 8 && canceller.is_cancelled()" in fs_grep_rs,
        "Invariant #121 failed: must guard redacted sensitive Hashline edits, use Arc zero-copy snapshots in symbol_index/repo_map, enable LSP Notify waiter + cap sync_document, bound models.json/checkpoint reads + check symlink ancestors, normalize Windows exe/path + cmd /c in shell_ast/analyzer.rs, hold conn lock across memory_corpus_hash update in sqlite/memory.rs, and check cancellation inside fs.grep line loops",
    )

    # 122. Thirteenth-Pass Sandbox Parity (Bubblewrap Credential Masking + macOS Inline Seatbelt),
    # Skill Directory Symlink Rejection & PolicyPersist Normalized Specificity/Mutate Guard:
    # - Mask host credential dirs/files (`--tmpfs` / `--ro-bind /dev/null`) in `bwrap.rs` via `credential_dir_deny_paths()`
    #   (extending `hardening.rs` with `.kube`, `.netrc`, `_netrc`, `.minicoding/credentials`);
    # - Switch macOS `apply_seatbelt` to in-memory `SANDBOX_INLINE_PROFILE` (zero `.sb` tempfile leak on EPERM);
    # - Reject symlink `.minicoding`/`skills/<name>` directories in `DiskSkillStore` (`is_non_symlink_skill_root`);
    # - Normalize lexical paths & score normalized length in `PolicyPersist::decision_for_path`, and guard `mutate` against symlinks/oversized files.
    hardening_rs = strip_test_module(read_text("crates/minicoding-sandbox/src/hardening.rs"))
    record(
        "thirteenth_pass_bwrap_cred_mask_macos_inline_seatbelt_skill_symlink_dir_and_persist_norm",
        "credential_dir_deny_paths()" in bwrap_rs
        and 'OsString::from("/dev/null")' in bwrap_rs
        and 'home.join(".kube")' in hardening_rs
        and 'home.join(".minicoding/credentials")' in hardening_rs
        and "const SANDBOX_INLINE_PROFILE: u64 = 0;" in macos_sb_rs
        and "SANDBOX_NAMED_EXTERNAL" not in macos_sb_rs
        and "fn is_non_symlink_skill_root(" in skills_store_rs
        and "normalize_lexical_rel_path(" in persist_rs
        and "matched.then_some(norm_pref.len())" in persist_rs
        and "refusing to mutate symlink or non-regular policy.toml" in persist_rs,
        "Invariant #122 failed: must mask host credentials in bwrap.rs via credential_dir_deny_paths, use inline SANDBOX_INLINE_PROFILE in macos.rs without tempfile leaks, reject symlink skill roots/dirs in skills/mod.rs, and normalize path specificity + guard mutate symlinks in persist.rs",
    )

    # 123. Fourteenth-Pass PermissionMode Escalation Audit, Skill Cache Invalidation & Init Symlink Guard:
    # - Record every `PermissionModeChanged` transition (`plan.exit` / `set_mode`) into `AuditSink` (`plan_handle.rs`);
    # - Validate cached skill root existence & per-skill `SKILL.md` mtime in `DiskSkillStore::list_skills`;
    # - Guard `minicoding init` (`write_init_files`) against symlink writes on config, permissions.toml & AGENTS.md.
    plan_handle_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/plan_handle.rs"))
    record(
        "fourteenth_pass_permission_mode_audit_skill_cache_invalidation_and_init_symlink_guard",
        "pub(super) audit: Arc<dyn AuditSink>" in plan_handle_rs
        and 'tool: Some("permission_mode".to_string())' in plan_handle_rs
        and "let files_unchanged = cached.iter().all(" in skills_store_rs
        and "fn ensure_not_symlink(" in init_rs
        and "ensure_not_symlink(perm_path.as_std_path())" in init_rs,
        "Invariant #123 failed: plan_handle.rs must audit PermissionModeChanged to AuditSink, DiskSkillStore::list_skills must validate per-skill SKILL.md mtime & root deletion, and init.rs must refuse symlink writes via ensure_not_symlink",
    )

    # 124. Fifteenth-Pass Windows AppContainer git.apply Stdin, Credential Singleflight,
    # fs.list Truncation Notice, Strict Host Header Validation, Skill Boundary Escape & CLI Cred Atomic 0600:
    # - Add `pipe_stdin` & `SandboxedProcess::stdin` and wire `git.apply` to `driver.spawn_sandboxed` for Win10/11 AppContainer parity;
    # - Add `refresh_lock` singleflight double-check in `CredentialResolver::resolve` to prevent keyring thundering herd;
    # - Surface `hit_cap` truncation notice & `metadata.truncated` in `fs.list`;
    # - Replace loose `strip_host_port` with strict `parse_host_header` in `http_guard.rs` (blocking `localhost:8080@evil.com` & `[::1]evil`);
    # - Escape `</skill_output>` & offload `skill.list`/`skill.read` to `spawn_blocking` in `tools/skills/mod.rs`;
    # - Use atomic `0600` unique temp files (`write_private`) + stale plaintext removal on keyring store in `cli/cred.rs`
    #   and symlink/16 KiB caps in `sdk/cred.rs`.
    sandbox_trait_rs = strip_test_module(read_text("crates/minicoding-core/src/sandbox/trait.rs"))
    fs_list_rs = strip_test_module(read_text("crates/minicoding-tools/src/fs/list.rs"))
    cli_cred_rs = strip_test_module(read_text("crates/minicoding-app/src/cli/cred.rs"))
    sdk_cred_rs = strip_test_module(read_text("crates/minicoding-app/src/sdk/cred.rs"))
    record(
        "fifteenth_pass_appcontainer_git_apply_cred_singleflight_host_parser_skill_escape_and_cli_cred",
        "pub pipe_stdin: bool" in sandbox_trait_rs
        and "pub stdin: Option<std::fs::File>" in sandbox_trait_rs
        and "if spec.pipe_stdin" in win_ac_rs
        and "async fn apply_patch_in_sandboxed_process(" in git_apply
        and "refresh_lock: Mutex<()>" in cred_rs
        and "directory listing truncated:" in fs_list_rs
        and "pub(super) fn parse_host_header(" in http_guard_rs
        and "escape_closing_tag_ci(" in skill_tool_txt
        and "spawn_blocking(move || store.get_skill(" in skill_tool_txt
        and "minicoding_core::util::write_private(" in cli_cred_rs
        and "MAX_CRED_FILE_BYTES" in sdk_cred_rs,
        "Invariant #124 failed: must add pipe_stdin/stdin to SandboxedProcess & wire git.apply to spawn_sandboxed, add CredentialResolver refresh_lock singleflight, report fs.list early truncation, strictly parse Host headers in http_guard.rs, escape </skill_output> & offload skill I/O to spawn_blocking, and harden cli/cred.rs & sdk/cred.rs with atomic 0600 writes and symlink/size checks",
    )

    # 125. Sixteenth-Pass Layered Failure Attribution, Unified `repo.map` Tool,
    # ACP 1.0 Locations Compliance, MCP SSRF/ReadOnly Inflight & fs.list Truncation Order:
    # - Add lightweight layered denial attribution prefixes (`[policy:L0]`, `[project_rules]`,
    #   `[policy:persist]`, `[hook:<name>]`, `[user_denied]`, `[sandbox:<platform>]`) via `DispatchResult::source_hook`
    #   and `tag_denial_source`;
    # - Unify `repo.symbol` into `repo.map` (`action: map|search|definition|references|outline`, default `map`),
    #   removing duplicate `RepoSymbolTool` registration;
    # - Comply with ACP 1.0 `locations` (absolute path resolution against session workdir + 1-based `offset + 1`);
    # - Harden MCP HTTP SSRF against IPv6 tunneling (NAT64/6to4/IPv4-compat/Teredo) & multicast + `MINICODING_*`/`DATABASE_URL`
    #   env expansion, and restrict `RmcpClient::call` inflight merge strictly to `ToolHint::ReadOnly`;
    # - Reserve notice budget before `truncate_output` in `fs.list` & use CI `</hook>` escape in `hooks/engine/registry.rs`.
    denial_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/denial.rs"))
    registry_tool_rs = strip_test_module(read_text("crates/minicoding-core/src/tool/registry.rs"))
    record(
        "sixteenth_pass_failure_attribution_unified_repo_map_acp_locations_and_mcp_readonly_inflight",
        "pub source_hook: Option<String>" in hooks_trait_rs
        and "fn tag_denial_source(" in perm_rs
        and "[project_rules]" in proj_rules_rs
        and "[policy:persist]" in perm_exec_rs
        and "[sandbox:{platform}]" in denial_rs
        and "execute_symbol_action(" in repo_map_rs
        and "pub struct RepoSymbolTool" not in symbol_index_rs
        and '"repo.symbol"' not in registry_tool_rs
        and "off.saturating_add(1)" in acp_wire_rs
        and "is_blocked_gateway_ip(" in mcp_security
        and "ToolHint::ReadOnly" in mcp_rmcp
        and "let body_budget = max_output_bytes.saturating_sub(DIR_TRUNC_NOTICE.len());" in fs_list_rs
        and 'escape_closing_tag_ci(&clipped, "</hook>")' in hooks_registry_rs,
        "Invariant #125 failed: must attribute denials with layered prefixes ([policy:L0]/[project_rules]/[policy:persist]/[hook:<name>]/[sandbox:<platform>]), unify repo.symbol into repo.map without duplicate RepoSymbolTool, resolve ACP locations to absolute paths + 1-based line, block IPv6 tunnel SSRF & restrict MCP inflight merge to ReadOnly, preserve fs.list truncation notice, and use CI </hook> escape",
    )

    # 126. Seventeenth-Pass Unified Telemetry, RAII ExitCode Governance, MCP Shutdown & Sidecar Hardening:
    # - Consolidate `cli/otel_init.rs` & `server/otel_init.rs` into single `crates/minicoding-app/src/telemetry.rs`
    #   with explicit `.with_writer(std::io::stderr)` (preventing ACP stdout pollution) and TUI/Server rolling file logs;
    # - Replace `std::process::exit` with `fn main() -> std::process::ExitCode` in `bin/cli.rs` & `bin/tui.rs`
    #   so RAII guards (`TracingGuard` / `LspShutdownGuard` / `Runtime`) always drop cleanly, and wire MCP into CLI one-shot mode;
    # - Wire `McpClient::shutdown().await` on partial start failure and supervisor cancellation in `mcp_setup.rs`;
    # - Drain sidecar stderr before waiting for stdout port, redact Tauri stderr logs & force-kill replaced sidecars in `sidecar.rs`;
    # - Remove dead `SessionManager::resolve_permission_loaded_only`, cancel `root_cancel_token` on session delete,
    #   and use `saturating_add` in `bounded_io.rs`.
    telemetry_rs = strip_test_module(read_text("crates/minicoding-app/src/telemetry.rs"))
    tui_main_rs = strip_test_module(read_text("crates/minicoding-app/src/bin/tui.rs"))
    sidecar_rs = strip_test_module(read_text("crates/minicoding-desktop/src/sidecar.rs"))
    bounded_io_rs = strip_test_module(read_text("crates/minicoding-app/src/server/bounded_io.rs"))
    record(
        "seventeenth_pass_unified_telemetry_exitcode_mcp_shutdown_and_sidecar_hardening",
        not (REPO_ROOT / "crates/minicoding-app/src/cli/otel_init.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-app/src/server/otel_init.rs").exists()
        and "pub enum TelemetryMode" in telemetry_rs
        and ".with_writer(std::io::stderr)" in telemetry_rs
        and "fn main() -> std::process::ExitCode" in cli_main
        and "std::process::exit(" not in cli_main
        and "fn main() -> std::process::ExitCode" in tui_main_rs
        and "std::process::exit(" not in tui_main_rs
        and cli_main.count("attach_mcp_tools(") >= 2
        and "client.shutdown().await" in mcp_setup_rs
        and "supervisor_client.shutdown().await" in mcp_setup_rs
        and "let stderr_task = stderr.map(" in sidecar_rs
        and "force_kill_by_pid(old_pid);" in sidecar_rs
        and "resolve_permission_loaded_only" not in session_mgr_rs
        and "session.runtime.root_cancel_token().cancel();" in session_mgr_rs
        and "buf.len().saturating_add(pos) > max" in bounded_io_rs,
        "Invariant #126 failed: must consolidate cli/server otel_init into telemetry.rs (stderr writer), replace std::process::exit with ExitCode in cli/tui + attach MCP in CLI one-shot, shut down MCP on start error & supervisor cancel, drain/redact sidecar stderr + force-kill replaced sidecar, remove dead resolve_permission_loaded_only + cancel root_cancel_token on delete, and use saturating_add in bounded_io.rs",
    )

    # 127. Eighteenth-Pass MCP Config/Approval Hardening, HTTP Graceful Shutdown & Actor Root Cancel:
    # - Reject symlinks & enforce 256 KiB cap in `mcp/config.rs` (`read_mcp_config_safe`);
    # - Use in-process `CHOICES_WRITE_LOCK`, unique temp files (`write_private`), symlink & 512 KiB caps in `mcp/approval.rs`;
    # - Add `with_graceful_shutdown(server_shutdown_signal())` + `mgr.shutdown_all()` in `server/http.rs` & `session_mgr.rs`;
    # - Sanitize Windows `doctor.rs::probe_command_exists` env + `CREATE_NO_WINDOW`, and cancel `root_cancel_token` in `actor.rs::drain_on_shutdown`.
    mcp_config_rs = strip_test_module(read_text("crates/minicoding-tools/src/mcp/config.rs"))
    mcp_approval_rs = strip_test_module(read_text("crates/minicoding-tools/src/mcp/approval.rs"))
    doctor_rs = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/doctor.rs"))
    record(
        "eighteenth_pass_mcp_config_approval_http_graceful_shutdown_and_actor_root_cancel",
        "fn read_mcp_config_safe(" in mcp_config_rs
        and "MAX_MCP_CONFIG_BYTES" in mcp_config_rs
        and "CHOICES_WRITE_LOCK" in mcp_approval_rs
        and "MAX_CHOICES_FILE_BYTES" in mcp_approval_rs
        and "with_graceful_shutdown(server_shutdown_signal())" in http_rs
        and "pub fn shutdown_all(&self)" in session_mgr_rs
        and "mgr.shutdown_all();" in http_rs
        and "self.runtime.root_cancel_token.cancel();" in actor_rs
        and "sanitized_env()" in doctor_rs,
        "Invariant #127 failed: must guard mcp/config.rs & mcp/approval.rs against symlinks/oversize/fixed-tmp races, wire graceful shutdown + shutdown_all in http.rs/session_mgr.rs, cancel root_cancel_token in actor drain_on_shutdown, and sanitize doctor.rs Windows probe",
    )

    # 128. Nineteenth-Pass PlanExit Privilege Guard, Subagent/Worktree Cascade Cancel,
    # POST /sessions api_base SSRF & Remote Lock, AppContainer Background Shell & Migrate Symlink Cap:
    # - Force explicit user confirmation (`check_plan_exit`, no `AllowAlways`) for `plan.exit`, emit
    #   `PermissionRequested`/`PermissionResolved` for readonly `Verdict::Ask` in `dispatch.rs`, and
    #   validate `allowed_prompts` (cap 16, non-empty, L0 shell blacklist) in `plan/exit.rs`;
    # - Add RAII `ChildTurnCancelGuard` + `spec.max_iters`/`spec.model` enforcement in `sdk/subagent.rs`,
    #   listen to `ctx.canceller` & bound `max_iters` (1..=100) in `task/spawn.rs`, and add RAII
    #   `WorktreeCancelGuard` in `worktree.rs` so cancelled subagents never leak worktrees/branches;
    # - Guard `POST /sessions` `api_base` against SSRF/IPv6 tunnels (`validate_session_api_base`) and
    #   forbid custom `api_base` overrides on non-loopback binds (C-04), removing duplicate mode audit in `http.rs`;
    # - Wire `driver.spawn_sandboxed` into `shell/background.rs` for full Win10/11 AppContainer parity,
    #   and enforce symlink + 64 MiB bounds in `sqlite/migrate.rs`.
    builtin_policy_rs = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/builtin.rs"))
    dispatch_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/dispatch.rs"))
    plan_exit_rs = strip_test_module(read_text("crates/minicoding-tools/src/plan/exit.rs"))
    subagent_sdk_rs = strip_test_module(read_text("crates/minicoding-app/src/sdk/subagent.rs"))
    task_spawn_rs = strip_test_module(read_text("crates/minicoding-tools/src/task/spawn.rs"))
    worktree_rs = strip_test_module(read_text("crates/minicoding-tools/src/worktree.rs"))
    shell_bg_rs = strip_test_module(read_text("crates/minicoding-tools/src/shell/background.rs"))
    sqlite_migrate_rs = strip_test_module(read_text("crates/minicoding-store/src/sqlite/migrate.rs"))
    record(
        "nineteenth_pass_plan_exit_ask_cascade_cancel_session_ssrf_bg_appcontainer_and_migrate_guard",
        "fn check_plan_exit(" in builtin_policy_rs
        and "Event::PermissionRequested {" in dispatch_rs
        and "fn validate_allowed_prompts(" in plan_exit_rs
        and "struct ChildTurnCancelGuard" in subagent_sdk_rs
        and "spec.max_iters.clamp(1, cap)" in subagent_sdk_rs
        and "canceller.cancelled()" in task_spawn_rs
        and "struct WorktreeCancelGuard" in worktree_rs
        and "pub(super) fn validate_session_api_base(" in http_guard_rs
        and "validate_session_api_base(custom_base)" in http_rs
        and "!state.cfg.bind.ip().is_loopback()" in http_rs
        and "register_sandboxed_process(" in shell_bg_rs
        and "MAX_MIGRATE_AUDIT_BYTES" in sqlite_migrate_rs,
        "Invariant #128 failed: must require Ask on plan.exit + emit readonly PermissionRequested + validate allowed_prompts, cascade-cancel subagents & worktrees + honor max_iters/model, validate POST /sessions api_base against SSRF & remote override, wire spawn_sandboxed into shell.background, and guard sqlite/migrate.rs against symlinks & oversized audit logs",
    )

    # 129. Twentieth-Pass Pure OpenAI Consolidation, Zero-Copy Event::Token(Arc<str>),
    # SQLite WAL Read Pool, Incremental System Prompt Cache & Lazy Shadow Git Checkpoints:
    # - Remove legacy anthropic.rs/ollama.rs/ndjson.rs and consolidate onto pure OpenAI protocols
    #   (`openai` + `openai-responses`) with keyless loopback support (`is_loopback_api_base`) and zero hardcoded default models;
    # - Switch `Event::Token` & `Event::ReasoningDelta` to `Arc<str>` for zero-copy multi-subscriber fanout;
    # - Add 3-connection WAL read-only pool (`read_pool` + `read_conn()`) in `SqliteStore` so long reads never block writes;
    # - Add O(Δ) `ActiveFilesScanState` & `system_prompt_cache` (`prompt_cache_gen`) in `ContextManagerImpl`;
    # - Defer Shadow Git `checkpoints.capture()` from turn start to `ensure_turn_checkpoint` before first mutating tool.
    event_rs_latest = strip_test_module(read_text("crates/minicoding-core/src/runtime/event.rs"))
    ctx_mgr_latest = strip_test_module(read_text("crates/minicoding-core/src/context/engine/manager.rs"))
    sqlite_mod_latest = strip_test_module(read_text("crates/minicoding-store/src/sqlite/mod.rs"))
    record(
        "twentieth_pass_pure_openai_arc_token_sqlite_read_pool_prompt_cache_and_lazy_checkpoint",
        not (REPO_ROOT / "crates/minicoding-providers/src/anthropic.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-providers/src/ollama.rs").exists()
        and not (REPO_ROOT / "crates/minicoding-providers/src/common/ndjson.rs").exists()
        and "pub fn is_loopback_api_base(" in providers_common_rs
        and 'model: "gpt-4o-mini"' not in core_cfg
        and "Token(Arc<str>)" in event_rs_latest
        and "ReasoningDelta(Arc<str>)" in event_rs_latest
        and "SQLITE_READ_POOL_SIZE" in sqlite_mod_latest
        and "pub(crate) fn read_conn(&self)" in sqlite_mod_latest
        and "system_prompt_cache:" in ctx_mgr_latest
        and "active_files_scan:" in ctx_mgr_latest
        and "pub(super) async fn ensure_turn_checkpoint(&self)" in perm_exec_rs
        and "self.checkpoints\n" not in rt_turn_rs,
        "Invariant #129 failed: must consolidate onto pure OpenAI protocols with keyless loopback & zero hardcoded default models, use Arc<str> for Token/ReasoningDelta, add SQLite WAL read_pool/read_conn, add incremental active_files + system_prompt_cache in ContextManagerImpl, and defer Shadow Git checkpoint capture to ensure_turn_checkpoint before first mutating tool",
    )

    # 130. Twenty-First-Pass Windows Backslash Allowlist Hardening, Shared Gateway SSRF Core,
    # Desktop Atomic Context Save/Cred Guard, and Web Search Redirect/Clamp Compliance:
    # - Inspect both `Word::unquoted` and `Word::raw` in `analyzer_allow.rs` (`word_targets_outside_or_sensitive`)
    #   and `analyzer.rs` (`word_lower_for_analysis`) so unquoted Windows backslash paths cannot bypass L0 or allowlists;
    # - Deduplicate gateway IPv4/IPv6-tunnel SSRF guards into single `minicoding_core::util::net` reused by
    #   `mcp/client/security.rs` and `server/http_guard.rs`;
    # - Harden `minicoding-desktop` (`save_context_config` unique atomic temp + `load_api_key` symlink/16 KiB cap +
    #   Windows `CREATE_NO_WINDOW` error dialog) and `web/search.rs` (RFC 7231 GET redirect, 2048 URL cap, max_results clamp).
    util_net_rs = strip_test_module(read_text("crates/minicoding-core/src/util/net.rs"))
    allow_ast_rs = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/shell_ast/analyzer_allow.rs"))
    desktop_cfg_rs = strip_test_module(read_text("crates/minicoding-desktop/src/config.rs"))
    desktop_main_rs = strip_test_module(read_text("crates/minicoding-desktop/src/main.rs"))
    web_search_rs = strip_test_module(read_text("crates/minicoding-tools/src/web/search.rs"))
    record(
        "twenty_first_pass_win_backslash_allowlist_shared_ssrf_net_desktop_atomic_and_search_redirect",
        "fn word_lower_for_analysis(" in shell_ast_analyzer
        and "fn word_targets_outside_or_sensitive(" in allow_ast_rs
        and "pub fn is_blocked_gateway_ipv6(" in util_net_rs
        and "is_blocked_gateway_ip(" in mcp_security
        and "is_blocked_gateway_ip(" in http_guard_rs
        and "is_blocked_api_base_ipv6" not in http_guard_rs
        and "MAX_CRED_FILE_BYTES" in desktop_cfg_rs
        and desktop_cfg_rs.count("unique_tmp_path(&config_path)") >= 2
        and "creation_flags(0x0800_0000)" in desktop_main_rs
        and "current.len() > 2048" in web_search_rs
        and "use_get = true;" in web_search_rs,
        "Invariant #130 failed: must guard Windows backslash paths in both analyzer.rs & analyzer_allow.rs, share SSRF IPv6-tunnel logic via core::util::net, use unique_tmp_path + symlink/16KiB cred guard + CREATE_NO_WINDOW in desktop, and use RFC 7231 GET redirect + 2048 URL cap in web/search.rs",
    )

    # 131. Twenty-Second-Pass Cancel-Safe Prompter Await, Empty-Model Fail-Fast,
    # Hot-Config Mtime Fast-Path, Workspace Switch AGENTS.md Reload & Unified Catalog/UI SSRF:
    # - Wrap `prompter.prompt(...)` in `tokio::select!` with cancellation across `permission.rs`, `dispatch.rs`, and `ui.rs`;
    # - Fail fast with actionable guidance when `config.provider.model` is empty in `sdk/builder.rs` & `server/runtime_builder.rs`;
    # - Add symlink/256 KiB guard, O(1) `(mtime, len)` fast-path (`last_config_stamp`), and `set_context_window` sync in `hot_config.rs`;
    # - Wire `with_project_doc_loader` in `ContextManagerImpl` + SDK/Server builders so `switch_workdir` reloads new workspace `AGENTS.md`;
    # - Deduplicate `catalog_sync.rs` & harden `ui.rs` URL elicitation onto `minicoding_core::util::net`.
    hot_config_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/hot_config.rs"))
    ui_tool_rs = strip_test_module(read_text("crates/minicoding-tools/src/ui.rs"))
    catalog_sync_rs = strip_test_module(read_text("crates/minicoding-providers/src/catalog_sync.rs"))
    record(
        "twenty_second_pass_prompt_cancel_empty_model_guard_hot_config_stamp_and_workdir_doc_reload",
        "() = cancel.cancelled()" in perm_rs
        and "() = ctx.canceller.cancelled()" in dispatch_rs
        and "() = canceller.cancelled()" in ui_tool_rs
        and "is_blocked_gateway_ip" in ui_tool_rs
        and "is_blocked_gateway_ip(" in catalog_sync_rs
        and "MAX_HOT_CONFIG_BYTES" in hot_config_rs
        and "last_config_stamp" in hot_config_rs
        and "set_context_window(" in hot_config_rs
        and "pub fn with_project_doc_loader(" in ctx_mgr_latest
        and "with_project_doc_loader(" in sdk_builder
        and "with_project_doc_loader(" in server_builder
        and "config.provider.model.trim().is_empty()" in sdk_builder
        and "config.provider.model.trim().is_empty()" in server_builder,
        "Invariant #131 failed: must cancel-select prompter awaits in permission.rs/dispatch.rs/ui.rs, fail fast on empty model in sdk/server builders, add mtime/len + symlink/size guard + context_window sync in hot_config.rs, reload project_rules via with_project_doc_loader on switch_workdir, and share core::util::net SSRF checks in catalog_sync.rs & ui.rs",
    )

    # 132. Twenty-Third-Pass Persistent SQLite Task Store, End-to-End Arc<str> EventKind,
    # Async Workdir Rule Reload & Independent ConversationOnly Rewind Anchors:
    # - Sink `TaskStore`/`TaskPatch`/`apply_task_patch` into `minicoding-core::storage::task` and persist
    #   session tasks in `state.db::session_tasks` via `SqliteTaskStore` (with cascade delete + batch restore);
    # - Switch `EventKind::Token`/`ReasoningDelta` to `Arc<str>` (`serde/rc`) for zero-copy multi-SSE fanout;
    # - Offload `switch_workdir` `AGENTS.md` reload to `spawn_blocking` via `set_workdir_hint_async`;
    # - Track independent `turn_msg_anchors` + `redo_conv_only_stack` so `RewindMode::ConversationOnly`
    #   and `/redo-rewind` work accurately on pure Q&A turns even with lazy Shadow Git checkpoints.
    core_task_store_rs = strip_test_module(read_text("crates/minicoding-core/src/storage/task.rs"))
    sqlite_tasks_rs = strip_test_module(read_text("crates/minicoding-store/src/sqlite/tasks.rs"))
    proto_event_latest = strip_test_module(read_text("crates/minicoding-protocol/src/event.rs"))
    workdir_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/workdir.rs"))
    rt_cp_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/rt_checkpoint.rs"))
    sess_restore_rs = strip_test_module(read_text("crates/minicoding-app/src/server/session_restore.rs"))
    record(
        "twenty_third_pass_sqlite_task_store_arc_eventkind_async_workdir_and_conv_rewind_anchors",
        "pub trait TaskStore:" in core_task_store_rs
        and "pub fn apply_task_patch(" in core_task_store_rs
        and "pub struct SqliteTaskStore" in sqlite_tasks_rs
        and "CREATE TABLE IF NOT EXISTS session_tasks" in sqlite_mod_latest
        and "DELETE FROM session_tasks WHERE session_id = ?1" in sqlite_mod_latest
        and "SqliteTaskStore::with_events(" in sdk_builder
        and "SqliteTaskStore::with_events(" in server_builder
        and "load_all_tasks_map" in sess_restore_rs
        and "text: Arc<str>" in proto_event_latest
        and "set_workdir_hint_async(" in workdir_rs
        and "turn_msg_anchors" in rt_turn_rs
        and "redo_conv_only_stack" in rt_cp_rs,
        "Invariant #132 failed: must sink TaskStore to core & persist tasks via SqliteTaskStore (session_tasks + cascade delete + session restore), use Arc<str> in EventKind::Token/ReasoningDelta, reload AGENTS.md off-thread via set_workdir_hint_async, and track turn_msg_anchors/redo_conv_only_stack for ConversationOnly rewind",
    )

    # 133. Twenty-Fourth-Pass Readonly Task Prompt-Cache Invalidation, Bounded Actor Shutdown &
    # Non-Blocking Summarize, Windows Shadow Git Hygiene, Large-File Splits, Cross-Session Badges,
    # Single-Key CLI Approval, Shift+Tab Plan/Auto Toggle & Layered Web Denial Cards:
    # - Invalidate system_prompt_cache in `dispatch.rs::run_readonly_bucket` after successful task.create/update;
    # - Bound `actor.rs::drain_on_shutdown` active turn wait (5s + abort) and offload `Summarize` to `tokio::spawn`;
    # - Add `Stdio::null()` + `CREATE_NO_WINDOW` in `checkpoint.rs::sanitized_git_command`;
    # - Split `build_base_system_prompt` into `manager_helpers.rs` & permission helpers into `permission_exec.rs`;
    # - Expose `turn_running` & `pending_permissions_count` on `SessionMeta` for Web sidebar live badges;
    # - Ship `SingleKeyInteractivePrompter` (`cli/prompter.rs`), CLI/Web `Shift+Tab` mode toggle, and `denialParser.ts`.
    cli_prompter_rs = strip_test_module(read_text("crates/minicoding-app/src/cli/prompter.rs"))
    cli_interactive_rs = strip_test_module(read_text("crates/minicoding-app/src/cli/session/interactive.rs"))
    session_model_rs = strip_test_module(read_text("crates/minicoding-core/src/model/session.rs"))
    actor_rs_latest = strip_test_module(read_text("crates/minicoding-core/src/runtime/actor.rs"))
    denial_parser_ts = read_text("crates/minicoding-web/src/lib/denialParser.ts")
    sidebar_tsx = read_text("crates/minicoding-web/src/components/layout/Sidebar.tsx")
    chat_input_tsx = read_text("crates/minicoding-web/src/components/chat/ChatInput.tsx")
    tool_group_tsx = read_text("crates/minicoding-web/src/components/chat/ToolActivityGroup.tsx")
    record(
        "twenty_fourth_pass_task_cache_actor_shutdown_single_key_shift_tab_badges_and_denial_cards",
        "invalidate_system_prompt_cache()" in dispatch_rs
        and "Duration::from_secs(5)" in actor_rs_latest
        and "active.handle.abort();" in actor_rs_latest
        and "rt.summarize_session().await" in actor_rs_latest
        and "Stdio::null()" in checkpoint_rs
        and "pub struct SingleKeyInteractivePrompter" in cli_prompter_rs
        and "SingleKeyInteractivePrompter::new()" in sdk_builder
        and "ShiftTabModeToggle" in cli_interactive_rs
        and "pub turn_running: bool" in session_model_rs
        and "pub pending_permissions_count: usize" in session_model_rs
        and "pending_permissions_count" in sidebar_tsx
        and "onToggleMode" in chat_input_tsx
        and "export function parseLayeredDenial(" in denial_parser_ts
        and "parseLayeredDenial(" in tool_group_tsx,
        "Invariant #133 failed: must invalidate prompt cache on readonly task.create/update, bound actor drain_on_shutdown + spawn Summarize, set Stdio::null in checkpoint.rs, wire SingleKeyInteractivePrompter & CLI/Web Shift+Tab mode toggle, expose SessionMeta turn_running/pending_permissions_count in Sidebar, and render layered Web denial cards via denialParser.ts",
    )

    # 134. Twenty-Fifth-Pass Loopback API-Key Leak Guard, AppContainer Fallback & Remaining Prompter Cancels,
    # Verification Gate C-05 Escape + Plan/ReadOnly Skip, O(1) Amortized SseStream & Web Compaction Divider:
    # - Prevent leaking cloud `OPENAI_API_KEY` to loopback `api_base` overrides in `server/http.rs` & `sdk/builder.rs`;
    # - Match `"sandbox spawn failed"` in `denial.rs::is_sandbox_setup_failure` and cancel-select prompter awaits in `denial.rs` & `workdir.rs`;
    # - Escape `</verification_failed>` in `rt_stream.rs` and skip verification gate under `Plan`/`ReadOnly` in `rt_turn.rs`;
    # - Use amortized O(1) `read_pos` cursor in `providers/src/common/sse.rs`;
    # - Track `compacted_through_message_id` in `ContextManagerImpl` -> `GetSessionResponse` and render visual compaction divider in `MessageList.tsx`.
    sse_rs_latest = strip_test_module(read_text("crates/minicoding-providers/src/common/sse.rs"))
    rt_stream_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/rt_stream.rs"))
    message_list_tsx = read_text("crates/minicoding-web/src/components/chat/MessageList.tsx")
    record(
        "twenty_fifth_pass_loopback_key_guard_sandbox_spawn_fallback_sse_cursor_and_compaction_divider",
        "prev_api_base_was_remote" in sdk_builder
        and "is_loopback_api_base(&resolved_api_base)" in http_rs
        and 'msg.starts_with("sandbox spawn failed")' in denial_rs
        and "() = cancel.cancelled()" in denial_rs
        and "() = self.root_cancel_token.cancelled()" in workdir_rs
        and 'escape_closing_tag_ci(&output, "</verification_failed>")' in rt_stream_rs
        and "verify_allowed" in rt_turn_rs
        and "read_pos: usize" in sse_rs_latest
        and "fn compact_buffer_if_needed(" in sse_rs_latest
        and "compacted_through_message_id" in ctx_mgr_latest
        and "compacted_through_message_id" in http_rs
        and "此处以上已压缩为交接摘要（保留历史可查阅）" in message_list_tsx,
        "Invariant #134 failed: must strip cloud OPENAI_API_KEY on loopback overrides in http.rs/sdk/builder.rs, match sandbox spawn failed + cancel-select prompters in denial.rs/workdir.rs, escape </verification_failed> & skip verify in Plan/ReadOnly, use read_pos cursor in sse.rs, and surface compacted_through_message_id visual divider in MessageList.tsx",
    )

    # 135. Twenty-Sixth-Pass Persistent Compaction Anchor Across Restarts, Model-Switch UI Refresh,
    # ts-rs SessionMeta/GetSessionResponse Parity Guards & Loopback Real Ablation Support:
    # - Persist `compacted_through_message_id` inside `SessionState` (`snapshot.rs`) via `persist_snapshot_now()`
    #   on L2/L3 compaction (`rt_checkpoint.rs`/`rt.rs`/`rt_turn.rs`) and restore it in `session_mgr.rs`/`session_restore.rs`;
    # - Invalidate `["messages", sessionId]` and `["context", sessionId]` in `useTurnControl.ts::useSetSessionModel`;
    # - Guard `SessionMeta.ts` & `GetSessionResponse.ts` against ts-rs drift in `minicoding-core/src/lib.rs` & `http.rs`;
    # - Support keyless loopback endpoints and unified `repo.map` wording in `eval/ablation.py`.
    snapshot_rs = strip_test_module(read_text("crates/minicoding-core/src/storage/snapshot.rs"))
    sourcing_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/sourcing.rs"))
    session_mgr_rs_latest = strip_test_module(read_text("crates/minicoding-app/src/server/session_mgr.rs"))
    turn_ctrl_ts = read_text("crates/minicoding-web/src/hooks/useTurnControl.ts")
    core_lib_raw = read_text("crates/minicoding-core/src/lib.rs")
    http_raw = read_text("crates/minicoding-app/src/server/http.rs")
    ablation_py = read_text("eval/ablation.py")
    record(
        "twenty_sixth_pass_persistent_compaction_anchor_model_switch_invalidation_and_ts_parity",
        "pub compacted_through_message_id: Option<String>" in snapshot_rs
        and "async fn persist_snapshot_now(" in sourcing_rs
        and "set_compacted_through_message_id(" in session_mgr_rs_latest
        and 'queryKey: ["messages", sessionId]' in turn_ctrl_ts
        and 'queryKey: ["context", sessionId]' in turn_ctrl_ts
        and "ts_bindings_match_checked_in_session_meta_dts" in core_lib_raw
        and "ts_bindings_match_checked_in_get_session_response_dts" in http_raw
        and "is_loopback" in ablation_py
        and "repo.symbol" not in ablation_py,
        "Invariant #135 failed: must persist & restore compacted_through_message_id via SessionState/persist_snapshot_now, invalidate messages/context on useSetSessionModel, guard SessionMeta.ts & GetSessionResponse.ts against ts-rs drift, and support loopback real runs without repo.symbol wording in eval/ablation.py",
    )

    # 136. Twenty-Seventh-Pass Responses API Refusal/ContentFilter/InlineArgs & Unified ContextLength/Reasoning Helpers:
    # - Share case-insensitive `is_context_length_error_body` across `openai.rs` & `openai_responses.rs`
    #   and delegate `uses_max_completion_tokens` to `crate::common::is_reasoning_model_name`;
    # - Handle `response.refusal.delta`/`done`, `incomplete_details.reason == "content_filter"`,
    #   and inline `item.arguments` in `openai_responses.rs::ResponsesSseParser`;
    # - Keep `common/stream_runner.rs` docs aligned with pure OpenAI stack.
    providers_common_rs = strip_test_module(read_text("crates/minicoding-providers/src/common/mod.rs"))
    openai_rs_latest = strip_test_module(read_text("crates/minicoding-providers/src/openai.rs"))
    openai_resp_rs = strip_test_module(read_text("crates/minicoding-providers/src/openai_responses.rs"))
    stream_runner_rs = read_text("crates/minicoding-providers/src/common/stream_runner.rs")
    record(
        "twenty_seventh_pass_responses_refusal_inline_args_shared_context_len_and_stream_doc_hygiene",
        "pub(crate) fn is_context_length_error_body(" in providers_common_rs
        and "crate::common::is_context_length_error_body(" in openai_rs_latest
        and "crate::common::is_reasoning_model_name(model)" in openai_rs_latest
        and '"response.refusal.delta"' in openai_resp_rs
        and '"response.refusal.done"' in openai_resp_rs
        and 'incomplete_reason == Some("content_filter")' in openai_resp_rs
        and '.get("arguments")' in openai_resp_rs
        and "OpenAI/Anthropic/Ollama" not in stream_runner_rs,
        "Invariant #136 failed: must share case-insensitive is_context_length_error_body & is_reasoning_model_name across openai.rs/openai_responses.rs, handle refusal/content_filter/inline arguments in ResponsesSseParser, and remove legacy provider wording in stream_runner.rs",
    )

    # 137. Twenty-Eighth-Pass Active-Context Backfill, Cold-Session Delete Fast-Path,
    # Closed-Session Undo Guard, Streaming PEM Redaction & Safe TOML Override Escaping:
    # - Read `self.ctx.snapshot().await` in `rt_turn.rs::backfill_missing_tool_results` (avoid full storage load);
    # - Add `SessionManager::cancel_if_loaded` & `ServerSession::is_closed` and wire in `http.rs` delete/undo;
    # - Track `in_pem_block` across skipped lines in `fs/read.rs::read_large_file_segment` (C-04);
    # - Strip control chars & escape quotes/backslashes via `escape_toml_basic_string` in `init.rs`.
    rt_turn_rs_28 = strip_test_module(read_text("crates/minicoding-core/src/runtime/rt_turn.rs"))
    sess_mgr_rs_28 = strip_test_module(read_text("crates/minicoding-app/src/server/session_mgr.rs"))
    http_rs_28 = strip_test_module(read_text("crates/minicoding-app/src/server/http.rs"))
    fs_read_rs_28 = strip_test_module(read_text("crates/minicoding-tools/src/fs/read.rs"))
    init_rs_28 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/init.rs"))
    record(
        "twenty_eighth_pass_active_backfill_cold_delete_undo_guard_streaming_pem_and_toml_escape",
        "self.ctx.snapshot().await" in rt_turn_rs_28
        and "self.storage.load(&self.session.id)" not in rt_turn_rs_28
        and "pub fn cancel_if_loaded(" in sess_mgr_rs_28
        and "pub fn is_closed(" in sess_mgr_rs_28
        and "cancel_if_loaded(&session_id)" in http_rs_28
        and "session.is_closed()" in http_rs_28
        and "fn advance_pem_block_state(" in fs_read_rs_28
        and "fn redact_streaming_pem_line(" in fs_read_rs_28
        and "fn escape_toml_basic_string(" in init_rs_28,
        "Invariant #137 failed: must backfill missing tool results from ctx.snapshot(), skip cold lazy-load on DELETE via cancel_if_loaded, guard /undo with session.is_closed(), track PEM block state across offset in large fs.read segments, and sanitize TOML overrides via escape_toml_basic_string in init.rs",
    )

    # 138. Twenty-Ninth-Pass ToolSummary Token Deduplication, Ordered LIFO Rewind/Redo + Snapshot Persistence,
    # CLI Prompt Lock, fs.grep Path Glob + `/` Normalization, Windows CREATE_NO_WINDOW Parity, SSE Lagged Close
    # & Workspace Switch Closed Guard:
    # - Emit only unexpanded deferred tool names in `tool_summary.rs` (no duplicate enabled descriptions);
    # - Track `RedoKind` + `redo_order`, persist snapshots after rewind/redo, restore compaction anchor,
    #   prune stale `turn_msg_anchors`, and align `/undo` placeholder in `rt_checkpoint.rs`;
    # - Serialize concurrent single-key CLI prompts via `PROMPT_LOCK` in `cli/prompter.rs`;
    # - Support relative path globs and `/` separators in `fs/grep.rs`;
    # - Add Windows `CREATE_NO_WINDOW` in `shell/mod.rs`, `git/apply.rs`, `git/diff.rs`, `worktree.rs`, `script.rs`;
    # - Break SSE live loop after `RecvError::Lagged` `RehydrateRequired` in `server/sse.rs`;
    # - Guard `workspace_switch` with `session.is_closed()` in `server/workspace.rs`;
    # - Move `handle_oversize` / `effective_compact_threshold` to `manager_helpers.rs`.
    tool_sum_29 = strip_test_module(read_text("crates/minicoding-core/src/prompt/contributors/tool_summary.rs"))
    skill_sum_29 = strip_test_module(read_text("crates/minicoding-core/src/prompt/contributors/skill_summary.rs"))
    mgr_helpers_29 = strip_test_module(read_text("crates/minicoding-core/src/context/engine/manager_helpers.rs"))
    rt_29 = strip_test_module(read_text("crates/minicoding-core/src/runtime/rt.rs"))
    rt_cp_29 = strip_test_module(read_text("crates/minicoding-core/src/runtime/rt_checkpoint.rs"))
    prompter_29 = strip_test_module(read_text("crates/minicoding-app/src/cli/prompter.rs"))
    grep_29 = strip_test_module(read_text("crates/minicoding-tools/src/fs/grep.rs"))
    shell_mod_29 = strip_test_module(read_text("crates/minicoding-tools/src/shell/mod.rs"))
    git_apply_29 = strip_test_module(read_text("crates/minicoding-tools/src/git/apply.rs"))
    git_diff_29 = strip_test_module(read_text("crates/minicoding-tools/src/git/diff.rs"))
    worktree_29 = strip_test_module(read_text("crates/minicoding-tools/src/worktree.rs"))
    script_29 = strip_test_module(read_text("crates/minicoding-core/src/hooks/engine/script.rs"))
    sse_srv_29 = strip_test_module(read_text("crates/minicoding-app/src/server/sse.rs"))
    workspace_29 = strip_test_module(read_text("crates/minicoding-app/src/server/workspace.rs"))
    record(
        "twenty_ninth_pass_tool_summary_dedup_lifo_redo_prompt_lock_grep_glob_no_window_and_sse_lagged",
        "format_deferred_tools(" in tool_sum_29
        and "## 可用工具" not in tool_sum_29
        and "c.is_control()" in skill_sum_29
        and "fn handle_oversize(" in mgr_helpers_29
        and "fn effective_compact_threshold(" in mgr_helpers_29
        and "enum RedoKind" in rt_29
        and "redo_order" in rt_cp_29
        and "persist_snapshot_now().await" in rt_cp_29
        and "anchors.retain(" in rt_cp_29
        and "static PROMPT_LOCK" in prompter_29
        and "include_is_path" in grep_29
        and "creation_flags(0x0800_0000)" in shell_mod_29
        and "creation_flags(0x0800_0000)" in git_apply_29
        and "creation_flags(0x0800_0000)" in git_diff_29
        and "creation_flags(0x0800_0000)" in worktree_29
        and "creation_flags(0x0800_0000)" in script_29
        and "format_rehydrate(session.session_id(), floor, current)" in sse_srv_29
        and "session.is_closed()" in workspace_29
        and "stdout_task.abort();" in script_29
        and "stderr_task.abort();" in script_29
        and "policy::redact(&String::from_utf8_lossy(&stderr_bytes))" in script_29
        and "fn build_git_diff_command(" in git_diff_29
        and "MAX_SCAN_ENTRIES" in workspace_29,
        "Invariant #138 failed: must deduplicate enabled tools from ToolSummaryContributor, add LIFO redo_order + snapshot persistence & anchor pruning in rt_checkpoint.rs, add PROMPT_LOCK in cli/prompter.rs, support relative path globs in fs/grep.rs, set Windows CREATE_NO_WINDOW across shell/git/worktree/script hooks, abort timed-out hook pipe tasks & redact stderr in script.rs, extract build_git_diff_command in git/diff.rs, close SSE after Lagged RehydrateRequired, guard workspace_switch with session.is_closed() & sort-before-truncate in workspace.rs, and keep manager.rs split",
    )

    # 139. Thirtieth-Pass Bounded LSP Header Reader, Desktop Mixed-Line Redaction & Sidecar Timeout Kill,
    # MCP Stdio CREATE_NO_WINDOW & Image Cap Placeholder, Doctor LPAC Gate, Prompt Cache Fingerprint Trim
    # & Shared `util::read_pipe_capped`:
    # - Bound LSP header line reads via `fill_buf`/`consume` (`read_header_line_bounded`) in `lsp/transport.rs`;
    # - Redact prefix & tail alongside `SERVER_TOKEN=`, kill timed-out Tauri sidecar, and null taskkill stdio in `desktop/sidecar.rs`;
    # - Add Windows `CREATE_NO_WINDOW` in `mcp/client/rmcp.rs` and replace oversized MCP images with placeholder in `mcp/client/wrapper.rs`;
    # - Gate Windows LPAC doctor status on `win_caps.appcontainer_available` in `cli/commands/doctor.rs`;
    # - Remove unused `t.description.len()` from system prompt cache fingerprint in `manager_helpers.rs`;
    # - Deduplicate `read_pipe_capped` into `minicoding_core::util::read_pipe_capped`.
    lsp_transport_30 = strip_test_module(read_text("crates/minicoding-tools/src/lsp/transport.rs"))
    desktop_sidecar_30 = strip_test_module(read_text("crates/minicoding-desktop/src/sidecar.rs"))
    rmcp_30 = strip_test_module(read_text("crates/minicoding-tools/src/mcp/client/rmcp.rs"))
    mcp_wrap_30 = strip_test_module(read_text("crates/minicoding-tools/src/mcp/client/wrapper.rs"))
    doctor_30 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/doctor.rs"))
    util_mod_30 = strip_test_module(read_text("crates/minicoding-core/src/util/mod.rs"))
    mgr_build_sys_30 = mgr_helpers_29[mgr_helpers_29.index("fn build_base_system_prompt") :]
    record(
        "thirtieth_pass_bounded_lsp_header_desktop_redact_kill_mcp_no_window_image_cap_lpac_gate_and_shared_pipe",
        "async fn read_header_line_bounded" in lsp_transport_30
        and "reader.read_line(" not in lsp_transport_30
        and "minicoding_core::policy::redact(&line[..pos])" in desktop_sidecar_30
        and "minicoding_core::policy::redact(&rest[token.len()..])" in desktop_sidecar_30
        and "kill_sidecar(app);" in desktop_sidecar_30
        and "creation_flags(0x0800_0000)" in rmcp_30
        and "[image omitted: exceeds output cap]" in mcp_wrap_30
        and "if !win_caps.appcontainer_available" in doctor_30
        and "t.description.len().hash(" not in mgr_build_sys_30
        and "pub async fn read_pipe_capped" in util_mod_30
        and "util::read_pipe_capped(" in script_29
        and "util::read_pipe_capped(" in git_diff_29
        and "util::read_pipe_capped(" in git_apply_29,
        "Invariant #139 failed: must bound LSP header reads, redact full SERVER_TOKEN lines & kill timed-out sidecar in desktop, set CREATE_NO_WINDOW in rmcp.rs, replace oversized MCP images with placeholder, gate doctor LPAC on appcontainer_available, drop description.len() from prompt cache hash, and share util::read_pipe_capped",
    )

    # 140. Thirty-First-Pass Browse Audit Coalescing, Inline PEM Newline Alignment, Hunk-Aware Git Apply,
    # Subagent ReadOnly TaskList + Bounded `.minicoding/handoff/` Context + CI Tag Escape & `web/fetch.rs` Split:
    # - Coalesce read-only workspace browse audits (`BrowseAuditCoalescer`) in `server/workspace.rs`;
    # - Insert newline after `BEGIN` marker before inline PEM body in `fs/read.rs::redact_streaming_pem_line`;
    # - Track unified diff hunk line counts (`parse_hunk_header`) in `git/apply.rs` so deleted `-- ` / added `++ `
    #   content lines inside hunks are not falsely rejected as file headers;
    # - Bind parent `SqliteTaskStore` for read-only `task.list` (never `task.create`/`task.update`/`task.spawn`),
    #   load bounded `.minicoding/handoff/` context (`MAX_HANDOFF_SCAN_ENTRIES`, control-char stripped, symlink-safe),
    #   bound `append_shared_state_entry` reads, and escape closing tags case-insensitively in `sdk/subagent.rs`;
    # - Split `web/fetch.rs` tests into `web/fetch_tests.rs` keeping all production files under 900 LOC.
    workspace_31 = strip_test_module(read_text("crates/minicoding-app/src/server/workspace.rs"))
    fs_read_31 = strip_test_module(read_text("crates/minicoding-tools/src/fs/read.rs"))
    git_apply_31 = strip_test_module(read_text("crates/minicoding-tools/src/git/apply.rs"))
    patch_rules_31 = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/patch_rules.rs"))
    subagent_31 = strip_test_module(read_text("crates/minicoding-app/src/sdk/subagent.rs"))
    sdk_builder_31 = strip_test_module(read_text("crates/minicoding-app/src/sdk/builder.rs"))
    srv_builder_31 = strip_test_module(read_text("crates/minicoding-app/src/server/runtime_builder.rs"))
    web_fetch_loc_31 = len(read_text("crates/minicoding-tools/src/web/fetch.rs").splitlines())
    record(
        "thirty_first_pass_browse_audit_coalescer_pem_newline_hunk_apply_subagent_handoff_and_fetch_split",
        "struct BrowseAuditCoalescer" in workspace_31
        and "BROWSE_AUDIT_COALESCER" in workspace_31
        and "if rest.trim().is_empty()" in fs_read_31
        and (
            "fn parse_hunk_header(" in git_apply_31
            or "unified_diff_header_lines(" in git_apply_31
        )
        and "fn patch_header_lines(" in patch_rules_31
        and "fn read_handoff_context_snapshot(" in subagent_31
        and "MAX_HANDOFF_SCAN_ENTRIES" in subagent_31
        and 'escape_closing_tag_ci(\n                        &snapshot,\n                        "</subagent_shared_state>",' in subagent_31
        and 'escape_closing_tag_ci(\n                        &handoff,\n                        "</subagent_handoff>",' in subagent_31
        and "TaskList::new(store)" in subagent_31
        and "subagent_inner.set_task_store(" in sdk_builder_31
        and "subagent_inner.set_task_store(" in srv_builder_31
        and (REPO_ROOT / "crates/minicoding-tools/src/web/fetch_tests.rs").is_file()
        and web_fetch_loc_31 < 500,
        "Invariant #140 failed: must coalesce workspace browse audits, align inline PEM newline in fs/read.rs, track hunk counts in git/apply.rs, wire read-only task.list + bounded .minicoding/handoff/ + CI closing-tag escape in sdk/subagent.rs, and split web/fetch.rs tests into fetch_tests.rs",
    )

    # 141. Thirty-Second-Pass Streaming Shadow Git Blob Cap & Split, VCS Case-Insensitive Orphan Guard,
    # Team/Handoff Excludes, Shared Unified-Diff Hunk Parser & CLI `@file` Escape + Dynamic Workdir:
    # - Split `read_shadow_blob`/`compute_shadow_diff` into `checkpoint_diff.rs` with bounded `Stdio::piped` +
    #   `stdout.take(max_bytes + 1)` streaming cap + kill on overflow (C-07);
    # - Exclude `:!.minicoding/team` & `:!.minicoding/handoff` from `SHADOW_EXCLUDES` and guard VCS orphan
    #   deletion case-insensitively with Win32 trailing dot/space trimming in `checkpoint.rs`;
    # - Share `unified_diff_header_lines` from `minicoding_core::util` across `patch_rules.rs` & `git/apply.rs`;
    # - Escape `</file_ref>` case-insensitively (C-05), refresh `helper.workdir` dynamically per prompt, and
    #   constrain `@` completion directories via `resolve_under` in `cli/session/interactive.rs`.
    cp_rs_32 = strip_test_module(read_text("crates/minicoding-store/src/checkpoint.rs"))
    cp_diff_32 = strip_test_module(read_text("crates/minicoding-store/src/checkpoint_diff.rs"))
    util_mod_32 = strip_test_module(read_text("crates/minicoding-core/src/util/mod.rs"))
    interactive_32 = strip_test_module(read_text("crates/minicoding-app/src/cli/session/interactive.rs"))
    record(
        "thirty_second_pass_streaming_shadow_blob_shared_hunk_parser_and_cli_file_ref_escape",
        "fn read_shadow_blob_capped(" in cp_diff_32
        and "Stdio::piped()" in cp_diff_32
        and "child.kill()" in cp_diff_32
        and '":!.minicoding/team"' in cp_rs_32
        and '":!.minicoding/handoff"' in cp_rs_32
        and "trim_end_matches(['.', ' '])" in cp_rs_32
        and len(read_text("crates/minicoding-store/src/checkpoint.rs").splitlines()) < 850
        and "pub fn unified_diff_header_lines(" in util_mod_32
        and "crate::util::unified_diff_header_lines(" in patch_rules_31
        and "minicoding_core::util::unified_diff_header_lines(" in git_apply_31
        and 'escape_closing_tag_ci(&content, "</file_ref>")' in interactive_32
        and "helper.workdir = rt.workspace_snapshot().workdir;" in interactive_32
        and "resolve_under(&self.workdir, dir_rel)" in interactive_32,
        "Invariant #141 failed: must stream-cap Shadow Git blobs in checkpoint_diff.rs, exclude .minicoding/team & handoff + case-insensitive VCS guard in checkpoint.rs, share unified_diff_header_lines across patch_rules.rs & git/apply.rs, and escape </file_ref> + refresh/resolve @file workdir in interactive.rs",
    )

    # 142. Thirty-Third-Pass 2026 Trust-Handoff & Container-Escape Defense, macOS Seatbelt Socket/IDE Guard,
    # `serve.rs` Loopback Cloud-Key Isolation & `review.rs` Hygiene:
    # - Expand `targets_host_exec_config` (`patch_rules.rs`) to cover `.mcp.json`, `.claude/`, `.cursor/`, `.idea/`,
    #   `.venv/bin|scripts`, `venv/bin|scripts`, and `node_modules/.bin` (CVE-2026-48124 / Trust Handoff Flaw);
    # - Block privileged Docker/Podman/nerdctl container escapes, host root/socket mounts, and shell writes to
    #   `docker.sock` / `.venv/bin` / `node_modules/.bin` in `shell_ast/analyzer.rs` (CVE-2026-73218);
    # - Deny `/var/run/docker.sock` reads and `.claude`/`.cursor` writes in `minicoding-sandbox/src/macos.rs`;
    # - Strip inherited cloud API keys when `minicoding serve` targets a loopback `api_base` (`cli/commands/serve.rs`);
    # - Add Windows `CREATE_NO_WINDOW` and `redact()` on git stderr in `cli/commands/review.rs`.
    patch_rules_33 = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/patch_rules.rs"))
    shell_ast_33 = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/shell_ast/analyzer.rs"))
    macos_sb_33 = strip_test_module(read_text("crates/minicoding-sandbox/src/macos.rs"))
    serve_cmd_33 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/serve.rs"))
    review_cmd_33 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/review.rs"))
    record(
        "thirty_third_pass_trust_handoff_docker_escape_seatbelt_socket_serve_loopback_key_and_review_hygiene",
        '".mcp.json"' in patch_rules_33
        and '".claude"' in patch_rules_33
        and '"node_modules"' in patch_rules_33
        and "fn targets_shell_escape_carrier(" in shell_ast_33
        and "fn container_escape_tokens_match(" in shell_ast_33
        and "docker.sock" in shell_ast_33
        and "/var/run/docker.sock" in macos_sb_33
        and '".claude"' in macos_sb_33
        and (
            ("resolved_is_loopback" in serve_cmd_33 and "is_loopback_api_base(" in serve_cmd_33)
            or "sdk::cred::resolve_effective_api_key(" in serve_cmd_33
        )
        and "creation_flags(0x0800_0000)" in review_cmd_33
        and "redact(stderr.trim())" in review_cmd_33,
        "Invariant #142 failed: must guard .mcp.json/.claude/.cursor/.idea/.venv/bin/node_modules/.bin in patch_rules.rs, block Docker/Podman escapes & venv/node_modules/.bin shell tampering in shell_ast/analyzer.rs, deny docker.sock & .claude/.cursor in macos.rs Seatbelt, strip cloud keys on loopback serve.rs overrides, and set CREATE_NO_WINDOW + redact stderr in review.rs",
    )

    # 143. Thirty-Fourth-Pass Derived Provider Loopback Key Isolation, Bounded IDENTITY.md,
    # Bubblewrap Socket/Shim Parity, ACP Lifecycle & Cold-Cancel Guard, Mask Unified-Diff Parser & Post-Compact Rewind Guard:
    # - Add `resolve_derived_api_key` in `sdk/provider_setup.rs` so loopback fallback/small/role overrides never leak cloud `api_key`,
    #   and enforce symlink + 64 KiB cap (`MAX_IDENTITY_BYTES`) in `load_identity_from_path`;
    # - Mask `/var/run/docker.sock` / `/run/docker.sock` / `/run/podman/podman.sock` and overlay `.claude`/`.cursor`/`.venv/bin`/`node_modules/.bin`
    #   read-only in `minicoding-sandbox/src/bwrap.rs`;
    # - Add RAII `AcpShutdownGuard` (`shutdown_all`), switch ACP cancel/delete to `cancel_if_loaded`, and verify `meta.is_dir()` in `acp_handlers.rs`;
    # - Clean stale non-OpenAI comments in `providers/src/common/router.rs`;
    # - Reuse `unified_diff_header_lines` in `compress/mask.rs::extract_patch_paths`;
    # - Refuse stale pre-compaction `ConversationOnly` rewind fallback in `rt_checkpoint.rs`.
    prov_setup_34 = strip_test_module(read_text("crates/minicoding-app/src/sdk/provider_setup.rs"))
    bwrap_34 = strip_test_module(read_text("crates/minicoding-sandbox/src/bwrap.rs"))
    acp_34 = strip_test_module(read_text("crates/minicoding-app/src/server/acp.rs"))
    acp_h_34 = strip_test_module(read_text("crates/minicoding-app/src/server/acp_handlers.rs"))
    router_34 = strip_test_module(read_text("crates/minicoding-providers/src/common/router.rs"))
    mask_34 = strip_test_module(read_text("crates/minicoding-core/src/context/engine/compress/mask.rs"))
    rt_cp_34 = strip_test_module(read_text("crates/minicoding-core/src/runtime/rt_checkpoint.rs"))
    record(
        "thirty_fourth_pass_derived_loopback_key_bwrap_parity_acp_lifecycle_mask_diff_and_post_compact_rewind",
        "fn resolve_derived_api_key<" in prov_setup_34
        and "MAX_IDENTITY_BYTES" in prov_setup_34
        and "read_file_bounded_utf8(" in prov_setup_34
        and "/var/run/docker.sock" in bwrap_34
        and '".venv/bin"' in bwrap_34
        and '"node_modules/.bin"' in bwrap_34
        and "struct AcpShutdownGuard" in acp_34
        and "cancel_if_loaded(" in acp_34
        and "mgr.cancel(" not in acp_34
        and "meta.is_dir()" in acp_h_34
        and "cancel_if_loaded(" in acp_h_34
        and "Anthropic" not in router_34
        and "crate::util::unified_diff_header_lines(" in mask_34
        and "if self.compacted_through_message_id().is_some()" in rt_cp_34,
        "Invariant #143 failed: must isolate loopback keys & bound IDENTITY.md in provider_setup.rs, mask sockets & protect shims/IDE dirs in bwrap.rs, guard ACP shutdown/cancel_if_loaded/is_dir, clean router.rs docs, reuse unified_diff_header_lines in mask.rs, and guard post-compaction ConversationOnly rewind in rt_checkpoint.rs",
    )

    # 144. Thirty-Fifth-Pass Desktop Config Secret-Ref & Write Lock, AppContainer Pipe Timeout Kill,
    # Shared Sync Pipe & UTF-8 Tail Helpers, Session Export Summary + `--redact` & Web Rewind/Undo Cache Sync:
    # - Add `CONFIG_WRITE_LOCK`, `ensure_not_symlink`, and `sanitize_config_api_key` (preserve `env:VAR`, strip plaintext
    #   across provider/small/fallbacks/roles) in `minicoding-desktop/src/config.rs`;
    # - Kill AppContainer process handle + abort pipe tasks on `PIPE_DRAIN_GRACE` timeout in `shell/run.rs` and `git/apply.rs`;
    # - Export single-source `read_std_pipe_capped` & `trim_incomplete_utf8_tail_len` in `minicoding-core/src/util/mod.rs`
    #   and delegate from `shell/run.rs`, `git/apply.rs`, `review.rs`, `workspace.rs`, and `interactive.rs`;
    # - Preserve session summary & add `--redact` (`redact_messages_for_export`) in `cli/commands/session_cmd.rs`;
    # - Invalidate `["context", sessionId]` and `["workspace"]` on undo/rewind/redo-rewind in `useTurnControl.ts`.
    util_mod_35 = strip_test_module(read_text("crates/minicoding-core/src/util/mod.rs"))
    desktop_cfg_35 = strip_test_module(read_text("crates/minicoding-desktop/src/config.rs"))
    shell_run_35 = strip_test_module(read_text("crates/minicoding-tools/src/shell/run.rs"))
    git_apply_35 = strip_test_module(read_text("crates/minicoding-tools/src/git/apply.rs"))
    review_35 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/review.rs"))
    workspace_35 = strip_test_module(read_text("crates/minicoding-app/src/server/workspace.rs"))
    interactive_35 = strip_test_module(read_text("crates/minicoding-app/src/cli/session/interactive.rs"))
    sess_cmd_35 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/session_cmd.rs"))
    turn_ctrl_35 = read_text("crates/minicoding-web/src/hooks/useTurnControl.ts")
    exec_35 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/exec.rs"))
    record(
        "thirty_fifth_pass_desktop_env_ref_lock_shared_std_pipe_utf8_tail_export_redact_and_web_rewind_cache",
        "pub fn read_std_pipe_capped<" in util_mod_35
        and "pub fn trim_incomplete_utf8_tail_len(" in util_mod_35
        and "static CONFIG_WRITE_LOCK" in desktop_cfg_35
        and "fn sanitize_config_api_key(" in desktop_cfg_35
        and "ensure_not_symlink(" in desktop_cfg_35
        and "util::read_std_pipe_capped(" in shell_run_35
        and "util::trim_incomplete_utf8_tail_len(" in shell_run_35
        and "out_task.abort();" in shell_run_35
        and "util::read_std_pipe_capped(" in git_apply_35
        and "util::read_std_pipe_capped(" in review_35
        and "util::trim_incomplete_utf8_tail_len(" in workspace_35
        and "util::trim_incomplete_utf8_tail_len(" in interactive_35
        and "fn redact_messages_for_export(" in sess_cmd_35
        and "redact: bool" in sess_cmd_35
        and 'queryKey: ["workspace"]' in turn_ctrl_35
        and turn_ctrl_35.count('queryKey: ["context", sessionId]') >= 4
        and "anthropic" not in exec_35.lower(),
        "Invariant #144 failed: must guard desktop config writes & preserve env:VAR, kill timed-out AppContainer pipes, deduplicate read_std_pipe_capped & trim_incomplete_utf8_tail_len across core/tools/app, add --redact + real summary in session export, invalidate context & workspace caches on undo/rewind/redo-rewind, and clean legacy provider wording in exec.rs",
    )

    # 145. Thirty-Sixth-Pass ACP Embedded Context Escape, Shared XML Attr Sanitizer, Steering Attachment Parity,
    # O(N) Tool Result Ordering, Windows `fs.glob` Normalization, `lsp.diagnostics` Redact & Web Cost/Context Sync:
    # - Add single-source `sanitize_xml_attr` in `minicoding-core/src/util/mod.rs` reused by `acp_wire.rs`,
    #   `harness.rs`, and `rt_stream.rs`, and escape `</embedded_context>` case-insensitively in `acp_wire.rs`;
    # - Preserve multimodal attachments + offload loading to `spawn_blocking` in `rt_stream.rs::drain_steering_messages`
    #   and share `validate_send_message_body` between `send_message` and `steer_session` in `server/http.rs`;
    # - Replace O(N^2) linear scan with O(N) `HashMap` `call_order` in `runtime/dispatch.rs`;
    # - Normalize `\` in `fs/glob.rs` patterns, redact `lsp.diagnostics` output in `lsp/tools.rs`, and clean `/undo` help;
    # - Invalidate `["cost", sessionId]` and `["context", sessionId]` on `turn_end` (`useChat.ts`) & `["cost", sessionId]` on compact (`useTurnControl.ts`).
    util_mod_36 = strip_test_module(read_text("crates/minicoding-core/src/util/mod.rs"))
    acp_wire_36 = strip_test_module(read_text("crates/minicoding-app/src/server/acp_wire.rs"))
    harness_36 = strip_test_module(read_text("crates/minicoding-core/src/runtime/harness.rs"))
    rt_stream_36 = strip_test_module(read_text("crates/minicoding-core/src/runtime/rt_stream.rs"))
    dispatch_36 = strip_test_module(read_text("crates/minicoding-core/src/runtime/dispatch.rs"))
    http_36 = strip_test_module(read_text("crates/minicoding-app/src/server/http.rs"))
    fs_glob_36 = strip_test_module(read_text("crates/minicoding-tools/src/fs/glob.rs"))
    lsp_tools_36 = strip_test_module(read_text("crates/minicoding-tools/src/lsp/tools.rs"))
    slash_36 = strip_test_module(read_text("crates/minicoding-core/src/util/slash.rs"))
    use_chat_36 = read_text("crates/minicoding-web/src/hooks/useChat.ts")
    turn_ctrl_36 = read_text("crates/minicoding-web/src/hooks/useTurnControl.ts")
    record(
        "thirty_sixth_pass_acp_embed_escape_xml_attr_steering_parity_on_dispatch_glob_norm_lsp_redact_and_web_cost_sync",
        "pub fn sanitize_xml_attr(" in util_mod_36
        and 'escape_closing_tag_ci(&redacted, "</embedded_context>")' in acp_wire_36
        and "util::sanitize_xml_attr(" in acp_wire_36
        and "util::sanitize_xml_attr(" in harness_36
        and "util::sanitize_xml_attr(verify_cmd)" in rt_stream_36
        and "build_user_message_from_input(" in rt_stream_36
        and "let call_order:" in dispatch_36
        and "fn validate_send_message_body(" in http_36
        and "args.pattern.replace('\\\\', \"/\")" in fs_glob_36
        and "policy::redact(&rendered)" in lsp_tools_36
        and "优先内存账本" not in slash_36
        and 'queryKey: ["cost", sessionId]' in use_chat_36
        and 'queryKey: ["context", sessionId]' in use_chat_36
        and 'queryKey: ["cost", sessionId]' in turn_ctrl_36,
        "Invariant #145 failed: must share sanitize_xml_attr across acp_wire/harness/rt_stream, escape </embedded_context>, preserve attachments in steering & http steer_session, use O(N) call_order in dispatch.rs, normalize fs.glob backslash patterns, redact lsp.diagnostics, clean /undo help text, and invalidate cost/context queries on turn_end & compact",
    )

    # 146. Thirty-Seventh-Pass ProjectRules Parent-Dir Symlink + Cache Eviction, PolicyPersist Cache Eviction,
    # Remaining XML Attr Escaping, Bounded SymbolIndex & Legacy AutoMemory Reads & `actor.rs` Split:
    # - Check `.minicoding` parent dir `symlink_metadata`, use bounded reads, and evict stale caches on delete/invalid
    #   in `policy/project_rules.rs` and `policy/persist.rs`;
    # - Apply `sanitize_xml_attr` in `lsp/middleware.rs` (`<lsp_diagnostics>`) and `cli/session/interactive.rs` (`<file_ref>`);
    # - Use `read_file_bounded_utf8` in `symbol_index.rs::parse_cached_file` and clean stale `repo.symbol` doc wording;
    # - Enforce symlink + 512 KiB cap (`read_legacy_memory_file_safe`) on one-time legacy memory migration in `memory/auto.rs`;
    # - Split `runtime/actor.rs` tests into `runtime/actor_tests.rs` so every production `.rs` file stays under 880 LOC.
    proj_rules_37 = strip_test_module(read_text("crates/minicoding-core/src/policy/project_rules.rs"))
    persist_37 = strip_test_module(read_text("crates/minicoding-core/src/policy/persist.rs"))
    lsp_mw_37 = strip_test_module(read_text("crates/minicoding-tools/src/lsp/middleware.rs"))
    interactive_37 = strip_test_module(read_text("crates/minicoding-app/src/cli/session/interactive.rs"))
    sym_idx_37 = strip_test_module(read_text("crates/minicoding-tools/src/symbol_index.rs"))
    auto_mem_37 = strip_test_module(read_text("crates/minicoding-store/src/memory/auto.rs"))
    mem_inj_37 = strip_test_module(read_text("crates/minicoding-store/src/memory/inject.rs"))
    pdoc_inj_37 = strip_test_module(read_text("crates/minicoding-store/src/memory/project_doc/inject.rs"))
    worktree_37 = strip_test_module(read_text("crates/minicoding-tools/src/worktree.rs"))
    actor_loc_37 = len(read_text("crates/minicoding-core/src/runtime/actor.rs").splitlines())
    record(
        "thirty_seventh_pass_project_rules_parent_symlink_cache_evict_xml_attrs_bounded_index_legacy_mem_and_actor_split",
        "symlink_metadata(minicoding_dir.as_std_path())" in proj_rules_37
        and "evict_cached();" in proj_rules_37
        and "read_file_strict_bounded_utf8(" in proj_rules_37
        and "clear_cache();" in persist_37
        and "read_file_strict_bounded_utf8(" in persist_37
        and "util::sanitize_xml_attr(&path_str)" in lsp_mw_37
        and "util::sanitize_xml_attr(&path_ref)" in interactive_37
        and "util::read_file_bounded_utf8(" in sym_idx_37
        and "repo.symbol" not in sym_idx_37
        and "MAX_LEGACY_MEMORY_BYTES" in auto_mem_37
        and "async fn read_legacy_memory_file_safe(" in auto_mem_37
        and "util::escape_closing_tag_ci(" in mem_inj_37
        and "util::escape_closing_tag_ci(" in pdoc_inj_37
        and "symlink_metadata(minicoding_dir.as_std_path())" in worktree_37
        and "util::read_pipe_capped(" in worktree_37
        and "policy::redact(" in worktree_37
        and (REPO_ROOT / "crates/minicoding-core/src/runtime/actor_tests.rs").is_file()
        and actor_loc_37 < 800,
        "Invariant #146 failed: must guard .minicoding parent dir symlink & evict stale caches in project_rules.rs/persist.rs, sanitize XML attrs in lsp/middleware.rs & interactive.rs, bound symbol_index.rs & legacy auto.rs reads, use escape_closing_tag_ci in memory/project_doc inject.rs, harden worktree setup hook (parent symlink/bounded read/CREATE_NO_WINDOW/read_pipe_capped/redact), clean repo.symbol docs, and split actor.rs tests into actor_tests.rs",
    )

    # 147. Thirty-Eighth-Pass ACP `session/set_title` + `minicoding acp` Shortcut, CLI Help Parity,
    # Skill `symlink_metadata` + Bounded Read, ScopedRules Cache Eviction & Pipeline Comment Hygiene:
    # - Add ACP 2026-12 `session/set_title` (`sessionCapabilities.title`, unloaded & mid-turn rename) across
    #   `sqlite/mod.rs`, `server/session_mgr.rs`, `server/acp_handlers.rs`, and `server/acp.rs`;
    # - Add `minicoding acp` subcommand shortcut and update `--provider` CLI help to pure OpenAI stack in `bin/cli.rs` & `serve.rs`;
    # - Enforce `symlink_metadata` + `(mtime, len)` + `read_file_bounded_utf8` in `skills/mod.rs`, evict deleted/empty
    #   rule dirs in `scoped_rules.rs`, and clean stale `Anthropic` comments in `prompt/pipeline.rs`.
    cli_bin_38 = strip_test_module(read_text("crates/minicoding-app/src/bin/cli.rs"))
    serve_38 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/serve.rs"))
    sqlite_38 = strip_test_module(read_text("crates/minicoding-store/src/sqlite/traits.rs"))
    sess_mgr_38 = strip_test_module(read_text("crates/minicoding-app/src/server/session_mgr.rs"))
    acp_38 = strip_test_module(read_text("crates/minicoding-app/src/server/acp.rs"))
    acp_h_38 = strip_test_module(read_text("crates/minicoding-app/src/server/acp_handlers.rs"))
    skills_38 = strip_test_module(read_text("crates/minicoding-store/src/memory/skills/mod.rs"))
    scoped_38 = strip_test_module(read_text("crates/minicoding-core/src/prompt/contributors/scoped_rules.rs"))
    pipeline_38 = strip_test_module(read_text("crates/minicoding-core/src/prompt/pipeline.rs"))
    record(
        "thirty_eighth_pass_acp_set_title_shortcut_cli_help_ci_inject_worktree_and_skill_scoped_cache_hygiene",
        '#[command(name = "acp")]' in cli_bin_38
        and "anthropic" not in cli_bin_38.lower()
        and "pub async fn run_serve_acp_command(" in serve_38
        and "pub fn set_session_title_sync(" in sqlite_38
        and "pub async fn set_session_title(" in sess_mgr_38
        and '"session/set_title"' in acp_38
        and "async fn handle_set_title(" in acp_h_38
        and '"title": {}' in acp_h_38
        and "util::read_file_strict_bounded_utf8(" in skills_38
        and "symlink_metadata(dir.join(SKILL_FILE)" in skills_38
        and "fn evict_rules_cache_dir(" in scoped_38
        and "Anthropic" not in pipeline_38,
        "Invariant #147 failed: must wire ACP session/set_title + minicoding acp shortcut, fix cli.rs --provider help, enforce symlink_metadata + bounded read in skills/mod.rs, evict deleted rule dirs in scoped_rules.rs, and clean stale Anthropic wording in prompt/pipeline.rs",
    )

    # 148. Thirty-Ninth-Pass `fs.grep` Fast Binary Skip + Bounded Read, `ScriptHook` Drain-Timeout `killpg`,
    # SQLite `title_locked`, ACP `usage_update` + `session_info_update` & `GET /models` Live Probe (`models probe`):
    # - Skip NUL-containing binary files on first 512 bytes & cap reads via `File::take` in `fs/grep.rs`;
    # - Call `kill_process_group` on stdout/stderr drain timeout in `hooks/engine/script.rs`;
    # - Add `title_locked` column & migration in `sqlite/mod.rs` and protect locked titles from `update_summary` in `sqlite/traits.rs`;
    # - Emit ACP 2026 `usage_update` (`session/load`, `session/prompt`) & `session_info_update` (`session/set_title`) in `acp_wire.rs`/`acp_handlers.rs`/`acp.rs`;
    # - Add `probe_openai_models` (bounded 2 MiB, redirect SSRF + remote-to-loopback guard, symlink-safe `models.json`) and `minicoding models probe`.
    grep_39 = strip_test_module(read_text("crates/minicoding-tools/src/fs/grep.rs"))
    script_39 = strip_test_module(read_text("crates/minicoding-core/src/hooks/engine/script.rs"))
    sqlite_mod_39 = strip_test_module(read_text("crates/minicoding-store/src/sqlite/mod.rs"))
    sqlite_traits_39 = strip_test_module(read_text("crates/minicoding-store/src/sqlite/traits.rs"))
    acp_wire_39 = strip_test_module(read_text("crates/minicoding-app/src/server/acp_wire.rs"))
    acp_h_39 = strip_test_module(read_text("crates/minicoding-app/src/server/acp_handlers.rs"))
    acp_39 = strip_test_module(read_text("crates/minicoding-app/src/server/acp.rs"))
    cat_sync_39 = strip_test_module(read_text("crates/minicoding-providers/src/catalog_sync.rs"))
    models_cmd_39 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/models.rs"))
    record(
        "thirty_ninth_pass_grep_binary_skip_hook_drain_killpg_title_locked_acp_usage_and_models_probe",
        "fn read_text_file_bounded_skip_binary(" in grep_39
        and "probe[..first_n].contains(&0)" in grep_39
        and script_39.count("kill_process_group(pid, name);") >= 3
        and "title_locked" in sqlite_mod_39
        and "title_locked = 1" in sqlite_traits_39
        and "title_locked = 0" in sqlite_traits_39
        and "fn build_acp_usage_update(" in acp_wire_39
        and "fn build_acp_session_info_update(" in acp_wire_39
        and "build_acp_session_info_update(" in acp_h_39
        and "build_acp_usage_update(" in acp_h_39
        and "build_acp_usage_update(" in acp_39
        and "pub async fn probe_openai_models(" in cat_sync_39
        and "refusing to overwrite symlink models.json" in cat_sync_39
        and "refusing redirect from remote host to loopback" in cat_sync_39
        and "ModelsAction::Probe" in models_cmd_39,
        "Invariant #148 failed: must fast-skip binary files + bound reads in fs/grep.rs, killpg on hook pipe drain timeout, enforce SQLite title_locked, emit ACP usage_update & session_info_update, guard models.json symlinks + remote-to-loopback redirects in catalog_sync.rs, and expose `minicoding models probe`",
    )

    # 149. Fortieth-Pass Windows Suspended+NoWindow Sandbox Fix, ScriptHook AppContainer Parity,
    # Control-API 409 Rewind Mapping, Init Live `/models` Selection, Skill Listing Size Check & `background.rs` Split:
    # - Combine `CREATE_SUSPENDED | CREATE_NO_WINDOW` in `minicoding-sandbox/src/windows.rs::apply` so Windows
    #   sandboxed commands keep both suspended-start hardening and zero console flash;
    # - Remove post-apply `creation_flags` overwrite (fixing Windows `CREATE_SUSPENDED` clobber) and wire
    #   `driver.spawn_sandboxed` (`run_sandboxed_script_hook`) in `hooks/engine/script.rs`;
    # - Deduplicate `creation_flags` in `git/apply.rs`;
    # - Map post-compaction `ConversationOnly` rewind errors to HTTP 409 Conflict in `server/control_api.rs`;
    # - Wire 2s best-effort `probe_openai_models` (`probe_models_best_effort` / `resolve_probed_model_choice`)
    #   into interactive `minicoding init` (`cli/commands/init.rs`);
    # - Cache `(SkillInfo, len)` in `DiskSkillStore::list_skills` (`skills/mod.rs`) and split `shell/background.rs`
    #   tests into `shell/background_tests.rs` (< 650 LOC).
    win_sb_40 = strip_test_module(read_text("crates/minicoding-sandbox/src/windows.rs"))
    script_40 = strip_test_module(read_text("crates/minicoding-core/src/hooks/engine/script.rs"))
    ctrl_40 = strip_test_module(read_text("crates/minicoding-app/src/server/control_api.rs"))
    init_40 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/init.rs"))
    skills_40 = strip_test_module(read_text("crates/minicoding-store/src/memory/skills/mod.rs"))
    bg_loc_40 = len(read_text("crates/minicoding-tools/src/shell/background.rs").splitlines())
    record(
        "fortieth_pass_win_suspended_no_window_script_appcontainer_init_probe_409_rewind_skill_len_and_bg_split",
        "CREATE_SUSPENDED | CREATE_NO_WINDOW" in win_sb_40
        and "driver_bg.spawn_sandboxed(&policy_bg, &spec)" in script_40
        and "async fn run_sandboxed_script_hook(" in script_40
        and script_40.count("creation_flags(0x0800_0000)") == 1
        and "无法仅回溯" in ctrl_40
        and "fn probe_models_best_effort(" in init_40
        and "fn resolve_probed_model_choice(" in init_40
        and "m.len() == *expected_len" in skills_40
        and (REPO_ROOT / "crates/minicoding-tools/src/shell/background_tests.rs").is_file()
        and bg_loc_40 < 650,
        "Invariant #149 failed: must combine CREATE_SUSPENDED | CREATE_NO_WINDOW in windows.rs, fix post-apply creation_flags overwrite & wire spawn_sandboxed in script.rs, map post-compact rewind to 409 in control_api.rs, probe live /models in init.rs, validate SKILL.md byte len in list_skills, and split shell/background.rs tests into background_tests.rs",
    )

    # 150. Forty-First-Pass Safe Config Loading, Single-Source Loopback Key Resolver, Session Rename Parity
    # (Storage/Runtime/HTTP/CLI `/rename`), Same-Origin `POST /config/probe-models` + Web `SetupDialog` Probe,
    # Single-Thread AppContainer Pipe Reader & ACP `session/load` Test Alignment:
    # - Enforce symlink + 256 KiB cap (`read_config_file_safe`) and LKG symlink refusal in `core/src/config.rs::load_config`;
    # - Centralize loopback cloud-key & keyring isolation in `sdk/cred.rs::resolve_effective_api_key` used by `serve.rs`,
    #   `models.rs`, and `server/control_api.rs`;
    # - Wire `Storage::set_title` -> `SqliteStore::set_title` -> `Runtime::set_session_title` -> CLI `/rename` & HTTP `POST /sessions/{id}/title`;
    # - Expose `POST /config/probe-models` with strict `same_url_origin` credential guard and wire into Web `SetupDialog.tsx`;
    # - Replace per-chunk `tokio::fs::File::from_std` with single `spawn_blocking` `read_std_capped_to_buffer` in `shell/background.rs`.
    core_cfg_41 = strip_test_module(read_text("crates/minicoding-core/src/config.rs"))
    sdk_cred_41 = strip_test_module(read_text("crates/minicoding-app/src/sdk/cred.rs"))
    serve_41 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/serve.rs"))
    models_41 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/models.rs"))
    ctrl_41 = strip_test_module(read_text("crates/minicoding-app/src/server/control_api.rs"))
    http_41 = strip_test_module(read_text("crates/minicoding-app/src/server/http.rs"))
    rt_41 = strip_test_module(read_text("crates/minicoding-core/src/runtime/rt.rs"))
    interactive_41 = strip_test_module(read_text("crates/minicoding-app/src/cli/session/interactive.rs"))
    shell_bg_41 = strip_test_module(read_text("crates/minicoding-tools/src/shell/background.rs"))
    setup_tsx_41 = read_text("crates/minicoding-web/src/components/setup/SetupDialog.tsx")
    record(
        "forty_first_pass_safe_config_load_single_loopback_key_rename_http_probe_models_and_bg_pipe_opt",
        "fn read_config_file_safe(" in core_cfg_41
        and "MAX_CONFIG_FILE_BYTES" in core_cfg_41
        and "pub fn resolve_effective_api_key(" in sdk_cred_41
        and "sdk::cred::resolve_effective_api_key(" in serve_41
        and "sdk::cred::resolve_effective_api_key(" in models_41
        and "fn same_url_origin(" in ctrl_41
        and "pub async fn set_session_title(" in ctrl_41
        and "pub async fn probe_models(" in ctrl_41
        and '"/sessions/{id}/title"' in http_41
        and '"/config/probe-models"' in http_41
        and "pub async fn set_session_title(" in rt_41
        and 'if name == "rename"' in interactive_41
        and "fn read_std_capped_to_buffer<" in shell_bg_41
        and "tokio::fs::File::from_std(" not in shell_bg_41
        and "useProbeModels" in setup_tsx_41,
        "Invariant #150 failed: must guard config.toml/LKG symlinks & size cap in config.rs, centralize resolve_effective_api_key in sdk/cred.rs, wire session title rename across Runtime/HTTP/CLI, expose same-origin-guarded POST /config/probe-models into Web SetupDialog, and use single spawn_blocking read_std_capped_to_buffer in shell/background.rs",
    )

    # 151. Forty-Second-Pass Collision-Safe `tool_call_id` Sanitization, `exec.rs` TurnEnd Stream Drain,
    # Web Sidebar Inline Rename Wiring (`useSetSessionTitle`) & Provider Common Comment Hygiene:
    # - Track `used: HashSet<String>` and disambiguate colliding sanitized IDs (`disambiguate_sanitized_id`)
    #   in `providers/src/common/transform.rs`, and clean stale Anthropic/Gemini comments in `transform.rs` & `sse.rs`;
    # - Remove stale `# Panics` doc from `credential.rs::seed`;
    # - Break `render_task` on `Event::TurnEnd { .. }` and drain with 500ms grace timeout in `cli/commands/exec.rs`;
    # - Wire `useSetSessionTitle` into `Sidebar.tsx` (`handleRenameSession`) eliminating unused hook export.
    transform_42 = strip_test_module(read_text("crates/minicoding-providers/src/common/transform.rs"))
    sse_42 = strip_test_module(read_text("crates/minicoding-providers/src/common/sse.rs"))
    cred_42 = strip_test_module(read_text("crates/minicoding-providers/src/common/credential.rs"))
    exec_42 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/exec.rs"))
    sidebar_42 = read_text("crates/minicoding-web/src/components/layout/Sidebar.tsx")
    record(
        "forty_second_pass_tool_call_id_collision_guard_exec_stream_drain_sidebar_rename_and_provider_hygiene",
        "fn disambiguate_sanitized_id(" in transform_42
        and "let mut used: HashSet<String>" in transform_42
        and "Anthropic" not in transform_42
        and "Anthropic" not in sse_42
        and "# Panics" not in cred_42
        and "Ok(Event::TurnEnd { .. })" in exec_42
        and "Duration::from_millis(500)" in exec_42
        and "useSetSessionTitle" in sidebar_42
        and "handleRenameSession" in sidebar_42,
        "Invariant #151 failed: must prevent tool_call_id collisions in transform.rs, clean stale Anthropic/Panics docs in transform.rs/sse.rs/credential.rs, drain exec.rs render_task on TurnEnd before abort, and wire useSetSessionTitle into Sidebar.tsx",
    )

    # 152. Forty-Third-Pass MCP Redacted Transport Summary + Scope Validation + Bounded Config/Choices Reads,
    # `exec --output json --review` Single-JSON Contract & Skill Root Dir Entry-Count Cache:
    # - Redact `mcp list` transport args/URL userinfo/query params (`redact_url_credentials` + `policy::redact`),
    #   validate `McpScope::Project` in `ensure_project_scope_server`, deduplicate `load_all_configs`, and fix
    #   JSON config docs in `cli/commands/mcp.rs`;
    # - Close TOCTOU OOM windows via `read_file_bounded_utf8` in `mcp/config.rs` and `mcp/approval.rs`;
    # - Extract `execute_review_sensor` in `review.rs` and embed `review` / `review_exit_code` into the single
    #   stdout JSON object in `exec.rs` when `OutputFormat::Json` is combined with `--review` / `verify.review_diff`;
    # - Track per-root direct entry counts in `DiskSkillStore::list_skills` (`skills/mod.rs`).
    mcp_cmd_43 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/mcp.rs"))
    mcp_cfg_43 = strip_test_module(read_text("crates/minicoding-tools/src/mcp/config.rs"))
    mcp_app_43 = strip_test_module(read_text("crates/minicoding-tools/src/mcp/approval.rs"))
    review_43 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/review.rs"))
    exec_43 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/exec.rs"))
    skills_43 = strip_test_module(read_text("crates/minicoding-store/src/memory/skills/mod.rs"))
    record(
        "forty_third_pass_mcp_redacted_summary_scope_bounded_reads_exec_json_review_and_skill_root_count",
        "fn ensure_project_scope_server(" in mcp_cmd_43
        and "fn redact_url_credentials(" in mcp_cmd_43
        and "minicoding_core::policy::redact(&raw)" in mcp_cmd_43
        and "配置格式（JSON）" in mcp_cmd_43
        and mcp_cmd_43.count("load_all_configs(") == 1
        and "util::read_file_strict_bounded_utf8(" in mcp_cfg_43
        and "util::read_file_strict_bounded_utf8(" in mcp_app_43
        and "pub fn execute_review_sensor(" in review_43
        and "execute_review_sensor(" in exec_43
        and '"review_exit_code"' in exec_43
        and "root_counts" in skills_43,
        "Invariant #152 failed: must redact mcp list transport summary, enforce project scope & single config load in mcp.rs, bound reads in mcp/config.rs & approval.rs, keep exec --output json --review single-JSON via execute_review_sensor, and track root entry counts in DiskSkillStore::list_skills",
    )

    # 153. Forty-Fourth-Pass Builder Loopback Cloud-Key Stripping (Clap Env), Pre-Decode MCP Image/Audio Cap,
    # Symlink-Safe Legacy Memory Removal, Pure-OpenAI Doc Hygiene & `script.rs` Split:
    # - Route `sdk/builder.rs::inner_build_runtime` API-key override through `sdk::cred::resolve_effective_api_key`
    #   so clap-inherited `OPENAI_API_KEY` is never leaked to loopback `--api-base` or loopback `reviewer` roles;
    # - Reject oversized MCP Base64 images before `base64_decode` (`MAX_MCP_IMAGE_BASE64_BYTES`) and compute audio
    #   size in O(1) via `estimate_base64_decoded_len` without decoding in `mcp/client/security.rs`;
    # - Guard legacy `long_term.md` deletion with `symlink_metadata` in `cli/commands/memory_cmd.rs`;
    # - Clean stale `anthropic`/`ollama` doc wording in `sdk/builder.rs` & `server/runtime_builder.rs`;
    # - Split `hooks/engine/script.rs` inline tests into `hooks/engine/script_tests.rs` (< 600 LOC).
    builder_44 = strip_test_module(read_text("crates/minicoding-app/src/sdk/builder.rs"))
    rt_builder_44 = strip_test_module(read_text("crates/minicoding-app/src/server/runtime_builder.rs"))
    mcp_sec_44 = strip_test_module(read_text("crates/minicoding-tools/src/mcp/client/security.rs"))
    mem_cmd_44 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/memory_cmd.rs"))
    script_loc_44 = len(read_text("crates/minicoding-core/src/hooks/engine/script.rs").splitlines())
    record(
        "forty_fourth_pass_builder_loopback_key_predecode_mcp_image_cap_mem_symlink_and_script_split",
        "super::cred::resolve_effective_api_key(" in builder_44
        and "anthropic" not in builder_44.lower()
        and "anthropic" not in rt_builder_44.lower()
        and "MAX_MCP_IMAGE_BASE64_BYTES" in mcp_sec_44
        and "fn estimate_base64_decoded_len(" in mcp_sec_44
        and "symlink_metadata(legacy_path.as_std_path())" in mem_cmd_44
        and (REPO_ROOT / "crates/minicoding-core/src/hooks/engine/script_tests.rs").is_file()
        and script_loc_44 < 600,
        "Invariant #153 failed: must route sdk/builder.rs API key through resolve_effective_api_key, clean stale anthropic docs in builder/runtime_builder, cap MCP image Base64 before decoding + O(1) audio len in security.rs, guard memory_cmd.rs legacy deletion with symlink_metadata, and split script.rs tests into script_tests.rs",
    )

    # 154. Forty-Fifth-Pass Case-Insensitive L2 Compaction Boundary Escape, Desktop Panic Redaction + Exec Exts,
    # Symlink-Safe Bounded Legacy JSONL & `fs.read`, Export Summary Rendering, `web.fetch` UTF-8 Tail & `rt_turn` Dedup:
    # - Delegate `escape_boundary` to `crate::util::escape_closing_tag_ci` in `compress/fallback.rs` (C-05);
    # - Redact panic payload & refuse symlink overwrite in `desktop/src/main.rs::write_panic_to_file`, and expand
    #   `BLOCKED_EXEC_EXTS` with `.hta`/`.reg`/`.msc`/`.jar`/`.cpl`/`.desktop`/`.url`/`.pyw`;
    # - Guard `legacy_jsonl.rs` reads via `read_legacy_file_safe` (symlink rejection + 64 MiB bounded read) and
    #   bound `fs/read.rs` via `read_file_bytes_bounded` (closing metadata-to-read TOCTOU OOM window, C-07);
    # - Render `meta.summary` in `store/src/export.rs::export_session_md`;
    # - Trim incomplete UTF-8 tail on capped `web/fetch.rs` bodies via `trim_incomplete_utf8_tail_len`;
    # - Remove duplicate `self.redo_order.lock().clear()` in `runtime/rt_turn.rs`.
    fallback_45 = strip_test_module(read_text("crates/minicoding-core/src/context/engine/compress/fallback.rs"))
    desktop_main_45 = strip_test_module(read_text("crates/minicoding-desktop/src/main.rs"))
    legacy_45 = strip_test_module(read_text("crates/minicoding-store/src/legacy_jsonl.rs"))
    export_45 = strip_test_module(read_text("crates/minicoding-store/src/export.rs"))
    fetch_45 = strip_test_module(read_text("crates/minicoding-tools/src/web/fetch.rs"))
    fs_read_45 = strip_test_module(read_text("crates/minicoding-tools/src/fs/read.rs"))
    rt_turn_45 = strip_test_module(read_text("crates/minicoding-core/src/runtime/rt_turn.rs"))
    record(
        "forty_fifth_pass_ci_compaction_escape_desktop_panic_redact_bounded_legacy_fs_read_export_summary_and_fetch_utf8",
        "crate::util::escape_closing_tag_ci(" in fallback_45
        and "minicoding_core::policy::redact(payload)" in desktop_main_45
        and "symlink_metadata(&log_path)" in desktop_main_45
        and '"hta"' in desktop_main_45
        and '"desktop"' in desktop_main_45
        and "fn read_legacy_file_safe(" in legacy_45
        and "MAX_LEGACY_FILE_BYTES" in legacy_45
        and "std::fs::read_to_string(" not in legacy_45
        and "- Summary: {clean_summary}" in export_45
        and "util::trim_incomplete_utf8_tail_len(&body, capped)" in fetch_45
        and "async fn read_file_bytes_bounded(" in fs_read_45
        and "tokio::fs::read(&path)" not in fs_read_45
        and rt_turn_45.count("self.redo_order") == 1,
        "Invariant #154 failed: must use escape_closing_tag_ci in compress/fallback.rs, redact panic log + expand BLOCKED_EXEC_EXTS in desktop/main.rs, bound reads in legacy_jsonl.rs & fs/read.rs, render meta.summary in export.rs, trim UTF-8 tail in web/fetch.rs, and deduplicate redo_order.clear() in rt_turn.rs",
    )

    # 155. Forty-Sixth-Pass Symlink-Safe `fs.list`, Bounded `fs/mod.rs::read_editable_file` & `checkpoint.rs` State,
    # `git.diff` Drain Timeout + UTF-8 Tail, and `interactive_cmds.rs` Split (`!command` + `/handoff`):
    # - Switch `fs/list.rs` to `symlink_metadata` & check `is_symlink()` first in `entry_type_of` (C-03, size=0 for symlinks);
    # - Close metadata-to-read TOCTOU OOM window in `fs/mod.rs::read_editable_file` (`File::take`) and `checkpoint.rs::load_persisted_state`
    #   (`read_file_bounded_utf8`), plus refuse symlink overwrite in `checkpoint.rs::save_persisted_state`;
    # - Bound `git/diff.rs` pipe drains (2s timeout + abort) and trim incomplete UTF-8 tails on capped output;
    # - Split CLI REPL command handlers into `cli/session/interactive_cmds.rs` (bringing `interactive.rs` < 790 LOC)
    #   and add zero-token `!<cmd>` shell passthrough + symlink-safe `/handoff [topic]` (`.minicoding/handoff/<topic>.md`).
    fs_list_46 = strip_test_module(read_text("crates/minicoding-tools/src/fs/list.rs"))
    fs_mod_46 = strip_test_module(read_text("crates/minicoding-tools/src/fs/mod.rs"))
    cp_46 = strip_test_module(read_text("crates/minicoding-store/src/checkpoint.rs"))
    git_diff_46 = strip_test_module(read_text("crates/minicoding-tools/src/git/diff.rs"))
    interactive_46 = strip_test_module(read_text("crates/minicoding-app/src/cli/session/interactive.rs"))
    interactive_cmds_46 = strip_test_module(read_text("crates/minicoding-app/src/cli/session/interactive_cmds.rs"))
    interactive_loc_46 = len(read_text("crates/minicoding-app/src/cli/session/interactive.rs").splitlines())
    record(
        "forty_sixth_pass_fs_list_symlink_bounded_edit_checkpoint_git_diff_drain_and_interactive_cmds_split",
        "tokio::fs::symlink_metadata(entry.path())" in fs_list_46
        and "std::fs::symlink_metadata(entry.path())" in fs_list_46
        and "if ft.is_symlink()" in fs_list_46
        and "file.take(limit)" in fs_mod_46
        and "tokio::fs::read_to_string(" not in fs_mod_46
        and "util::read_file_strict_bounded_utf8(" in cp_46
        and "refusing to overwrite symlink shadow checkpoint index" in cp_46
        and "async fn drain_diff_pipe(" in git_diff_46
        and "util::trim_incomplete_utf8_tail_len(" in git_diff_46
        and "handle_bang_command(" in interactive_46
        and "handle_handoff_command(" in interactive_46
        and "fn sanitize_handoff_slug(" in interactive_cmds_46
        and interactive_loc_46 < 790,
        "Invariant #155 failed: must use symlink_metadata in fs/list.rs, bound read_editable_file in fs/mod.rs & load/save_persisted_state in checkpoint.rs, bound git.diff pipe drain + UTF-8 tail, and split interactive_cmds.rs with !<cmd> & /handoff",
    )

    # 156. Forty-Seventh-Pass Workspace-Wide Strict Bounded Reads (Zero Bare Production `fs::read(_to_string)`),
    # `<post_compact_context>` CI Closing-Tag Escape, `write_private` Symlink Guard, Sandbox `.idea`/`.mcp.json` Parity
    # & `lsp.symbols` Fallback Redaction:
    # - Add single-source `read_file_strict_bounded_utf8` & `read_file_strict_bounded_utf8_async` in `core/src/util/mod.rs`;
    # - Eliminate remaining bare production `std/tokio::fs::read(_to_string)` across `post_compact.rs`, `harness.rs`,
    #   `hot_config.rs`, `persist.rs`, `terminal.rs`, `project_doc/loader.rs`, `desktop/config.rs`, `sdk/cred.rs`,
    #   `cli/commands/init.rs`, `lsp/manager.rs`, `lsp/tools.rs`, `symbol_index_render.rs`, and `symbol_index.rs`;
    # - Escape `</post_compact_context>` case-insensitively in `post_compact.rs` (C-05);
    # - Reject symlinks in `write_private` (`core/src/util/fs_private.rs`) and align doc comments;
    # - Redact sensitive files in `lsp/tools.rs` fallback symbol extraction;
    # - Protect `.idea`/`.mcp.json` in `bwrap.rs` (skipping symlinks) and `.idea`/`.mcp.json`/`.venv/bin`/`venv/bin`/`node_modules/.bin` in `macos.rs` (plus fix stale tempfile doc comment).
    util_47 = strip_test_module(read_text("crates/minicoding-core/src/util/mod.rs"))
    fs_priv_47 = strip_test_module(read_text("crates/minicoding-core/src/util/fs_private.rs"))
    post_compact_47 = strip_test_module(read_text("crates/minicoding-core/src/context/engine/compress/post_compact.rs"))
    harness_47 = strip_test_module(read_text("crates/minicoding-core/src/runtime/harness.rs"))
    hot_cfg_47 = strip_test_module(read_text("crates/minicoding-core/src/runtime/hot_config.rs"))
    persist_47 = strip_test_module(read_text("crates/minicoding-core/src/policy/persist.rs"))
    terminal_47 = strip_test_module(read_text("crates/minicoding-core/src/util/terminal.rs"))
    loader_47 = strip_test_module(read_text("crates/minicoding-store/src/memory/project_doc/loader.rs"))
    desk_cfg_47 = strip_test_module(read_text("crates/minicoding-desktop/src/config.rs"))
    sdk_cred_47 = strip_test_module(read_text("crates/minicoding-app/src/sdk/cred.rs"))
    init_47 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/init.rs"))
    lsp_mgr_47 = strip_test_module(read_text("crates/minicoding-tools/src/lsp/manager.rs"))
    lsp_tools_47 = strip_test_module(read_text("crates/minicoding-tools/src/lsp/tools.rs"))
    sym_ren_47 = strip_test_module(read_text("crates/minicoding-tools/src/symbol_index_render.rs"))
    sym_idx_47 = strip_test_module(read_text("crates/minicoding-tools/src/symbol_index.rs"))
    bwrap_47 = strip_test_module(read_text("crates/minicoding-sandbox/src/bwrap.rs"))
    macos_47 = strip_test_module(read_text("crates/minicoding-sandbox/src/macos.rs"))
    record(
        "forty_seventh_pass_strict_bounded_reads_post_compact_escape_write_private_symlink_and_sandbox_parity",
        "pub fn read_file_strict_bounded_utf8(" in util_47
        and "pub async fn read_file_strict_bounded_utf8_async(" in util_47
        and "refusing to write symlink private file" in fs_priv_47
        and 'escape_closing_tag_ci(&sections.join("\\n\\n"), "</post_compact_context>")' in post_compact_47
        and "read_file_strict_bounded_utf8_async(" in post_compact_47
        and "file.take(limit)" in harness_47
        and "read_file_bounded_utf8(" in harness_47
        and "read_file_strict_bounded_utf8_async(" in hot_cfg_47
        and "std::fs::read_to_string(" not in persist_47
        and "MAX_INPUT_HISTORY_BYTES" in terminal_47
        and "read_file_strict_bounded_utf8(" in loader_47
        and "read_file_strict_bounded_utf8_async(" in loader_47
        and "read_file_strict_bounded_utf8(" in desk_cfg_47
        and "read_file_strict_bounded_utf8(" in sdk_cred_47
        and "read_file_strict_bounded_utf8(" in init_47
        and "read_file_strict_bounded_utf8_async(" in lsp_mgr_47
        and "policy::redact(&raw)" in lsp_tools_47
        and "read_file_strict_bounded_utf8(" in sym_ren_47
        and "read_file_strict_bounded_utf8(" in sym_idx_47
        and '".idea"' in bwrap_47
        and '".mcp.json"' in bwrap_47
        and "symlink_metadata(&p)" in bwrap_47
        and '".idea"' in macos_47
        and '".mcp.json"' in macos_47
        and '"node_modules/.bin"' in macos_47,
        "Invariant #156 failed: must add strict bounded sync/async UTF-8 readers, eliminate bare production fs::read(_to_string) across core/store/app/desktop/tools, escape </post_compact_context>, guard symlinks in write_private, redact lsp.symbols fallback, and align .idea/.mcp.json/shims in bwrap.rs & macos.rs",
    )

    # 157. Forty-Eighth-Pass Cross-Origin Remote `api_base` Key Protection + `workdir.is_dir()`,
    # Race-Free `SessionManager::restore_session`, Multi-Step Rewind Anchor Preservation & Web Storage/MIME Hardening:
    # - Reuse `control_api::same_url_origin` in `http.rs::create_session` to forbid cross-origin remote `api_base`
    #   overrides (preventing server `api_key` & keyring exfiltration, C-04) and validate `workdir.is_dir()` via
    #   `http_guard::resolve_session_workdir` (keeping `http.rs` < 900 LOC);
    # - Add `insert_session_checked` in `session_mgr.rs` so concurrent restore losers exit early, pass snapshot
    #   `permission_mode` at runtime build time (zero duplicate `PermissionModeChanged` events), mark `title_generated`
    #   on manual rename, and clean stale `# Panics` docs in `session_mgr.rs` & `session_restore.rs`;
    # - Preserve all popped anchors (`Vec<usize>`) in `RedoConvOnlyEntry` (`rt.rs` / `rt_checkpoint.rs`);
    # - Wrap `saveWebSettings` in `try/catch` (`webSettings.ts`) and enforce safe raster MIME allowlist in `MessageBubble.tsx`.
    http_48 = strip_test_module(read_text("crates/minicoding-app/src/server/http.rs"))
    http_loc_48 = len(read_text("crates/minicoding-app/src/server/http.rs").splitlines())
    http_guard_48 = strip_test_module(read_text("crates/minicoding-app/src/server/http_guard.rs"))
    ctrl_48 = strip_test_module(read_text("crates/minicoding-app/src/server/control_api.rs"))
    sess_mgr_48 = strip_test_module(read_text("crates/minicoding-app/src/server/session_mgr.rs"))
    sess_res_48 = strip_test_module(read_text("crates/minicoding-app/src/server/session_restore.rs"))
    rt_48 = strip_test_module(read_text("crates/minicoding-core/src/runtime/rt.rs"))
    rt_cp_48 = strip_test_module(read_text("crates/minicoding-core/src/runtime/rt_checkpoint.rs"))
    web_settings_48 = read_text("crates/minicoding-web/src/stores/webSettings.ts")
    msg_bubble_48 = read_text("crates/minicoding-web/src/components/chat/MessageBubble.tsx")
    record(
        "forty_eighth_pass_http_cross_origin_key_guard_restore_race_multi_anchor_redo_and_web_mime_safety",
        "pub(super) fn same_url_origin(" in ctrl_48
        and "resolve_session_workdir(" in http_48
        and "pub(super) async fn resolve_session_workdir(" in http_guard_48
        and "!meta.is_dir()" in http_guard_48
        and "same_url_origin(custom_base, &default.api_base)" in http_48
        and http_loc_48 < 900
        and "fn insert_session_checked(" in sess_mgr_48
        and "if !inserted {" in sess_mgr_48
        and "# Panics" not in sess_mgr_48
        and "# Panics" not in sess_res_48
        and "(Vec<Message>, Vec<usize>, Option<String>)" in rt_48
        and ".extend(popped_anchors)" in rt_cp_48
        and "try {\n    localStorage.setItem(STORAGE_KEY" in web_settings_48
        and "SAFE_IMAGE_MIMES" in msg_bubble_48
        and "function AttachmentImages(" in msg_bubble_48,
        "Invariant #157 failed: must block cross-origin remote api_base & non-dir workdir in http.rs/http_guard.rs (<900 LOC), eliminate restore race/duplicate mode events/stale # Panics in session_mgr.rs, preserve multi-step popped anchors in rt_checkpoint.rs, wrap saveWebSettings in try/catch, and enforce raster MIME allowlist in MessageBubble.tsx",
    )

    # 158. Forty-Ninth-Pass Post-Restart SSE Durable Replay Continuity, Worktree Setup Hook Strict Read & Pipe Drain,
    # Deterministic `fs.glob` Early-Cap Truncation Flag & TUI `D` (`DenyAlways`) Permission Shortcut:
    # - Always route `after_seq > 0 && after_seq < seeded_durable` to `NeedsDurable` in `protocol/src/cursor.rs`
    #   even after new live events enter the ring buffer, and append `buffered_after(max_mapped)` in `session_mgr.rs::replay_after`;
    # - Switch `tools/src/worktree.rs` setup hook read to `read_file_strict_bounded_utf8`, bound stderr drain with
    #   2s timeout + `abort()`, redact git worktree/cherry-pick/merge stderr (C-04), and clean stale `NoopSubagentRunner` docs;
    # - Track `hit_cap` & deterministically sort results in `tools/src/fs/glob.rs`;
    # - Wire `d`/`D` -> `Decision::DenyAlways` in `app/src/tui/app.rs::handle_permission_key` and clean stale doc comment.
    cursor_49 = strip_test_module(read_text("crates/minicoding-protocol/src/cursor.rs"))
    sess_mgr_49 = strip_test_module(read_text("crates/minicoding-app/src/server/session_mgr.rs"))
    worktree_49 = strip_test_module(read_text("crates/minicoding-tools/src/worktree.rs"))
    fs_glob_49 = strip_test_module(read_text("crates/minicoding-tools/src/fs/glob.rs"))
    tui_app_49 = strip_test_module(read_text("crates/minicoding-app/src/tui/app.rs"))
    record(
        "forty_ninth_pass_cursor_post_restart_durable_worktree_strict_hook_glob_cap_and_tui_deny_always",
        "pub fn buffered_after(" in cursor_49
        and "if after_seq > 0 && after_seq < self.seeded_durable {" in cursor_49
        and "cursor.buffered_after(max_mapped)" in sess_mgr_49
        and "read_file_strict_bounded_utf8(" in worktree_49
        and "Duration::from_secs(2), &mut stderr_task" in worktree_49
        and worktree_49.count("minicoding_core::policy::redact(") >= 4
        and "matched_paths.sort();" in fs_glob_49
        and "result.metadata.truncated = hit_cap || truncated;" in fs_glob_49
        and "PromptOption::DenyAlways" in tui_app_49
        and "Decision::DenyAlways(" in tui_app_49,
        "Invariant #158 failed: must route post-restart cursor < seeded_durable to NeedsDurable + append buffered_after, harden worktree.rs setup hook with strict read/2s stderr timeout/git stderr redaction, sort & report early cap in fs/glob.rs, and wire d/D DenyAlways in tui/app.rs",
    )

    # 159. Fiftieth-Pass Landlock Canonical `TMPDIR` Containment, Strict Fail-Closed Policy/Config/Migration Reads
    # & `spill.read` Single-Oversized-Line Bounded Prefix:
    # - Canonicalize & reject symlinks/`..` on `TMPDIR` in `sandbox/src/linux.rs::resolve_safe_landlock_tmpdir`;
    # - Upgrade all 7 structured policy/config/migration parsers (`config.rs`, `project_rules.rs`, `persist.rs`,
    #   `mcp/config.rs`, `mcp/approval.rs`, `checkpoint.rs`, `legacy_jsonl.rs`) from truncating
    #   `read_file_bounded_utf8` to fail-closed `read_file_strict_bounded_utf8` (no silent rule/message truncation);
    # - Emit a UTF-8-safe bounded prefix (`append_truncated_single_line`) in `tool/spill.rs` when the first window
    #   line exceeds `byte_cap` instead of returning empty content.
    linux_50 = strip_test_module(read_text("crates/minicoding-sandbox/src/linux.rs"))
    config_50 = strip_test_module(read_text("crates/minicoding-core/src/config.rs"))
    proj_rules_50 = strip_test_module(read_text("crates/minicoding-core/src/policy/project_rules.rs"))
    persist_50 = strip_test_module(read_text("crates/minicoding-core/src/policy/persist.rs"))
    mcp_cfg_50 = strip_test_module(read_text("crates/minicoding-tools/src/mcp/config.rs"))
    mcp_app_50 = strip_test_module(read_text("crates/minicoding-tools/src/mcp/approval.rs"))
    cp_50 = strip_test_module(read_text("crates/minicoding-store/src/checkpoint.rs"))
    legacy_50 = strip_test_module(read_text("crates/minicoding-store/src/legacy_jsonl.rs"))
    spill_50 = strip_test_module(read_text("crates/minicoding-core/src/tool/spill.rs"))
    record(
        "fiftieth_pass_landlock_canonical_tmpdir_strict_policy_config_reads_and_spill_single_line_prefix",
        "fn resolve_safe_landlock_tmpdir(" in linux_50
        and "std::fs::symlink_metadata(p)" in linux_50
        and "std::fs::canonicalize(p)" in linux_50
        and "read_file_strict_bounded_utf8(" in config_50
        and "read_file_bounded_utf8(" not in config_50
        and "read_file_strict_bounded_utf8(" in proj_rules_50
        and "read_file_bounded_utf8(" not in proj_rules_50
        and "read_file_strict_bounded_utf8(" in persist_50
        and "read_file_bounded_utf8(" not in persist_50
        and "read_file_strict_bounded_utf8(" in mcp_cfg_50
        and "read_file_strict_bounded_utf8(" in mcp_app_50
        and "read_file_strict_bounded_utf8(" in cp_50
        and "read_file_strict_bounded_utf8(" in legacy_50
        and "fn append_truncated_single_line(" in spill_50
        and "trim_incomplete_utf8_tail_len(&line_buf, true)" in spill_50,
        "Invariant #159 failed: must canonicalize & reject symlinks/.. in linux.rs TMPDIR, use fail-closed read_file_strict_bounded_utf8 across all 7 policy/config/migration parsers, and emit bounded prefix for oversized first lines in spill.rs",
    )

    # 160. Fifty-First-Pass Bare-Wrapper Panic Fix, Wrapper-Aware Process-Sub Remote Exec & Trust-Handoff Shell Guard,
    # Read-Only Git Sensitive Path/Config Guard & Safe `HOME` Allowlist Bounds:
    # - Return `false` safely when `verb_idx >= lowered.len()` (e.g. bare `env` / `env FOO=1` / `timeout 5`) before
    #   slicing `verb_idx + 1`, move `process_sub_fetches_remote` after `strip_wrapper_prefix`, and block shell
    #   writes to `.mcp.json`/`.claude`/`.cursor`/`.idea` in `shell_ast/analyzer.rs`;
    # - Guard `is_harmless_git_command` (`shell_ast/analyzer_allow.rs`) against sensitive/outside paths (`HEAD:.env`,
    #   `.env`, `../outside`) and sensitive/wide `git config` reads (`--global --list`, `credential.*`, `insteadof`);
    # - Filter `home_read_allow_paths()` through `is_safe_home_allow_path` in `sandbox/src/hardening.rs` so
    #   misconfigured `CARGO_HOME=$HOME` / `GOPATH=/` can never re-expose `$HOME` or `/`.
    analyzer_51 = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/shell_ast/analyzer.rs"))
    allow_51 = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/shell_ast/analyzer_allow.rs"))
    hardening_51 = strip_test_module(read_text("crates/minicoding-sandbox/src/hardening.rs"))
    record(
        "fifty_first_pass_shell_ast_bare_wrapper_panic_process_sub_git_sensitive_and_home_allow_bounds",
        "if verb_idx >= lowered.len() {" in analyzer_51
        and "process_sub_fetches_remote(verb_base, &cmd.words[verb_idx + 1..])" in analyzer_51
        and '".mcp.json"' in analyzer_51
        and '".claude"' in analyzer_51
        and "fn git_arg_targets_outside_or_sensitive(" in allow_51
        and "fn git_config_key_is_sensitive(" in allow_51
        and "saw_wide_scope" in allow_51
        and "fn is_safe_home_allow_path(" in hardening_51
        and "is_safe_home_allow_path(&c, home.as_deref())" in hardening_51,
        "Invariant #160 failed: must guard verb_idx >= lowered.len() panic, check wrapped process_sub_fetches_remote + .mcp.json/.claude/.cursor/.idea in analyzer.rs, guard sensitive git paths/config in analyzer_allow.rs, and bound home_read_allow_paths via is_safe_home_allow_path in hardening.rs",
    )

    # 161. Fifty-Second-Pass Shell AST `${...}` & `case` Pattern Substitution Bypass Fixes,
    # Windows LPAC Explicit Threading & LSP Header-Count DoS Guard:
    # - Extract embedded `$(...)` / backticks and track nested braces/quotes inside `${...}` via
    #   `read_brace_expansion` in `shell_ast/lexer.rs` (blocking `echo ${x:-$(rm -rf /)}`);
    # - Preserve command/process substitutions inside `case` pattern lists in `shell_ast/parser.rs::parse_case`
    #   (blocking `case x in $(rm -rf /)) ... esac`);
    # - Add `spawn_in_appcontainer_with_lpac` in `windows_appcontainer.rs` and pass `self.lpac_enabled` from
    #   `windows.rs::spawn_sandboxed` so `WindowsJobDriver::with_lpac` matches actual execution;
    # - Cap LSP frame header lines (`MAX_HEADER_LINES = 64`) in `tools/src/lsp/transport.rs` (C-07).
    lexer_52 = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/shell_ast/lexer.rs"))
    parser_52 = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/shell_ast/parser.rs"))
    win_ac_52 = strip_test_module(read_text("crates/minicoding-sandbox/src/windows_appcontainer.rs"))
    win_sb_52 = strip_test_module(read_text("crates/minicoding-sandbox/src/windows.rs"))
    lsp_tx_52 = strip_test_module(read_text("crates/minicoding-tools/src/lsp/transport.rs"))
    record(
        "fifty_second_pass_shell_ast_brace_case_sub_bypass_win_lpac_thread_and_lsp_header_cap",
        "fn read_brace_expansion(" in lexer_52
        and "let mut pattern_words = Vec::new();" in parser_52
        and "pub fn spawn_in_appcontainer_with_lpac(" in win_ac_52
        and "spawn_in_appcontainer_with_lpac(" in win_sb_52
        and "self.lpac_enabled" in win_sb_52
        and "const MAX_HEADER_LINES: usize = 64;" in lsp_tx_52
        and "header_count > MAX_HEADER_LINES" in lsp_tx_52,
        "Invariant #161 failed: must extract substitutions in shell_ast/lexer.rs::read_brace_expansion & parser.rs::parse_case patterns, pass self.lpac_enabled via spawn_in_appcontainer_with_lpac in windows.rs, and cap LSP header lines in lsp/transport.rs",
    )

    # 162. Fifty-Third-Pass Unix Write-Verb Shim Protection, Complete `ollama` Cleanup & Archived RFCs/Synced Chinese Docs:
    # - Include `cp`/`ln`/`install`/`chmod`/`chown`/`touch` in `shell_ast/analyzer_tables.rs::WRITE_VERBS`;
    # - Ensure zero `ollama` references remain in production Rust code under `crates/` and in `cli/commands/init.rs`;
    # - Ensure historical `docs/rfcs/` is archived under `docs/archive/rfcs/` and active docs carry no stale
    #   `AnthropicProvider`, `ANTHROPIC_API_KEY`, or `repo.symbol` drift.
    tables_53 = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/shell_ast/analyzer_tables.rs"))
    init_53_full = read_text("crates/minicoding-app/src/cli/commands/init.rs")
    prod_ollama_hits = [
        p.relative_to(REPO_ROOT).as_posix()
        for p in sorted(CRATES_DIR.rglob("*.rs"))
        if "ollama" in strip_test_module(p.read_text(encoding="utf-8", errors="replace")).lower()
    ]
    arch_md_53 = read_text("docs/architecture.md")
    api_md_53 = read_text("docs/api.md")
    gs_md_53 = read_text("docs/getting-started.md")
    obs_md_53 = read_text("docs/observability.md")
    rules_md_53 = read_text("docs/rules.md")
    record(
        "fifty_third_pass_write_verbs_cp_ln_zero_ollama_and_synced_chinese_docs",
        '"cp"' in tables_53
        and '"ln"' in tables_53
        and '"install"' in tables_53
        and '"chmod"' in tables_53
        and "ollama" not in init_53_full.lower()
        and len(prod_ollama_hits) == 0
        and not (REPO_ROOT / "docs/rfcs").exists()
        and (REPO_ROOT / "docs/archive/rfcs/README.md").is_file()
        and "AnthropicProvider" not in arch_md_53
        and "repo.symbol" not in arch_md_53
        and "Anthropic" not in api_md_53
        and "ANTHROPIC_API_KEY" not in gs_md_53
        and "Anthropic" not in obs_md_53
        and "repo.symbol" not in rules_md_53,
        f"Invariant #162 failed: WRITE_VERBS must cover cp/ln/install/chmod, zero ollama references may remain in production Rust ({prod_ollama_hits}) or init.rs, docs/rfcs must be archived under docs/archive/rfcs, and active docs must be free of stale Anthropic/repo.symbol wording",
    )

    # 163. Fifty-Fourth-Pass `<hook_context>` Escape, `SKILL.md` Sandbox Tightening, Review Diff Timeout,
    # ReadOnly Task Progress Guard, SQLite Symlink Guard & Cache-Hit Ratio Metric Fix:
    # - Escape `</hook_context>` in `rt_stream.rs::append_hook_contexts_to_system` (C-05) and sanitize `<hook name>`
    #   via `util::sanitize_xml_attr` in `hooks/engine/registry.rs`;
    # - Forbid `external-sandbox` in declarative `SKILL.md` (`cli/commands/exec.rs::parse_skill_sandbox`, C-22);
    # - Enforce 30s hard timeout (`REVIEW_GIT_TIMEOUT`) + UTF-8 tail trim in `cli/commands/review.rs`;
    # - Skip writing `.minicoding/progress.md` under `SandboxPolicy::ReadOnly` in `task/{create,update}.rs`;
    # - Refuse symlink DBs & sidecars before open/chmod in `store/src/sqlite/mod.rs::SqliteStore::open`;
    # - Fix total-input denominator (`input_tokens.max(cache_read_tokens)`) in `metrics.rs::record_llm_cache_hit_ratio`.
    rt_stream_54 = strip_test_module(read_text("crates/minicoding-core/src/runtime/rt_stream.rs"))
    hook_reg_54 = strip_test_module(read_text("crates/minicoding-core/src/hooks/engine/registry.rs"))
    exec_54 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/exec.rs"))
    review_54 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/review.rs"))
    task_create_54 = strip_test_module(read_text("crates/minicoding-tools/src/task/create.rs"))
    task_update_54 = strip_test_module(read_text("crates/minicoding-tools/src/task/update.rs"))
    sqlite_54 = strip_test_module(read_text("crates/minicoding-store/src/sqlite/mod.rs"))
    metrics_54 = strip_test_module(read_text("crates/minicoding-core/src/metrics.rs"))
    record(
        "fifty_fourth_pass_hook_context_escape_skill_sandbox_review_timeout_readonly_task_sqlite_symlink_and_cache_metric",
        'escape_closing_tag_ci(c, "</hook_context>")' in rt_stream_54
        and "util::sanitize_xml_attr(&hook_name)" in hook_reg_54
        and '"external-sandbox" =>' not in exec_54
        and "const REVIEW_GIT_TIMEOUT:" in review_54
        and "trim_incomplete_utf8_tail_len(&stdout_buf, stream_capped)" in review_54
        and "SandboxPolicy::ReadOnly" in task_create_54
        and "SandboxPolicy::ReadOnly" in task_update_54
        and "refusing to open symlink sqlite database" in sqlite_54
        and "input_tokens.max(cache_read_tokens)" in metrics_54,
        "Invariant #163 failed: must escape </hook_context> in rt_stream.rs, use sanitize_xml_attr in hooks/registry.rs, reject external-sandbox in SKILL.md, enforce REVIEW_GIT_TIMEOUT + UTF-8 tail trim in review.rs, skip progress write under ReadOnly in task/{create,update}.rs, refuse symlink DB in sqlite/mod.rs, and fix cache hit ratio denominator in metrics.rs",
    )

    # 164. Fifty-Fifth-Pass Cross-Platform Bwrap Path Join, Session Export Tool-Call Input Redaction,
    # Hook Protocol Stderr Redaction & Desktop Panic Log/Stderr Redaction:
    # - Join nested bwrap read-only overlay paths segment-by-segment (`split('/').fold(...)`) in `sandbox/src/bwrap.rs`
    #   so Windows unit tests never fail on mixed `\`/`/` separators;
    # - Recursively redact `msg.tool_calls[*].input`, `ContentBlock::ToolUse(tc).input`, and `ToolContent::Json`
    #   in `cli/commands/session_cmd.rs::redact_messages_for_export` (C-04);
    # - Redact hook `stderr` in `hooks/engine/protocol.rs::map_exit_code` for both `EXIT_DENY` and non-zero errors (C-04);
    # - Redact panic payloads before `eprintln!` and `log::error!` in `minicoding-desktop/src/main.rs` (C-04).
    bwrap_55 = strip_test_module(read_text("crates/minicoding-sandbox/src/bwrap.rs"))
    sess_cmd_55 = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/session_cmd.rs"))
    hook_proto_55 = strip_test_module(read_text("crates/minicoding-core/src/hooks/engine/protocol.rs"))
    desk_main_55 = strip_test_module(read_text("crates/minicoding-desktop/src/main.rs"))
    record(
        "fifty_fifth_pass_bwrap_path_join_export_toolcall_redact_hook_stderr_redact_and_desktop_panic_log_redact",
        ".split('/')" in bwrap_55
        and "fn redact_json_value(" in sess_cmd_55
        and "for tc in &mut msg.tool_calls {" in sess_cmd_55
        and "ContentBlock::ToolUse(tc) => redact_json_value(&mut tc.input)" in sess_cmd_55
        and "minicoding_core::policy::redact(stderr.trim())" in hook_proto_55
        and "minicoding_core::policy::redact(stderr)" in hook_proto_55
        and "let safe_payload = minicoding_core::policy::redact(&payload);" in desk_main_55
        and 'log::error!("应用 panic: location={location}, payload={safe_payload}")' in desk_main_55,
        "Invariant #164 failed: must join bwrap overlay segments cross-platform, recursively redact tool_calls & ToolUse inputs in session_cmd.rs, redact hook stderr in hooks/engine/protocol.rs, and redact panic payloads before eprintln!/log::error! in desktop/main.rs",
    )

    # 165. Fifty-Sixth-Pass CircuitBreaker Zero-Cooldown Fix, Checkpoint Spoofing & Focus Boundary Guard,
    # Responses API `.done` Arguments Fallback & RFC 3986 `url::Url::join` Redirects:
    # - Fix `cooldown == Duration::ZERO` semantics in `compress/circuit_breaker.rs::cooldown_elapsed` so zero
    #   cooldown means permanent trip (never disabling the breaker);
    # - Restrict `split_previous_checkpoint` (`fallback.rs`) and `next_generation` (`summarize.rs`) strictly to
    #   `m.metadata.summarized == true` (blocking C-05 `[summarized` spoofing), and cap/escape `/compact <focus>`;
    # - Track `saw_args_for_index` and support `response.function_call_arguments.done` / `response.output_item.done`
    #   fallback without duplicating delta arguments in `providers/src/openai_responses.rs`;
    # - Add 15s `connect_timeout` and replace manual string redirect math with `url::Url::parse(base)?.join(...)`
    #   in `tools/src/web/fetch.rs`.
    cb_56 = strip_test_module(read_text("crates/minicoding-core/src/context/engine/compress/circuit_breaker.rs"))
    fb_56 = strip_test_module(read_text("crates/minicoding-core/src/context/engine/compress/fallback.rs"))
    sum_56 = strip_test_module(read_text("crates/minicoding-core/src/context/engine/compress/summarize.rs"))
    resp_56 = strip_test_module(read_text("crates/minicoding-providers/src/openai_responses.rs"))
    fetch_56 = strip_test_module(read_text("crates/minicoding-tools/src/web/fetch.rs"))
    record(
        "fifty_sixth_pass_cb_zero_cooldown_checkpoint_spoof_responses_done_args_and_rfc3986_redirect",
        "if self.cooldown.is_zero() {" in cb_56
        and "if m.metadata.summarized {" in fb_56
        and "const MAX_FOCUS_CHARS: usize = 512;" in fb_56
        and ".filter(|m| m.metadata.summarized)" in sum_56
        and "saw_args_for_index:" in resp_56
        and '"response.function_call_arguments.done"' in resp_56
        and '"response.output_item.done"' in resp_56
        and ".connect_timeout(std::time::Duration::from_secs(15))" in fetch_56
        and "url::Url::parse(base)" in fetch_56,
        "Invariant #165 failed: must fix cooldown==0 in circuit_breaker.rs, restrict previous_checkpoint/generation to metadata.summarized & escape focus in fallback.rs/summarize.rs, support .done tool arguments fallback in openai_responses.rs, and use connect_timeout + url::Url::join in web/fetch.rs",
    )

    # 166. Fifty-Seventh-Pass Stream Error Body Redaction & UTF-8 Trim, Bounded Retry Reason, HTTP 402 Failover,
    # Dangling-Symlink `assert_within_workdir` Guard, Cancellable/Redacted `McpToolWrapper` & Non-Empty `fs.multiedit`:
    # - Trim incomplete UTF-8 tail & redact upstream error bodies in `providers/src/common/stream_runner.rs` (C-04);
    # - Redact & cap `Event::LlmRetrying.reason` via `format_retry_reason` in `providers/src/common/retry.rs`;
    # - Include HTTP 402 (`LlmError::Client { status: 402, .. }`) in `FallbackProvider::is_retryable_failover`
    #   (`providers/src/common/router.rs`);
    # - Reject dangling symlinks inside `tools/src/util.rs::assert_within_workdir` (C-03);
    # - Honor `ctx.canceller` via `tokio::select!` and redact text/JSON outputs in `mcp/client/wrapper.rs` (C-04);
    # - Reject empty `edits: []` without touching disk in `tools/src/fs/multiedit.rs`.
    stream_runner_57 = strip_test_module(read_text("crates/minicoding-providers/src/common/stream_runner.rs"))
    retry_57 = strip_test_module(read_text("crates/minicoding-providers/src/common/retry.rs"))
    router_57 = strip_test_module(read_text("crates/minicoding-providers/src/common/router.rs"))
    tools_util_57 = strip_test_module(read_text("crates/minicoding-tools/src/util.rs"))
    mcp_wrap_57 = strip_test_module(read_text("crates/minicoding-tools/src/mcp/client/wrapper.rs"))
    multiedit_57 = strip_test_module(read_text("crates/minicoding-tools/src/fs/multiedit.rs"))
    record(
        "fifty_seventh_pass_stream_error_redact_402_failover_dangling_symlink_mcp_cancel_redact_and_empty_multiedit",
        "trim_incomplete_utf8_tail_len(&buf, truncated)" in stream_runner_57
        and "minicoding_core::policy::redact(&raw)" in stream_runner_57
        and "fn format_retry_reason(" in retry_57
        and "reason: format_retry_reason(&e)" in retry_57
        and "LlmError::Client { status: 402, .. }" in router_57
        and "path traverses dangling symlink" in tools_util_57
        and "canceller.cancelled()" in mcp_wrap_57
        and "minicoding_core::policy::redact(s)" in mcp_wrap_57
        and "if args.edits.is_empty()" in multiedit_57,
        "Invariant #166 failed: must redact & UTF-8 trim error bodies in stream_runner.rs, cap/redact retry reason in retry.rs, fail over on HTTP 402 in router.rs, block dangling symlinks in util::assert_within_workdir, cancel & redact MCP calls in wrapper.rs, and reject empty edits in multiedit.rs",
    )

    # 167. Fifty-Eighth-Pass Bounded/Deterministic `fs.grep`, Race-Free `init_event_stream`,
    # Large-File `fs.read` Cap Flag, Panic-Free `AutoMemory::new` & `data-model.md` Sync:
    # - Enforce 2 MiB regex NFA/DFA size limits (`RegexBuilder`), deterministic `.sort_by_file_path`, and early-cap
    #   `metadata.truncated` propagation in `tools/src/fs/grep.rs`;
    # - Hold `self.event_seq.lock().await` with double-checked `event_stream_initialized` in
    #   `core/src/runtime/sourcing.rs::init_event_stream` to eliminate concurrent `seq=1` PK races;
    # - Propagate `hit_byte_cap` into `result.metadata.truncated` in `tools/src/fs/read.rs::read_large_file_segment`;
    # - Return `Result` without `panic!` in `store/src/memory/auto.rs::AutoMemory::new` and remove obsolete
    #   `auto.md` export claims from `docs/data-model.md`.
    grep_58 = strip_test_module(read_text("crates/minicoding-tools/src/fs/grep.rs"))
    sourcing_58 = strip_test_module(read_text("crates/minicoding-core/src/runtime/sourcing.rs"))
    read_58 = strip_test_module(read_text("crates/minicoding-tools/src/fs/read.rs"))
    auto_58 = strip_test_module(read_text("crates/minicoding-store/src/memory/auto.rs"))
    data_model_58 = read_text("docs/data-model.md")
    record(
        "fifty_eighth_pass_grep_regex_cap_sort_sourcing_init_lock_read_cap_flag_auto_new_no_panic_and_doc_sync",
        "const MAX_GREP_REGEX_BYTES: usize = 2 * 1024 * 1024;" in grep_58
        and "regex::RegexBuilder::new(&args.pattern)" in grep_58
        and ".sort_by_file_path(" in grep_58
        and "result.metadata.truncated = hit_cap || truncated;" in grep_58
        and "let mut seq_guard = self.event_seq.lock().await;" in sourcing_58
        and "result.metadata.truncated = hit_byte_cap || truncated;" in read_58
        and "let sqlite = crate::SqliteStore::in_memory()" in auto_58
        and "导出只读 `auto.md`" not in data_model_58,
        "Invariant #167 failed: must bound compiled regex & sort paths & propagate truncation in fs/grep.rs, guard init_event_stream with event_seq lock in sourcing.rs, propagate hit_byte_cap in fs/read.rs, avoid panic in AutoMemory::new, and sync docs/data-model.md",
    )

    # 168. Fifty-Ninth-Pass `skill.read` Redact/Sanitize/Cap, Prompt `SkillContributor` Control/Backtick Sanitization,
    # Deterministic Strict `DiskSkillStore` & Sorted Recursive `fs.list`:
    # - Apply `policy::redact`, `util::sanitize_xml_attr`, `escape_closing_tag_ci`, and reserved-budget
    #   `truncate_output` in `tools/src/skills/mod.rs::SkillRead` (C-04/C-05/C-07);
    # - Sanitize `s.name` (control chars + backticks) and `when_to_use` (control chars) in
    #   `core/src/prompt/contributors/skill_summary.rs`;
    # - Sort discovered skills lexicographically and upgrade `read_skill_file_safe` to fail-closed
    #   `read_file_strict_bounded_utf8` in `store/src/memory/skills/mod.rs`;
    # - Sort `WalkBuilder` traversal in `tools/src/fs/list.rs::list_recursive`.
    skill_tool_59 = strip_test_module(read_text("crates/minicoding-tools/src/skills/mod.rs"))
    skill_sum_59 = strip_test_module(read_text("crates/minicoding-core/src/prompt/contributors/skill_summary.rs"))
    skill_store_59 = strip_test_module(read_text("crates/minicoding-store/src/memory/skills/mod.rs"))
    fs_list_59 = strip_test_module(read_text("crates/minicoding-tools/src/fs/list.rs"))
    record(
        "fifty_ninth_pass_skill_read_redact_cap_prompt_sanitize_strict_sorted_skills_and_list_sort",
        "minicoding_core::policy::redact(&instructions)" in skill_tool_59
        and "minicoding_core::util::sanitize_xml_attr(&skill.name)" in skill_tool_59
        and "truncate_output(safe_instructions, body_budget)" in skill_tool_59
        and "fn sanitize_skill_name(" in skill_sum_59
        and "sanitize_description(w)" in skill_sum_59
        and "names.sort_by(|a, b| a.0.cmp(&b.0));" in skill_store_59
        and "read_file_strict_bounded_utf8(" in skill_store_59
        and ".sort_by_file_path(std::cmp::Ord::cmp)" in fs_list_59,
        "Invariant #168 failed: must redact/sanitize/cap skill.read output, sanitize skill name & when_to_use in SkillContributor, sort & strictly read SKILL.md in DiskSkillStore, and sort WalkBuilder in fs/list.rs::list_recursive",
    )

    # 169. Sixtieth-Pass Safe `killpg` Positive-PGID Guard, Bounded `shell.output`, Multi-Brace/Sorted/Sanitized
    # `ScopedRulesContributor` & Pre-Decode ACP Image MIME Allowlist:
    # - Guard `libc::killpg(pgid, SIGKILL)` with `pgid > 0` in `tools/src/shell/background.rs` (no `-1` fallback);
    # - Cap `stdout` & `stderr` against `ctx.max_output_bytes` with stderr quota reserve & `metadata.truncated`
    #   in `tools/src/shell/output.rs` (C-07);
    # - Support bounded multi-brace glob expansion (`MAX_BRACE_EXPANSIONS = 32`), sorted `collect_rule_md_files`,
    #   header metadata sanitization (`sanitize_inline_meta`), and single-rule total-byte capping in `scoped_rules.rs`;
    # - Enforce `ALLOWED_ACP_IMAGE_MIMES` before Base64 decoding in `server/acp_wire.rs::parse_acp_image_block` (C-07).
    bg_60 = strip_test_module(read_text("crates/minicoding-tools/src/shell/background.rs"))
    out_60 = strip_test_module(read_text("crates/minicoding-tools/src/shell/output.rs"))
    scoped_60 = strip_test_module(read_text("crates/minicoding-core/src/prompt/contributors/scoped_rules.rs"))
    acp_wire_60 = strip_test_module(read_text("crates/minicoding-app/src/server/acp_wire.rs"))
    record(
        "sixtieth_pass_safe_killpg_bounded_shell_output_multibrace_scoped_rules_and_acp_mime_precheck",
        "unwrap_or(-1), libc::SIGKILL" not in bg_60
        and "&& pgid > 0" in bg_60
        and "let max_bytes = ctx.max_output_bytes;" in out_60
        and "result.metadata.truncated = out_trunc || err_trunc;" in out_60
        and "const MAX_BRACE_EXPANSIONS: usize = 32;" in scoped_60
        and "fn sanitize_inline_meta(" in scoped_60
        and "paths.sort();" in scoped_60
        and "const ALLOWED_ACP_IMAGE_MIMES:" in acp_wire_60
        and "!ALLOWED_ACP_IMAGE_MIMES.contains(&norm_mime.as_str())" in acp_wire_60,
        "Invariant #169 failed: must require pgid > 0 before killpg in shell/background.rs, cap stdout/stderr in shell/output.rs, support bounded multi-brace expansion + sorted walk + header sanitization in scoped_rules.rs, and validate ALLOWED_ACP_IMAGE_MIMES before decoding in acp_wire.rs",
    )

    # 170. Sixty-First-Pass Complete/Sanitized `plan.exit` Approval Summary, Read-Only Interactive Allow Audit &
    # Restricted Prompt Hook Guard, Cancellable/Bounded/Redacted LSP & `repo.map` Tools & Overflow-Safe LSP Cache:
    # - Display up to 16 `allowed_prompts` (plus overflow count) with control-char sanitization in
    #   `policy/engine/builtin.rs::check_plan_exit` (C-25);
    # - Record `AuditKind::PermissionResolved` ("allow") on readonly interactive approvals and prevent
    #   `PreToolUse` `HookDecision::Allow` from bypassing restricted prompts after `modify_input` in `runtime/dispatch.rs`;
    # - Honor `ctx.canceller`, apply C-04 JSON redaction, and cap `ctx.max_output_bytes` in `lsp/tools.rs`,
    #   `repo_map.rs`, and `symbol_index.rs`;
    # - Use `.saturating_add(1)` for LSP line/character/version and cap cached diagnostic URIs (`MAX_CACHED_DIAG_URIS`)
    #   in `lsp/manager.rs`.
    builtin_61 = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/builtin.rs"))
    dispatch_61 = strip_test_module(read_text("crates/minicoding-core/src/runtime/dispatch.rs"))
    lsp_tools_61 = strip_test_module(read_text("crates/minicoding-tools/src/lsp/tools.rs"))
    lsp_mgr_61 = strip_test_module(read_text("crates/minicoding-tools/src/lsp/manager.rs"))
    repo_map_61 = strip_test_module(read_text("crates/minicoding-tools/src/repo_map.rs"))
    sym_idx_61 = strip_test_module(read_text("crates/minicoding-tools/src/symbol_index.rs"))
    record(
        "sixty_first_pass_plan_exit_full_summary_readonly_allow_audit_bounded_lsp_repomap_and_diag_cap",
        "const MAX_DISPLAYED_PROMPTS: usize = 16;" in builtin_61
        and "另有 {extra} 项未展示" in builtin_61
        and "readonly interactive allow for" in dispatch_61
        and "!prompt" in dispatch_61
        and "fn finalize_lsp_json(" in lsp_tools_61
        and "canceller.cancelled()" in lsp_tools_61
        and "const MAX_CACHED_DIAG_URIS: usize = 512;" in lsp_mgr_61
        and ".saturating_add(1)" in lsp_mgr_61
        and "crate::util::truncate_output(map_text, max_output_bytes)" in repo_map_61
        and "crate::util::truncate_output(rendered, ctx.max_output_bytes)" in sym_idx_61,
        "Invariant #170 failed: must display all 16 plan.exit allowed_prompts + overflow in builtin.rs, audit readonly interactive allows & guard restricted prompts in dispatch.rs, redact/cap/cancel LSP tools & repo.map/symbol_index, and cap LSP diagnostic URIs + saturating_add in lsp/manager.rs",
    )

    # 171. Sixty-Second-Pass `spill.read` Session-Dir Symlink Guard & Cancellation, TUI Bridge Error Propagation,
    # and Zero Obsolete `docs/{design,modules,features,tech-stack,roadmap}.md` References Across Workspace:
    # - Check session subdir `symlink_metadata` and honor `ctx.canceller` in `core/src/tool/spill.rs::SpillRead`;
    # - Propagate errors instead of discarding them in `tui/runtime_bridge.rs` (`set_model` & `set_permission_mode`);
    # - Eliminate all remaining obsolete `docs/(design|modules|features|tech-stack|roadmap).md` links across `crates/**/*.rs`.
    spill_62 = strip_test_module(read_text("crates/minicoding-core/src/tool/spill.rs"))
    tui_bridge_62 = strip_test_module(read_text("crates/minicoding-app/src/tui/runtime_bridge.rs"))
    obsolete_doc_re = re.compile(r"docs/(design|modules|features|tech-stack|roadmap)\.md", re.IGNORECASE)
    obsolete_doc_hits = [
        p.relative_to(REPO_ROOT).as_posix()
        for p in sorted(CRATES_DIR.rglob("*.rs"))
        if obsolete_doc_re.search(p.read_text(encoding="utf-8", errors="replace"))
    ]
    record(
        "sixty_second_pass_spill_dir_symlink_cancel_tui_bridge_errors_and_zero_obsolete_doc_links",
        "refusing to read spill directory symlink" in spill_62
        and "canceller.cancelled()" in spill_62
        and "/model 切换失败:" in tui_bridge_62
        and "/plan 切换失败:" in tui_bridge_62
        and len(obsolete_doc_hits) == 0,
        f"Invariant #171 failed: must guard spill session dir symlink & canceller in spill.rs, surface set_model/set_permission_mode errors in tui/runtime_bridge.rs, and keep zero obsolete docs/(design|modules|features|tech-stack|roadmap).md links ({obsolete_doc_hits})",
    )

    # 172. Sixty-Third-Pass Web Markdown Link Sanitization, IME Composition & Image Read Guards,
    # SetupDialog Async Cancellation & Falsy-Zero Fix, Safe `localStorage`, Encoded Client URLs & Zero Obsolete Web Doc Refs:
    # - Restrict Markdown `<a href>` to `http://`/`https://`/`mailto:` (case-insensitive) with `rel="noopener noreferrer"`
    #   in `minicoding-web/src/components/chat/MessageBubble.tsx`;
    # - Guard `Enter` against IME composition (`!e.nativeEvent.isComposing && e.keyCode !== 229`) and wrap image
    #   `arrayBuffer()` reads in `try/catch` + `.slice(0, 4)` in `ChatInput.tsx`;
    # - Add `cancelled` effect cleanup, `!== undefined` / `??` zero-preserving checks, and remove internal `design.md`
    #   hint text in `SetupDialog.tsx`;
    # - Wrap `localStorage` access in `try/catch` in `stores/ui.ts`;
    # - Encode `sessionId`/`pid` via `encodeURIComponent` and handle HTTP 204 / empty bodies in `api/client.ts`;
    # - Keep all handwritten `crates/minicoding-web/src/**/*.{ts,tsx}` (excluding `api/generated/`) free of obsolete
    #   `design.md` / `modules.md` / `AGENTS.md §` references.
    bubble_63 = read_text("crates/minicoding-web/src/components/chat/MessageBubble.tsx")
    chat_input_63 = read_text("crates/minicoding-web/src/components/chat/ChatInput.tsx")
    setup_63 = read_text("crates/minicoding-web/src/components/setup/SetupDialog.tsx")
    ui_store_63 = read_text("crates/minicoding-web/src/stores/ui.ts")
    desktop_store_63 = read_text("crates/minicoding-web/src/stores/desktop.ts")
    client_63 = read_text("crates/minicoding-web/src/api/client.ts")
    web_obsolete_re = re.compile(r"(design|modules)\.md|AGENTS\.md\s*§", re.IGNORECASE)
    web_src_dir = REPO_ROOT / "crates/minicoding-web/src"
    web_obsolete_hits = [
        p.relative_to(REPO_ROOT).as_posix()
        for p in sorted(web_src_dir.rglob("*.ts*"))
        if "api/generated/" not in p.relative_to(REPO_ROOT).as_posix()
        and web_obsolete_re.search(p.read_text(encoding="utf-8", errors="replace"))
    ]
    record(
        "sixty_third_pass_web_link_sanitize_ime_guard_setup_cancel_safe_storage_encoded_urls_and_clean_comments",
        "function safeLinkHref(" in bubble_63
        and 'rel="noopener noreferrer"' in bubble_63
        and "!e.nativeEvent.isComposing && e.keyCode !== 229" in chat_input_63
        and ".slice(0, 4)" in chat_input_63
        and "let cancelled = false;" in setup_63
        and "design.md" not in setup_63
        and "function persistTheme(" in ui_store_63
        and "preservedEnvKey" in desktop_store_63
        and "unlistenSidecarExited" in desktop_store_63
        and "resp.status === 204" in client_63
        and "/sessions/${encodeURIComponent(sessionId)}/events" in client_63
        and len(web_obsolete_hits) == 0,
        f"Invariant #172 failed: must sanitize Markdown links in MessageBubble.tsx, guard IME Enter & image read in ChatInput.tsx, guard async cleanup & zero values in SetupDialog.tsx, wrap localStorage in ui.ts, preserve env:VAR & unlisten sidecar-exited in desktop.ts, encode URLs & handle 204 in api/client.ts, and keep handwritten Web sources free of obsolete doc refs ({web_obsolete_hits})",
    )

    # 173. Sixty-Fourth-Pass Subagent Summary Redaction, Control-Char Model Guard, Duplicate Host Header Guard,
    # External AbortSignal Chaining & IME Completion Guard:
    # - Redact subagent `result.summary` before truncation and strip `design.md` from `task.spawn` ToolSchema
    #   in `tools/src/task/spawn.rs` (C-04);
    # - Reject control characters in `POST /sessions/{id}/model` in `server/control_api.rs`;
    # - Reject duplicate `Host` headers (`get_all(HOST)`) in `server/http_guard.rs::apply_host_guard`;
    # - Preserve caller `init?.signal` & separate `timedOut` handling in `minicoding-web/src/api/client.ts`;
    # - Guard completion menu `Enter` with `e.keyCode !== 229` and remove internal `V2 Compaction` copy in `ChatInput.tsx`.
    spawn_64 = strip_test_module(read_text("crates/minicoding-tools/src/task/spawn.rs"))
    ctrl_64 = strip_test_module(read_text("crates/minicoding-app/src/server/control_api.rs"))
    guard_64 = strip_test_module(read_text("crates/minicoding-app/src/server/http_guard.rs"))
    record(
        "sixty_fourth_pass_subagent_redact_model_ctrl_dup_host_abort_signal_and_ime_completion",
        "minicoding_core::policy::redact(&result.summary)" in spawn_64
        and "design.md" not in spawn_64
        and "model.chars().any(char::is_control)" in ctrl_64
        and "get_all(axum::http::header::HOST)" in guard_64
        and "const externalSignal = init?.signal;" in client_63
        and "if (timedOut) {" in client_63
        and "V2 Compaction" not in chat_input_63,
        "Invariant #173 failed: must redact subagent summary & strip design.md from task/spawn.rs, reject control chars in control_api.rs::set_session_model, block duplicate Host headers in http_guard.rs, chain external AbortSignal + timedOut in api/client.ts, and remove internal V2 Compaction copy in ChatInput.tsx",
    )

    return checks


def build_report() -> dict:
    hygiene = collect_size_and_hygiene_metrics()
    invariants = evaluate_invariants()
    passed = sum(1 for v in invariants.values() if v["passed"])
    total = len(invariants)
    return {
        "schema_version": 1,
        "hygiene": hygiene,
        "invariants": {
            "passed": passed,
            "total": total,
            "pass_rate_pct": round(100.0 * passed / max(total, 1), 2),
            "checks": invariants,
        },
    }


def main() -> None:
    parser = argparse.ArgumentParser(description="Collect minicoding-rs architecture metrics")
    parser.add_argument("--output", type=Path, default=None, help="Write JSON report to path")
    args = parser.parse_args()

    report = build_report()
    rendered = json.dumps(report, ensure_ascii=False, indent=2)
    if args.output:
        args.output.write_text(rendered + "\n", encoding="utf-8")
    print(rendered)


if __name__ == "__main__":
    main()
