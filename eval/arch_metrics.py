#!/usr/bin/env python3
"""Static architecture, security-invariant, and code-hygiene metrics collector.

Produces a deterministic JSON report evaluating:
- Workspace size, crate count, god-file distribution (>500 / >1000 LOC)
- AI patch-diary comment density across Rust source files
- Non-test unwrap()/expect() usage and cross-await span.enter() smells
- Security, lifecycle, and protocol invariant checks defined in docs/rfc-v2-architecture.md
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
    re.compile(r"\b(?:F|A|B|S)-\w+\b"),
    re.compile(r"2026-\d{2}-\d{2}\s*(?:收尾|修复|发布修复|更新|二次修复|CI 修复|用户反馈)"),
    re.compile(r"已实测复现"),
    re.compile(r"理论不可达"),
    re.compile(r"拆分反而降低"),
    re.compile(r"口径修正|能力矩阵收拢|诚实边界"),
]

EMOJI_PATTERN = re.compile(r"[\U0001F300-\U0001FAFF\u2600-\u27BF]")


def read_text(rel_path: str) -> str:
    return (REPO_ROOT / rel_path).read_text(encoding="utf-8", errors="replace")


TEST_MOD_PATTERN = re.compile(r"(?m)^#\[cfg\(test\)\]\s*\r?\n\s*mod\s+")


def strip_test_module(content: str) -> str:
    match = TEST_MOD_PATTERN.search(content)
    return content if match is None else content[: match.start()]


def collect_size_and_hygiene_metrics() -> dict:
    rs_files = sorted(CRATES_DIR.rglob("*.rs"))
    total_loc = 0
    god_files_1000: list[dict] = []
    large_files_500: list[dict] = []
    max_file = {"path": "", "loc": 0}

    ai_diary_lines = 0
    ai_diary_by_file: dict[str, int] = {}
    non_test_unwrap_expect = 0
    emoji_hits = 0

    for path in rs_files:
        rel = path.relative_to(REPO_ROOT).as_posix()
        text = path.read_text(encoding="utf-8", errors="replace")
        lines = text.splitlines()
        loc = len(lines)
        total_loc += loc
        if loc > max_file["loc"]:
            max_file = {"path": rel, "loc": loc}
        if loc > 1000:
            god_files_1000.append({"path": rel, "loc": loc})
        elif loc > 500:
            large_files_500.append({"path": rel, "loc": loc})

        file_diary = 0
        for line in lines:
            stripped = line.lstrip()
            if stripped.startswith("//"):
                if any(p.search(stripped) for p in AI_DIARY_PATTERNS):
                    file_diary += 1
            if EMOJI_PATTERN.search(line):
                emoji_hits += 1
        if file_diary:
            ai_diary_lines += file_diary
            ai_diary_by_file[rel] = file_diary

        prod_code = strip_test_module(text)
        if "/tests/" not in rel:
            non_test_unwrap_expect += len(
                re.findall(r"\.(?:unwrap|expect)\(", prod_code)
            )

    # Also check eval/*.py for emoji noise
    for py_path in sorted((REPO_ROOT / "eval").glob("*.py")):
        if py_path.name in {"arch_metrics.py", "test_arch_invariants.py"}:
            continue
        py_text = py_path.read_text(encoding="utf-8", errors="replace")
        emoji_hits += len(EMOJI_PATTERN.findall(py_text))

    top_diary_files = sorted(
        ai_diary_by_file.items(), key=lambda kv: kv[1], reverse=True
    )[:10]

    return {
        "rust_file_count": len(rs_files),
        "total_rust_loc": total_loc,
        "god_files_gt_1000_loc": len(god_files_1000),
        "large_files_501_1000_loc": len(large_files_500),
        "max_file": max_file,
        "ai_diary_comment_lines": ai_diary_lines,
        "top_ai_diary_files": [
            {"path": p, "lines": c} for p, c in top_diary_files
        ],
        "non_test_unwrap_expect_calls": non_test_unwrap_expect,
        "emoji_occurrences": emoji_hits,
    }


def evaluate_invariants() -> dict[str, dict]:
    checks: dict[str, dict] = {}

    def record(name: str, passed: bool, detail: str) -> None:
        checks[name] = {"passed": passed, "detail": detail}

    # 1. Policy blacklist covers fs.multiedit and git.apply
    builtin = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/builtin.rs"))
    patch_rules = strip_test_module(read_text("crates/minicoding-core/src/policy/engine/patch_rules.rs"))
    shell_ast_analyzer = strip_test_module(
        read_text("crates/minicoding-core/src/policy/engine/shell_ast/analyzer.rs")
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

    # 9. backup.rs creates 0600 archive and excludes credentials / lock files
    backup_rs = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/backup.rs"))
    record(
        "backup_private_mode_and_excludes_credentials",
        "0o600" in backup_rs and '"credentials"' in backup_rs,
        "backup create must use 0600 permissions and exclude plaintext credentials",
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
        "api_routes = api_routes.layer(" in http_rs or "let api_routes = if let Some(token) = auth_token" in http_rs,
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

    # 13. FileChangeJournal reconciles total_bytes on undo and reset
    journal = strip_test_module(read_text("crates/minicoding-core/src/journal/journal_impl.rs"))
    record(
        "journal_reconciles_total_bytes",
        "struct JournalState" in journal and "retry_changes.reverse()" in journal,
        "FileChangeJournal must use unified state lock, reclaim total_bytes on undo/reset, and preserve retry order",
    )

    # 14. Windows sandbox terminates child on assign failure instead of resuming it
    win_sbx = strip_test_module(read_text("crates/minicoding-sandbox/src/windows.rs"))
    record(
        "windows_sandbox_terminates_on_assign_failure",
        "terminate_process(pid)" in win_sbx and "let _ = resume_thread(pid);" not in win_sbx,
        "WindowsJobDriver must terminate suspended child if AssignProcessToJobObject fails",
    )

    # 15. Anthropic provider merges consecutive same-role messages and propagates is_error
    anthropic = strip_test_module(read_text("crates/minicoding-providers/src/anthropic.rs"))
    record(
        "anthropic_merges_same_role_and_is_error",
        "coalesce_anthropic_messages" in anthropic and '"is_error"' in anthropic,
        "Anthropic provider must coalesce consecutive user/tool_result messages and pass is_error",
    )

    # 16. CredentialResolver separates static explicit keys from env refresh
    cred = strip_test_module(read_text("crates/minicoding-providers/src/common/credential.rs"))
    record(
        "credential_resolver_static_key_isolated",
        "pub fn static_key(" in cred,
        "CredentialResolver must support static_key so custom api_base never leaks OPENAI_API_KEY after TTL",
    )

    # 17. SKILL.md peek functions split frontmatter and support CRLF
    skills = strip_test_module(read_text("crates/minicoding-store/src/memory/skills/mod.rs"))
    peek_block = skills.split("fn peek_description", 1)[-1].split("fn load_skill", 1)[0]
    record(
        "skills_peek_splits_frontmatter_and_crlf",
        peek_block.count("split_frontmatter(") >= 2 and 'replace("\\r\\n", "\\n")' in peek_block,
        "DiskSkillStore peek_* must call split_frontmatter and normalize CRLF",
    )

    # 18. Runtime repairs messages after force_compress and backfills on repeat/tool error
    rt_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/rt.rs"))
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

    # 24. async_rewake uses Drop guard so panics never leak inflight slots
    rewake = strip_test_module(read_text("crates/minicoding-core/src/hooks/engine/async_rewake.rs"))
    record(
        "async_rewake_panic_safe_inflight_guard",
        "struct InflightGuard" in rewake,
        "AsyncRewakeManager must use RAII Drop guard to decrement inflight count on task panic",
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
        and "journal.set_workdir(" in workdir_rs
        and "ctx.set_workdir_hint(" in workdir_rs
        and "skill_store.set_workdir(" in workdir_rs,
        "Runtime::switch_workdir must synchronize sandbox_policy, policy_persist, journal, ctx, and skill_store",
    )

    # 29. Subprocess env whitelists in hooks and MCP reuse core SAFE_ENV_WHITELIST
    hook_script = strip_test_module(read_text("crates/minicoding-core/src/hooks/engine/script.rs"))
    mcp_rmcp = strip_test_module(read_text("crates/minicoding-tools/src/mcp/client/rmcp.rs"))
    record(
        "unified_subprocess_env_whitelist",
        "SAFE_ENV_WHITELIST" in hook_script and "SAFE_ENV_WHITELIST" in mcp_rmcp,
        "hooks/script.rs and mcp/client/rmcp.rs must reuse minicoding_core::tool::SAFE_ENV_WHITELIST",
    )

    # 30. PostToolUse / PostToolUseFailure hooks consume extras, inject_contexts, and async_rewake
    perm_rs = strip_test_module(read_text("crates/minicoding-core/src/runtime/permission.rs"))
    record(
        "post_tool_hooks_full_lifecycle",
        "fn consume_post_hook_result(" in perm_rs and "for_event_with_tool(HookEvent::PostToolUse" in perm_rs,
        "Runtime post-tool hooks must query registry directly, pass extras, buffer inject_contexts, and schedule asyncRewake",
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
    worktree_rs = strip_test_module(read_text("crates/minicoding-tools/src/worktree.rs"))
    record(
        "subagent_reanchors_sandbox_and_full_cherrypick",
        "sandbox_policy.with_workdir(&workdir)" in subagent_rs and 'format!("HEAD..{branch}")' in worktree_rs,
        "InProcessSubagentRunner must re-anchor sandbox_policy and WorktreeSubagentRunner must cherry-pick HEAD..branch",
    )

    # 33. Hook script uses bounded pipe reader & JsonlStorage never unlinks held flock files
    jsonl_rs = strip_test_module(read_text("crates/minicoding-store/src/jsonl.rs"))
    record(
        "hook_script_bounded_pipe_and_no_flock_unlink",
        "fn read_pipe_capped" in hook_script
        and "remove_file(lock_path" not in jsonl_rs
        and "remove_file(&lock_path)" not in jsonl_rs,
        "hooks/script.rs must use bounded streaming pipe capture and jsonl.rs must not unlink held lock files",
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
    record(
        "mcp_env_expansion_blocks_host_secrets",
        "fn is_sensitive_host_env_var(" in mcp_rmcp
        and "build_command_for_scope(" in mcp_rmcp
        and "validate_mcp_http_url(" in mcp_rmcp,
        "RmcpClient must block project-scoped sensitive host env expansion and validate HTTP MCP URLs",
    )

    # 42. MCP Server ToolExposer enforces L0 policy Deny boundaries and serve.rs wires it
    mcp_expose = strip_test_module(read_text("crates/minicoding-tools/src/mcp/server/expose.rs"))
    record(
        "mcp_server_enforces_l0_policy_deny",
        "pub async fn serve_as_mcp_server_with_policy(" in mcp_expose
        and "Verdict::Deny(reason)" in mcp_expose
        and "serve_as_mcp_server_with_policy(" in serve_rs,
        "ToolExposer must enforce L0 Verdict::Deny and CLI serve must call serve_as_mcp_server_with_policy",
    )

    # 43. Phase 3: SQLite WAL + FTS5 single-source-of-truth store implements all 4 storage traits
    sqlite_mod = strip_test_module(read_text("crates/minicoding-store/src/sqlite/mod.rs"))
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
    core_cfg = strip_test_module(read_text("crates/minicoding-core/src/config.rs"))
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

    # 48. Phase 3: CLI exposes `migrate-storage` subcommand for JSONL -> SQLite migration
    cli_main = strip_test_module(read_text("crates/minicoding-app/src/bin/cli.rs"))
    cli_migrate = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/migrate.rs"))
    record(
        "phase3_cli_migrate_storage_subcommand",
        '#[command(name = "migrate-storage")]' in cli_main
        and "migrate_jsonl_to_sqlite(" in cli_migrate,
        "minicoding-app CLI must expose migrate-storage subcommand calling migrate_jsonl_to_sqlite",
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

    # 61. Prompt Cache zero-invalidation: append ephemeral hook_context after delimiter, split in Anthropic, move AutoMemory to Extension, track hit ratio
    auto_contrib_rs = strip_test_module(read_text("crates/minicoding-store/src/memory/auto_contributor.rs"))
    metrics_rs = strip_test_module(read_text("crates/minicoding-core/src/metrics.rs"))
    record(
        "prompt_cache_zero_invalidation_and_hit_ratio",
        "req.system.insert_str(0," not in rt_rs
        and "EPHEMERAL_SYSTEM_DELIMITER" in rt_rs
        and "EPHEMERAL_SYSTEM_DELIMITER" in anthropic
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

    # 63. MCP Deferred Tool Discovery collapses >15 remote tools into mcp.search_tools + mcp.call_tool
    mcp_deferred_rs = strip_test_module(read_text("crates/minicoding-tools/src/mcp/client/deferred.rs"))
    record(
        "mcp_deferred_tool_discovery_wired",
        "pub struct McpSearchToolsTool" in mcp_deferred_rs
        and "pub struct McpCallTool" in mcp_deferred_rs
        and "DEFAULT_DEFERRED_THRESHOLD" in mcp_setup_rs
        and "McpSearchToolsTool::new(" in mcp_setup_rs
        and "McpCallTool::new(" in mcp_setup_rs,
        "MCP client setup must collapse large tool catalogs behind mcp.search_tools + mcp.call_tool",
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
    cli_repl = strip_test_module(read_text("crates/minicoding-app/src/cli/session/interactive.rs"))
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

    # 75. RFC-0003 Stage 6: SQLite Atomic Outbox (TransactionEffects + Session Tree columns) & Sandboxed Verification Gate
    record(
        "sqlite_atomic_outbox_and_verification_gate",
        "pub fn append_message_and_event_atomic(" in sqlite_mod
        and "pub struct TransactionEffects" in sqlite_mod
        and "fn ensure_session_tree_columns(" in sqlite_mod
        and "checkpoint_tree_sha" in sqlite_mod
        and "pub struct VerifyConfig" in core_cfg
        and "async fn run_verification_gate(" in rt_rs
        and "shell_hits_blacklist(" in rt_rs.split("async fn run_verification_gate(", 1)[-1],
        "SqliteStore must provide atomic message+event outbox & session-tree migration, and Runtime must run sandboxed Verification Gate guarded by Shell AST",
    )

    # 76. RFC-0003 Stage 6: ProviderTransform + RoleRouter/FallbackProvider + TOML Recipes + pre-commit aligned
    transform_rs = strip_test_module(read_text("crates/minicoding-providers/src/common/transform.rs"))
    router_rs = strip_test_module(read_text("crates/minicoding-providers/src/common/router.rs"))
    recipe_rs = strip_test_module(read_text("crates/minicoding-app/src/cli/commands/recipe.rs"))
    pre_commit_yml = read_text(".pre-commit-config.yaml")
    record(
        "provider_transform_fallback_and_toml_recipes",
        "pub fn apply_request_transforms(" in transform_rs
        and "pub fn sanitize_tool_call_ids(" in transform_rs
        and "pub struct FallbackProvider" in router_rs
        and "pub struct RoleRouter" in router_rs
        and "pub struct RecipeSpec" in recipe_rs
        and "pub fn render_recipe_prompt(" in recipe_rs
        and '#[command(name = "recipe")]' in cli_main
        and "--exclude minicoding-app" in pre_commit_yml
        and "--exclude minicoding-tui" not in pre_commit_yml,
        "Providers must expose ProviderTransform & FallbackProvider/RoleRouter, CLI must support TOML recipes, and .pre-commit-config.yaml must align with 7+1 crates",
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
