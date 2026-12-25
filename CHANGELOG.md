# Changelog

All notable changes to `minicoding-rs` are documented here.
Versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added
- **End-to-End ACP v1/v2 `ui.ask` → `elicitation/create` Wiring**: negotiated `clientCapabilities.elicitation.{form,url}` during ACP `initialize` (honoring empty `{}` as unsupported and strictly forbidding `url` → `form` downgrade), bridged `ui.ask` (with optional `http`/`https` `url`) to bidirectional `elicitation/create` (`mode: "form" | "url"`), resolved client responses back to `SessionManager::resolve_permission`, and removed all `allow(dead_code)` annotations in `acp_wire.rs`.
- **Index-First Memory Disclosure & `memory.read` Tool**: upgraded `AutoMemoryContributor` to inject a compact topic index (`- [category] topic: <summary>`) on default turns instead of dumping 4 KiB full bodies every turn, added read-only `memory.read` (`topic` / BM25 `query`) for on-demand expansion, tightened `MemoryRetrieval` to a single-corpus API, and removed redundant `auto.md` disk dual-writes (SQLite `state.db::auto_memories` as sole source of truth).
- **Cross-Language Ablation Verification (`eval/ablation.py`)**: added `verify_command_for_workspace` to automatically select `cargo test --quiet` (Rust), `python -m unittest` (Python), or `node --test` (JS/TS) across all 10 benchmark tasks.
- **Verification-First Long-Horizon & Multilingual Evaluation Benchmarks**: added a deterministic 45-turn multi-generation incremental compaction constraint-retention benchmark in `crates/minicoding-core/tests/compression_eval.rs`, plus real Python (`eval/tasks/L4_py_bugfix`, `L4-012`) and JS/TS ESM (`eval/tasks/L4_ts_bugfix`, `L4-013`) bugfix tasks wired into `eval/runner.py` and `eval/mock_server.py`.
- **ACP v1 Bidirectional Editor-as-UI**: added automatic stdio wire-format detection (standard 2026 NDJSON + legacy `Content-Length`), standard `sessionUpdate` payloads with `locations: [{ path, line }]` and `rawInput`/`rawOutput`, `session/load` history replay (`user_message_chunk` / `agent_message_chunk`), `session/list` / `session/close` / `session/delete`, bidirectional `session/request_permission` (honoring restricted single-use approval options), and `elicitation/create` (`mode: "form" | "url"`) builders.
- **Subagent Role Sandboxing, Budgets & Controlled Shared State**: added `sandbox` (`read_only` / `workspace_write` with non-escalating `clamp_sandbox_policy`), `max_cost_usd` budget clamping, and `shared_state` (`.minicoding/team/<key>.json` with symlink rejection, 64 KiB cap, 0600 atomic write, and C-04 redaction) to `SubagentSpec` / `task.spawn` / `InProcessSubagentRunner`.
- **Models.dev Dynamic Catalog Sync (`minicoding models list|sync`)**: added `catalog_sync.rs` (with URL scheme validation) and `minicoding models` CLI subcommand to inspect and sync up-to-date model context windows, vision capabilities, and pricing from `https://models.dev/api.json` into `~/.minicoding/models.json`, backed by mtime hot-reloading in `catalog.rs`.
- **Prebuilt Installation Support**: added `[package.metadata.binstall]` for `cargo binstall minicoding-app` and enabled `homebrew` installer generation in `dist-workspace.toml`.
- **Incremental Delta Compaction**: separated prior `[summarized #N]` checkpoints (`<previous_checkpoint>`) from newly accumulated turns (`<new_delta_transcript>`) in L2 compaction and heuristic fallback to prevent context collapse across repeated compactions.
- **Priority-Top `ProjectRules` & Path-Scoped Rules**: promoted `AGENTS.md` (`ProjectRules`) to slot 3 inside the cacheable system prefix; added `ScopedRulesContributor` to load `<workdir>/.minicoding/rules/*.md` and `.agents/rules/*.md` on demand based on YAML frontmatter `paths:` / `globs:` and `priority:` matched against active session files.
- **Pure-Rust Parallel Incremental Symbol Index (`repo.symbol`)**: added `WalkBuilder::build_parallel()` mtime/size-cached symbol extraction (`search`/`definition`/`references`/`outline`) with cached identifier-set reference pruning and automatic offline fallback for `lsp.definition`, `lsp.references`, and `lsp.symbols`.
- **Live 429 Retry Countdown**: added ephemeral `Event::LlmRetrying`, unified multi-format `parse_retry_after_ms` (`retry-after-ms`, float/integer/HTTP-Date `Retry-After`, `x-ratelimit-reset-*`), 4x backoff on headerless 429s, and live retry banners/notices across CLI, TUI, and Web.
- **Soft Message-Count L1 Micro-Compaction**: added `[context] soft_compact_messages = 80` (with 24-message hysteresis) to fold stale/old tool observations before hitting token hard watermarks.

### Changed
- **Pure Standard ACP v1 NDJSON, Dead-Code Cleanup & Structural Splits**: retired legacy ACP `Content-Length` dual-frame mode and old method aliases (`newConversation`, `loadConversation`, `prompt`, `cancel`, `resolvePermission`) in favor of pure standard ACP v1 NDJSON (`acp_handlers.rs` + slimmed `acp.rs`/`acp_wire.rs`); removed the unused `TransactionEffects` abstraction from `minicoding-store`; enforced fail-closed startup propagation for `required = true` MCP servers in `mcp_setup.rs`; and decomposed six near-1,000-LOC files into focused modules (`acp_handlers.rs`, `http_guard.rs`, `config_schema.rs`, `mcp/client/security.rs`, `manager_helpers.rs`, `session_restore.rs`, `builtin_shell_adv_tests.rs`).
- **Zero Hot-Path Legacy JSONL (`minicoding session migrate`)**: removed `FileAuditSink` (`audit.rs`), `SessionLock` (`lock.rs`), `BackendKind::LegacyJsonlReadonly`, and all hot-path legacy `sessions/` directory fallbacks across `StorageBundle`, `SessionManager`, `session_restore.rs`, `sdk/session_load.rs`, `session_cmd.rs`, and `tui.rs`; consolidated one-shot idempotent migration under `minicoding session migrate` (removing the duplicate top-level `migrate-storage` subcommand) and stripped `LegacyJsonlReader` down to a minimal sync migration reader.
- **Single Undo Engine, Single Memory Store & Auto-Synced Progress**: consolidated dual undo engines by removing in-memory `FileChangeJournal` so `ShadowGitCheckpointStore` is the sole `/undo`, `/rewind`, and `/workspace/diff` engine; consolidated `LongTermMemory` (`long_term.md` + `index.json`) into SQLite `auto_memories` with automatic one-time migration of legacy `long_term.md`; and replaced the overlapping `progress.update` tool with automatic `.minicoding/progress.md` synchronization on `task.create`/`task.update`.
- **Unified `memory.write` Default Pool & `exec --skill`**: made `memory.write` default to the structured memory pool (`target` optional, C-27 directive guard applied to both omitted and `auto` targets while retaining `long_term` compatibility), and folded the standalone `minicoding recipe` subcommand into `minicoding exec --skill <name> --param KEY=VALUE` / `--list-skills`.
- **Single Context Engine & Direct Session Summarization**: moved `CharCountTokenizer` into `minicoding-core`, removed `SimpleContextManager` so CLI/Server/SDK all share `ContextManagerImpl` with V2 compaction, and removed the redundant `SessionSummarizer` trait/`SessionSummarizerImpl` in favor of invoking `summarize_with_fallback_focus` directly from `Runtime::summarize_session`.
- **Isolated `ts-rs` Type Export**: removed auto-emitting `#[ts(export, ...)]` attributes across Rust DTOs in favor of explicit `#[ignore]` `export_ts_bindings` tests driven by `pnpm run gen-types`, and eliminated duplicate `crates/{app,core,protocol}/bindings/` directories.
- **Single Unified Server Binary**: merged the duplicate `minicoding-server` binary into `minicoding serve` across CLI, E2E tests, Tauri sidecar (`sidecar.rs`), and `desktop-release.yml`.
- **3-Tier Permission Modes End-to-End**: folded backend `PermissionMode::AcceptEdits` into `PermissionMode::Auto` (`#[serde(alias = "accept_edits")]` for backward compatibility) and aligned Web UI + `PermissionMode.ts` to `Plan` / `Auto` / `Default` plus container-only `BypassPermissions`.
- **Slimmed Configuration & SQLite-Only Primary Storage**: removed 10 internal compaction/breaker hyperparameters from `ContextConfig` and `docs/config.schema.json`, removed `StorageBackend::Jsonl` (with clear migration guidance on legacy `backend = "jsonl"` configs), and aligned `OnHookError::Fail` with `#[serde(alias = "abort")]` and schema/docs.
- **Lock-Free Parallel `repo.symbol` Indexing**: refactored `symbol_index.rs` to use thread-local `BatchFlusher`, out-of-lock parallel parsing, and zero-full-clone filtered queries, and split rendering into `symbol_index_render.rs`.
- **Zero Production `unwrap()`/`expect()` & Zero >1000 LOC Files Workspace-Wide**: eliminated all non-test `.unwrap()`/`.expect()` calls and split all remaining >1000 LOC files (including `tests/agent_loop.rs` → `agent_loop_guards.rs`), bringing workspace-wide `god_files_gt_1000_loc` to 0.
- **Unified Live Memory Injection**: merged live `long_term.md` loading into `AutoMemoryContributor` (`with_unified_long_term(true)`) under a single character budget, removing stale startup snapshots.
- **Web UX Overhaul**: replaced legacy theme with a neutral Slate/Zinc design system, grouped tool calls/results into `ToolActivityGroup`, switched auto-scroll to jitter-free rAF, kept mid-turn Stop (`Esc`) permanently active across multi-step tool loops, and fixed `TracePanel` tool names.
- **SSE Cursor & Session Storage**: bypassed the 1024-slot replay ring for ephemeral events via `EventCursor::allocate_ephemeral_seq()`, tracked `evicted_through` for accurate replay classification, merged per-session event subscribers into a single sequencer task, and wired `DELETE /sessions/{id}` to O(1) SQLite deletion (`delete_persistent`).

### Removed
- Removed reverse MCP server exposure mode (`minicoding serve --as-mcp-server`, `crates/minicoding-tools/src/mcp/server/`, and `rmcp` `server`/`transport-io` features), standalone `progress.update` tool, in-memory `FileChangeJournal` (`journal_impl.rs`, `fs/journal_helper.rs`), dual-file `LongTermMemory` (`long_term.rs`, `MemoryStore` trait), and unused `core/provider/router.rs`.
- Removed `minicoding backup` subcommand and unused `tar`/`flate2` dependencies.
- Removed `asyncRewake` background hook scheduler (`async_rewake.rs`, `AsyncRewakeScheduler`, `Runtime::rewake`) in favor of deterministic synchronous hooks.
- Removed 6 unenabled hardcoded Rust example hooks (`FmtOnWrite`, `AutoApproveTests`, `BlockSecrets`, `GitStatusInject`, `BackupBeforeCompact`, `TestOnStop`) from core (migrated to declarative templates in `docs/hooks.md`), retaining `ScanMcpInjection` as the built-in security hook.
- Removed duplicate `crates/minicoding-app/src/bin/server.rs`, dead compaction modules (`weight.rs`, `clip.rs`, `predictive.rs`), dead `UserRules` / `MemoryBlock` / `user_rules.rs`, duplicate shell redaction helpers in `shell/run.rs`, dead NDJSON-era `crates/minicoding-protocol/src/command.rs`, and three unmounted split files.

### Fixed
- **Sixth-Pass Regression, Sandbox & Streaming Hardening**: fixed `NdjsonStream` EOF `scan_offset` reset panic and blank-line merging loop plus `SseStream` overflow buffer release; fixed Windows AppContainer `discover_safe_toolchain_ro_dirs` to include regular file `.rustup/settings.toml` (`is_file()`) and split `windows_appcontainer_tests.rs` & `windows_tests.rs`; prevented `AnthropicProvider` from attaching `cache_control` onto `thinking`/`redacted_thinking` blocks; sanitized `worktree.rs` `branch_prefix`, bounded setup-hook stderr capture (32 KiB), and added `kill_on_drop` + 60s timeout for worktree git commands; wired `ctx.canceller` into `web.fetch`/`web.search` and wrapped full `web.search` body reads under `ctx.timeout`; preserved multi-byte UTF-8 sequences across 4 KiB chunks in `shell.background::read_capped_to_buffer`; and logged detached idle `Steer` turn failures in `SessionActor`.
- **Fourth-Pass Deep Audit Hardening**: disabled repo `core.fsmonitor`, `core.hooksPath`, `--no-ext-diff`, and `--no-textconv` with bounded pipe capture, C-05 `</git_diff>` boundary escaping, and deduplicated `LspShutdownGuard` in `review.rs`; added OS-level Seatbelt `(deny file-write*)` for `.minicoding/` and `.agents/` in `macos.rs` (matching Linux Bubblewrap C-23 parity); added incremental `scan_offset` (eliminating `O(N²)` rescans) and sticky `overflowed` fail-closed latching to `NdjsonStream`; refreshed `fetched_at` in `CredentialResolver::resolve` when a loader returns `Ok(None)` so static keys / absent keyring entries do not hammer the loader on every request after TTL expiry; dropped the write lock before concurrent `join_all` server cancellation in `RmcpClient::shutdown`; killed raced/evicted `RunningServer` child process groups in `LspClientManager::get_or_spawn`; and wired the advertised `D` (`deny_always`) keyboard shortcut in Web `PermissionDialog.tsx`.
- **Third-Pass Streaming, Cancellation, Symlink & ACP v1 Multimodal Hardening**: bounded single-line streaming in `fs.read::read_large_file_segment` (`read_line_capped`) to prevent minified/binary single-line OOM; wired `ctx.canceller` into `fs.grep`, `fs.glob`, and `git.diff`; moved `AutoMemory` source-file `stat` calls into `spawn_blocking` and made `SqliteStore::clear_auto_memories` atomically clear `memory_docs`/`memory_fts` and invalidate corpus hash; added 4 MiB patch cap (`MAX_PATCH_BYTES`) and workspace ancestor symlink-escape verification (`validate_patch_targets_no_symlink_escape`) in `git.apply`; switched `git.diff` to bounded streaming pipe capture (`read_pipe_capped`); blocked `0.0.0.0`, `::`, and AWS IMDSv2 IPv6 (`fd00:ec2::254`) in `catalog_sync.rs`; upgraded ACP v1 `session/prompt` (`into_user_input`) to parse `image` (capped at 4 images / 4 MiB) and `resource` (`<embedded_context>`) blocks and write JSON-RPC error responses for all non-IO/non-Shutdown request errors.
- **Second-Pass Security, Concurrency & Reliability Hardening**: blocked Git C-quoted/backslash-escaped patch targets and `deleted file mode 120000` at L0 in `patch_rules.rs` & `git/apply.rs`; fixed `git.apply` stdin/stderr pipe deadlock with concurrent bounded pipe reads (`read_pipe_capped`) and cancellation support; added per-hop redirect SSRF validation (`Policy::custom`) and removed 16 MiB full-DOM cloning in `catalog_sync.rs`; ensured `atomic_write` cleans up temporary files on write/rename failure; prevented `fs.delete` from dereferencing symlinks and deleting target files; added Bubblewrap `--ro-bind` protection for `.minicoding/` and `.agents/`; restricted HTTP SSE `?token=` auth to `GET` with percent-decoding for encoded special characters; switched empty `@memory` BM25 fallback in `AutoMemoryContributor` to the compact topic index; and split `shell_ast/analyzer_allow.rs` out of `analyzer.rs`.
- **Critical Verification Gate & Security Hardening**: fixed `shell.run` (`finalize_shell_output`) to set `is_error = true` on non-zero exit codes / signal terminations and added dual-check defense in `Runtime::run_verification_gate`; hardened Auto Mode (`is_safe_auto_dev_command`) against out-of-workspace paths, sensitive files, and config-override flags, and blocked variable expansion (`has_dynamic_expansion`) in `matches_pre_approved`; added streaming `read_large_file_segment` in `fs.read` so `offset`/`limit` works on oversized files; preserved trailing `-C` context lines in `fs.grep` when `head_limit` is set; moved Shadow Git checkpoint index loading and canonicalization off Tokio worker threads via `ensure_session_loaded`, aligned `ConversationOnly` rewind/redo stacks, and unified `AuditKind::FileUndone` auditing in `Runtime` (plus `remove_session_index_default` cleanup on session delete/prune); recorded usage/cost on salvaged mid-stream LLM errors; fixed SSE `Lagged` `RehydrateRequired` to report `floor`, `workspace_read` zero-len/truncated edge cases, case-insensitive HTML detection without full-page cloning in `web.fetch`, and split `symbol_index_extract.rs` & `checkpoint_tests.rs` to keep all files under 1,000 LOC.
- **Security & Hook Lifecycle Fixes**: wired `PreToolUse` `inject_contexts` and `PostToolUse`/`PostToolUseFailure` dispatch into `run_readonly_bucket` so `trust_read_only_hint` read-only MCP tools can no longer bypass `ScanMcpInjection` (C-05); prevented double `PostToolUse` firing after tool failures in `permission_exec.rs`; wired `UserPromptSubmit`, `Stop` (guarded against `Filtered`/`Interrupted`), and `SubagentStop` hooks end-to-end; moved `build_permission_diff_preview` into `spawn_blocking` with a 512 KiB / non-symlink cap; moved `scoped_rules.rs` disk reads/YAML parsing out of the global mutex; anchored subagent `shared_state` to the parent repository root across worktrees; fixed non-ASCII percent-encoding in `lsp/manager.rs`; and honored `supports_vision` override across all four providers (including Ollama `"images"` serialization).
- **Security & Precision (`redact.rs`)**: refactored `redact_assignments` and `find_secret_assignments` to respect quoted values and structural delimiters (preserving valid JSON and inline log context), detect spaced TOML assignments (`api_key = "..."`), and avoid clobbering Rust `::` paths or `==` comparisons.
- **Concurrency & ACP v1 Alignment**: synchronized subagent `shared_state` reads/writes with `SHARED_STATE_LOCK` + `spawn_blocking` (with C-05 non-instruction framing), switched ACP `session/list` to `list_sessions_async()`, added explicit `"mode": "form" | "url"` and response parsing to ACP `elicitation/create`, and eliminated per-symbol lock-held allocations and double workspace walks in `symbol_index.rs`.
- **Security (C-23)**: added `.agents/` to `in_harness_config_dir()` so `.agents/rules/*.md` receives the same L0 deletion blacklist and restricted single-use approval (no `AllowAlways`) as `.minicoding/`.
- Extended `collect_active_files_from_messages` to inspect `"file"` parameters and `ContentBlock::ToolUse` blocks so `repo.symbol` and `lsp.*` calls activate path-scoped rules.
- Persisted clear terminal failure notices on `TurnOutcome::Failed` / `Err` so Web/SSE clients no longer stop silently on rate limits or provider errors.
- Honored `supports_vision_override` in `OpenAiProvider::capabilities()`.
- Mapped `StorageError::NotFound` during legacy JSONL session fallback in `SessionManager::load_session_from_bundle` to `SessionManagerError::NotFound` (404) instead of `BuildFailed` (500), and isolated `SessionManager` tests (`resolve_nonexistent_permission_errors`, `get_nonexistent_session_returns_none`, and ACP unit tests) behind `ENV_LOCK` + tempdir `EnvGuard`.

## [3.1.0] - 2026-12-20

### Changed
- Implemented RFC-0010: synchronized SSE subscription before spawning replay tasks, consolidated legacy JSONL support into read-only `legacy_jsonl.rs`, split `runtime/rt.rs` and `sqlite/mod.rs` under 800 LOC, and eliminated dynamic production `.unwrap()`/`.expect()` calls.

## [3.0.0] - 2026-12-20

### Added
- Implemented RFC-0009: `PermissionMode::Auto` safety classifier, `HookDecision::Defer`, MCP stdio binary SHA-256 pinning and default `ScanMcpInjection` `PostToolUse` hook, cross-session `.minicoding/progress.md` (`ProgressContributor` + `progress.update`), `[provider] supports_vision` override, and Web `CommandPalette` / `Toaster` / keyboard approval (`Y`/`A`/`N`/`Esc`).

## [2.6.0] - 2026-12-20

### Added
- Implemented RFC-0008: Deferred Tool Loading (`tool.search`), `session list --limit/--all`, `session prune`, `exec --ephemeral`, always-on `PromptPipeline`, mandatory SQLite WAL core backend, recursive Shadow Git excludes (`**/node_modules`), and zero-poll background shell output waiting.

## [2.5.0] - 2026-12-20

### Added
- Implemented RFC-0007: Windows 10/11 AppContainer/LPAC hardening (`HANDLE_LIST`, safe toolchain read-only ACEs), std `File::try_lock` replacing `fs2`, `toml 1.0`, first-launch interactive `init`, single-source SQLite `auto_memories`, read-only JSONL import + `session export`, Shadow Git primary `/undo`, and 3-mode `eval/ablation.py` guard.

## [2.4.0] - 2026-12-20

### Added
- Implemented RFC-0006: Windows 10/11 native AppContainer + Low Integrity MIC sandbox, SQLite FTS5 memory retrieval, shared `util::terminal`, Shadow Git `workspace_diff`, subagent `ToolProfile` pruning, and parameterized `SKILL.md` recipes.

## [2.3.0] - 2026-12-16

### Added
- **Providers**: Persisted `ContentBlock::Thinking { thinking, signature }` and `Delta::ThinkingSignature` to unblock Anthropic Extended Thinking + Tool Use multi-hop execution; added native `OpenAiResponsesProvider` (`/v1/responses` with remote compaction declaration); unified `Usage.input_tokens` across providers (folding Anthropic cache read/write into total input).
- **Routing & Tool Ergonomics**: Wired `[provider.roles]` (`RoleRouter` for `summarizer`, `fast_search`, `planner`, `reviewer`) and anti-bloat `[tools] profile` (`minimal` | `standard` | `full`) across SDK, Server, Subagent, Review Sensor, and `/context` breakdown.
- **Context & Harness**: Added L1 stale `fs.read` detection & priority masking; added Silent-Success passing test output compaction in `ToolOutputSpillMiddleware`; added actionable Hashline slice hints on `fs.edit` / `fs.multiedit` errors; rolled subagent `SessionCostStats` up into parent session cost & `max_budget_usd` guardrail.
- **Security**: Protected `.minicoding/` and Host-Side Handoff configs (`.cargo/config*`, `.vscode/*`, `.github/workflows/*`, `.husky/*`, `.gitmodules`, `.envrc`, `.npmrc`, `.pypirc`, `pip.conf`, `.pre-commit-config.*`); blocked encoded shell pipelines (`base64`/`xxd`/`gunzip` into shell/interpreter) and PowerShell `-enc`/`-EncodedCommand` in Shell AST; added HTTP `Host` header DNS-rebinding guard; added project-scoped declarative `.minicoding/permissions.toml` (auto-generated by `minicoding init`); enforced 4 GiB `JOB_OBJECT_LIMIT_JOB_MEMORY` on Windows Job Object.
- **Web & Eval**: Added HTTP/Web multimodal image attachments, persisted `Thinking` collapsible rendering, engineering grid background (`GridBackground.tsx`), and reproducible A/B ablation harness (`eval/ablation.py`).
- **Docs**: Reorganized documentation into concise v2.3 authoritative docs, `docs/rfcs/`, and `docs/archive/`.

### Fixed
- Forwarded `supports_remote_compaction()` through `RetryProvider` and added initial stream-item retry probing for fallible SSE errors (`overloaded_error`, `response.failed`).
- Fixed UTF-8 handling in `eval/` Python scripts on Windows and cross-platform `gen-types` script in `crates/minicoding-web/package.json`.

## [2.2.0] - 2026-12-15

### Added
- Wired SQLite single-transaction `AtomicSessionOutbox` into `Runtime`, `[[provider.fallbacks]]` (`FallbackProvider`), and `CompactionPhase::{MidTurn, ModelSwitch}`.
- Added dynamic `ModelCatalog` (`~/.minicoding/models.json` override), `/cost` real-time spend tracking, `max_budget_usd` hard budget guardrail, and zero-dependency multimodal `Attachment` pipeline.
- Added independent read-only Code Review Sensor (`minicoding review` / `exec --review`), AST-guarded worktree setup hook, `minicoding init` onboarding wizard, colored permission Diff previews, HTTP Control API (`/compact`, `/context`, `/rewind`, `/redo-rewind`, `/cost`, `/steer`), and expanded 8-task benchmark suite.

## [2.1.0] - 2026-12-15

### Added
- Orthogonal V2 compaction pipeline (high/low watermark hysteresis, L1 observation masking, L2 continuous prefix structured summary, L3 atomic tool-group truncation, `/compact`, `/context`).
- Hashline / checksum line-addressed editing (`fs.read(with_hashes=true)` + `fs.edit` / `fs.multiedit`).
- Mid-Turn Steering (`/steer`) and bounded `follow_up` queue on `SessionActor`.
- Independent Shadow Git checkpoints (`/rewind` / `/redo-rewind`), Agent LSP Client + post-edit diagnostics middleware, pure-Rust `repo.map`, Verification Gate (`--verify`), `ProviderTransform`, and TOML Recipes (`minicoding recipe`).

## [2.0.0] - 2026-12-14

### Changed
- Consolidated 18 Cargo crates into a strict unidirectional `7+1` DAG (`minicoding-core`, `minicoding-protocol`, `minicoding-sandbox`, `minicoding-providers`, `minicoding-store`, `minicoding-tools`, `minicoding-app`, plus `minicoding-desktop` and `minicoding-web`).
- Replaced heuristic shell blacklist with a zero-dependency pure-Rust POSIX/Bash recursive-descent Shell AST analyzer.
- Migrated runtime concurrency to Per-Session Actor (`SessionActor` / `SessionHandle`) with atomic `WorkspaceSnapshot`.
- Added SQLite WAL + FTS5 storage backend, Linux Bubblewrap sandbox support, `ToolOutputSpillMiddleware` + `spill.read`, MCP deferred tool discovery, `docs/config.schema.json`, and automated architecture/security invariant gates (`eval/test_arch_invariants.py`).

## [1.0.0] - 2026-09-04

First stable release. The full feature set is in place and the API surface is considered stable:

- Agent loop with parallel/serial tool scheduling, plan mode, and typed subagents.
- Permission model (policy + prompter) with an un-overridable builtin blacklist, and OS-level sandbox (Landlock/seccomp on Linux, Seatbelt on macOS, Job Object on Windows).
- Context management with four-level compaction, circuit breaking, and long/auto/session memory.
- Multi-provider LLM support (OpenAI/Anthropic/Ollama), MCP client and server, hooks with asyncRewake, file-change journal with `/undo`.
- Four frontends sharing one Rust backend: CLI, TUI, HTTP/SSE server, and Web/desktop (Tauri).
- Declarative `SKILL.md` skills, OpenTelemetry tracing, JSONL storage, and audit logging.

## [0.5.2] - 2026-09-01

### Performance
- Web: optimized streaming render path (batched token flush, memoized message rows).

## [0.5.1] - 2026-09-01

### Fixed
- Web: render reasoning inline at its message position instead of appending to the end.

## [0.5.0] - 2026-09-01

### Added
- Skills: declarative `SKILL.md` skill system with progressive disclosure.
- Web: persist reasoning across `message_appended`; readability and observability timeline for tool activity.

### Fixed
- Web: blank AI-message rendering; tool-call readability.

## [0.4.0] - 2026-08-31

### Added
- CLI: `memory list`/`read`/`clear` subcommands.

### Fixed
- Sandbox: fail-closed when unavailable; `full-access` requires explicit confirmation.
- Web: out-of-the-box 401 on first run; token input in the UI.
- Context: output reservation driven by provider `max_output`; single source of truth for `context_window`.
- Providers: capability drift guard; `Retry-After` clamped to `max_backoff_ms`.
- Core: first-message role normalization (Anthropic requires leading `user`).
- Storage: directory permissions tightened to `0700`.
- Server: CORS hardened with `Vary: Origin`.
- Docs: honest disclosure for Windows/seccomp claims.

## [0.3.11] - 2026-08-31

### Security
- Memory/AGENTS.md injection boundary escaping.
- Consistent redaction coverage (`fs.grep` now redacts).
- Permission persistence scoped by workdir with TTL expiry.

### Reliability
- Feature gating effective; capability set discoverable.
- Compression trigger and threshold use a single measure (no false circuit-break on healthy sessions).

### Fixed
- TUI: panic hook forces `ratatui::restore`.
- Providers: Ollama `tool_call` index collision across lines.
- Web: React `ErrorBoundary` prevents blank screens.

## [0.3.10] - 2026-08-30

### Security / Reliability
- Storage: crash half-line freeze handling; `mkdir` path-escape blocked.
- MCP: approval by command fingerprint (not name only); remote tool-result output cap; stderr injection guard.
- Policy: shell blacklist hardened against adversarial payloads; read-only/harmless commands auto-allowed in Default mode.
- Sandbox: network hint on legacy kernels; `.git` transform protection.

### Fixed
- Providers: `ApproxTokenizer` underestimation closed; `context_window` overridable; Ollama `num_ctx`-aware window.
- Context: calibration measure unified; heuristic summary marks truncated messages; low-quality awareness.
- Memory: AutoMemory staleness governance (source-file fingerprint).
- Server: body limit; `~` path rejection; `create_new` for writes.
- Storage: `SeqGap` downgraded to warn-and-continue; `acquire_blocking` timeout; JSONL single-line cap.

### New Features
- TUI: `/tokens` `/status` `/model` `/plan` `/undo` slash commands.
- Web/TUI: tool-result folding, stuck-turn cancel, persistent input history.

## [0.3.9] - 2026-08-28

### Performance
- Core: tool-call wave scheduling — adjacent read-only calls run in parallel.

### Security / Reliability
- Journal: symlink-escape blocked; shell hang/redaction fixes; C-22 second confirmation wired through Web.
- Context: emergency `ContextLength` compaction; capability probing.

### Fixed
- Server: permission amplification on resolve; turn queue cap.
- Sandbox: seccomp `io_uring`; retrieval overwrite warning; MCP tool audit.

## [0.3.8] - 2026-08-28

### Security
- Credential allowlist completed; MCP tool auditing.
- Anthropic capabilities aligned; retry jitter uses PRNG.
- `web.search` per-hop redirect handling; `web.fetch` configurable body cap.

### Fixed
- Context revision staleness guarded; docs disclose behavior accurately.

## [0.3.7] - 2026-08-28

### Security
- Memory/policy/sandbox/providers/tools: security P0/P1 fixes.
- Storage/server: persistence and frontend fixes.
- Context/memory: compaction and retrieval fixes.

### Fixed
- Cross-platform CI: `subtract_denied` dead code; stale generated DTOs.
- Memory: `@import` containment uses `canonicalize_within` (macOS/Windows).

## [0.3.6] - 2026-08-27

### Security
- Policy/sandbox/hooks/memory: security P0/P1 fixes.
- Tools/providers/core: tool and provider fixes.
- Journal: byte budget (32 MiB) in addition to entry count.

### Fixed
- Cross-platform CI: Windows dead code; macOS test sync.
- Memory: `@import` containment Windows false-positive.

## [0.3.5] - 2026-08-26

### Security
- Policy: dangerous-command blacklist adversarial hardening.
- Runtime: correctness fixes across providers, context, server, MCP, hooks.

### Fixed
- Frontends: permission dialog options wired through; sidecar crash notification.

## [0.3.4] - 2026-08-25

### Security
- Policy/sandbox/journal/storage/core: security fixes.
- Runtime: core/tools/mcp/server/cli/sdk fixes.
- Context/memory: budget, pairing repair, half-open breaker, memory hardening.

### Fixed
- Providers/tools/mcp: provider-layer fixes.
- Frontends: four-form (server/web/cli/tui/desktop) fixes.

## [0.3.3] - 2026-08-25

### Fixed
- Windows compile failures; typos gate.
- Sandbox: `JobHandle` `Send`/`Sync`.

## [0.3.2] - 2026-08-25

### Fixed
- Desktop: sidecar WebView origin allowlisted (all HTTP requests were failing).

## [0.3.1] - 2026-08-24

### Fixed
- Desktop: window close exits app and terminates sidecar (PID fallback).
- Web/server: new-session failures surfaced; workdir pre-validated.

## [0.3.0] - 2026-08-24

### Added
- Hooks: full lifecycle wiring; MCP supervisor with read-only default.
- Policy/core/web: `AllowAlways`/`DenyAlways` persistence across four frontends.
- CLI/core: `/model` command, `@file` references, path-granular decision persistence.
- Providers/core: cost engineering — prompt caching, thinking config, `count_tokens` calibration.
- Sandbox: Linux/macOS child processes default to no network under ReadOnly/WorkspaceWrite.

### Fixed
- TUI/web/desktop: scrollback + visible-region render, event guards, Desktop CSP.

## [0.2.33] - 2026-08-22

### Added
- Server/web: protocol contract and observability.
- Policy/tools: permission and resource hardening.

### Fixed
- Core/policy/hooks: architecture governance.

## [0.2.31] - 2026-08-21

### Added
- Storage: concurrency-safe message stream with single-bad-line tolerance.
- Core: session step-boundary event persistence.
- Context: compression reference chain traceability.
- Sandbox: structured denial passthrough.
- Providers: credential re-resolution + stale-config write protection.
- Tools: render-intent output declarations.

### Fixed
- Providers: SSE event-boundary CRLF normalization.
- Core: dangling `tool_calls` backfill.

## [0.2.30] - 2026-08-19

### Added
- Web: settings panel for model parameters and context configuration.
- Web: light/dark theme refresh.

## [0.2.29] - 2026-08-17

### Fixed
- Server: NDJSON/ACP deadlock during a turn (permission commands not consumed).
- CLI/policy: non-interactive auto-approve; relative-path fallback.

### Added
- Web: input-history navigation with arrow keys.

## [0.2.x] - 2026-08-05 → 2026-08-15

### Added
- Desktop (Tauri): cross-platform packaging, sidecar lifecycle, in-app settings.
- Web: optimistic message update; task snapshot over HTTP; runtime tool progress/cancel; detailed logging.
- Sandbox: init-failure fallback prompt to run outside sandbox.
- Server/web: session lazy restore; Plan-mode entry.

### Fixed
- Numerous desktop build/runtime issues across macOS/Windows/Linux.
- SSE UTF-8 mojibake; sidecar port output.

## [0.2.0] - 2026-08-04

### Added
- Desktop release pipeline; `cargo dist` cross-platform binaries.
- Observability improvements.
- Replay; macOS/Windows sandbox; backup and worktree; config watcher; contributors; ACP/LSP adapters; protocol and SDK.

## [0.1.0] - 2026-08-03

### Added
- Initial feature set: single-turn CLI, agent loop, tools, memory, tasks, MCP, sandbox, hooks, plan, subagents, providers, TUI.
