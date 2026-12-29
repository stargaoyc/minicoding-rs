# Changelog

All notable changes to `minicoding-rs` are documented here.
Versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added
- **Twenty-Fifth-Pass Web Context Compaction Divider (`compacted_through_message_id`)**: tracked the last original message covered by L2/L3 compaction in `ContextManagerImpl` (preserved while SQLite keeps full history, cleared on non-summarized `restore`), surfaced `compacted_through_message_id` in `GET /sessions/{id}`, and rendered a visual divider (`此处以上已压缩为交接摘要（保留历史可查阅）`) with subtle archived-history styling in `MessageList.tsx` (including when boundaries land on tool-call groups).
- **Twenty-Fourth-Pass Cross-Session Sidebar Badges, Single-Key CLI Approval, `Shift+Tab` Mode Toggle & Layered Web Denial Cards**: extended `SessionMeta` with `turn_running` and `pending_permissions_count` (hydrated live in `session_restore.rs`) with smart 3s/10s polling in `useSessions.ts` and live amber `待审批` / blue `运行中` badges in `Sidebar.tsx`; added `SingleKeyInteractivePrompter` (`cli/prompter.rs`) with RAII `RawModeGuard` + `CancelOnDrop` 50ms polling for enterless `y/a/n/N/Esc/Ctrl-C` approval without eating subsequent REPL keys; bound `Shift+Tab` across CLI REPL (`interactive.rs`) and Web (`ChatInput.tsx`/`App.tsx`) to toggle `Plan` ↔ `Auto`; and added `denialParser.ts` to render layered `[policy:L0]`/`[project_rules]`/`[policy:persist]`/`[hook:<name>]`/`[sandbox:<platform>]`/`[user_denied]` cards with concise human summaries, actionable suggestions, and collapsible technical details in `ToolActivityGroup.tsx` and `MessageBubble.tsx`.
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
- **Twenty-Third-Pass Persistent SQLite Task Store (`session_tasks`), End-to-End `Arc<str>` `EventKind`, Async Workdir Rule Reload & Independent Conversation Rewind Anchors**: sunk `TaskStore`/`TaskPatch`/`apply_task_patch` into `minicoding-core::storage::task` and added `SqliteTaskStore` (`state.db::session_tasks` with WAL read-pool queries, cascade deletion on session delete/prune, and batch sidebar/lazy-restore hydration in `SessionManager`), replacing ephemeral restart-lost task lists; switched `minicoding-protocol::EventKind::Token`/`ReasoningDelta` to `Arc<str>` (`serde/rc`) for end-to-end zero-copy multi-SSE streaming; offloaded `switch_workdir` `AGENTS.md`/`CLAUDE.md` reloads to `spawn_blocking` via `ContextManager::set_workdir_hint_async`; and tracked independent `turn_msg_anchors` + `redo_conv_only_stack` so `RewindMode::ConversationOnly` and `/redo-rewind` remain exact on pure Q&A turns with lazy Shadow Git checkpoints.
- **Twentieth-Pass Pure OpenAI Protocol Consolidation, Zero Hardcoded Models & 4 Performance Architecture Upgrades**: removed `anthropic.rs`, `ollama.rs`, and `common/ndjson.rs` to unify `minicoding-providers` on pure OpenAI protocols (`/v1/chat/completions` and `/v1/responses`) with automatic keyless loopback support (`is_loopback_api_base`) for local Ollama (`/v1`), vLLM, and LM Studio without leaking host `OPENAI_API_KEY` (C-04); removed all hardcoded legacy default model names across Rust config, `minicoding init`, and Web UI (`SetupDialog`, `CommandPalette`, `webSettings`, `desktop`); switched `Event::Token` and `Event::ReasoningDelta` to `Arc<str>` for zero-copy multi-subscriber broadcast; added a 3-connection WAL `SQLITE_OPEN_READ_ONLY` (`PRAGMA query_only = ON`) read pool to `SqliteStore` so long FTS5/export queries never block concurrent writes; added O(Δ) incremental `ActiveFilesScanState` and fingerprinted `system_prompt_cache` (`prompt_cache_gen`) to `ContextManagerImpl` (invalidated on workdir switch and memory/rule/task mutations); and deferred Shadow Git `checkpoints.capture()` from turn start to `ensure_turn_checkpoint()` immediately before the first allowed mutating tool so pure Q&A and read-only turns incur zero TTFT overhead.
- **Unified Telemetry (`telemetry.rs`) & Clean RAII `ExitCode` Governance**: consolidated duplicate `cli/otel_init.rs` and `server/otel_init.rs` (plus TUI's `init_tui_tracing`) into a single `minicoding_app::telemetry` module (`TelemetryMode::{Cli, Server, Tui}`) with explicit `.with_writer(std::io::stderr)` to prevent ACP stdio stdout pollution and restore `server.log` rolling file output under `minicoding serve`; replaced all `std::process::exit` calls in `bin/cli.rs` and `bin/tui.rs` with `fn main() -> std::process::ExitCode` so `TracingGuard`, `LspShutdownGuard`, and `Runtime` RAII destructors always run on exit.
- **Unified `repo.map` Navigation Tool & Layered Failure Attribution**: consolidated `repo.symbol` into `repo.map` (`action: "map" | "search" | "definition" | "references" | "outline"`, default `"map"`) over the shared zero-copy `symbol_index.rs` `INDEX_CACHE`, removing duplicate `RepoSymbolTool` registration; and added deterministic layered attribution prefixes (`[policy:L0]`, `[project_rules]`, `[policy:persist]`, `[hook:<name>]`, `[user_denied]`, `[sandbox:<platform>]`) across policy, hook, and sandbox denial paths.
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
- **Forty-Ninth-Pass Post-Restart SSE Durable Replay Continuity, Worktree Setup Hook Strict Read & Pipe Drain, Deterministic `fs.glob` Cap Reporting & TUI `D` (`DenyAlways`) Shortcut**: fixed `minicoding-protocol/src/cursor.rs::classify_replay` so clients reconnecting with `Last-Event-ID < seeded_durable` still trigger durable recovery even after new live events enter the ring buffer, and appended `cursor.buffered_after(max_mapped)` in `session_mgr.rs::replay_after` so live non-persisted events are never skipped; hardened `tools/src/worktree.rs` by switching setup hook inspection to `read_file_strict_bounded_utf8` (blocking truncation bypass of L0 Shell AST blacklist), bounding stderr drain with a 2s timeout + `abort()`, redacting git `worktree add`/`cherry-pick`/`merge` stderr (C-04), and cleaning stale `NoopSubagentRunner` docs; sorted `fs.glob` results deterministically and propagated `hit_cap` to `metadata.truncated`; and wired `d`/`D` to `Decision::DenyAlways` (honoring `PromptOption::DenyAlways`) in `tui/app.rs::handle_permission_key`.
- **Forty-Eighth-Pass Cross-Origin Remote `api_base` Protection, `workdir.is_dir()`, Race-Free `SessionManager::restore_session`, Multi-Step Rewind Anchor Preservation & Web Storage/MIME Hardening**: promoted `control_api::same_url_origin` to `pub(super)` and blocked cross-origin remote `api_base` overrides in `server/http.rs::create_session` (preventing server `api_key` and OS Keyring exfiltration even on loopback binds, C-04); extracted `http_guard::resolve_session_workdir` enforcing `meta.is_dir()` while keeping `http.rs` under 900 LOC; introduced `SessionManager::insert_session_checked` so concurrent cold-session restore losers return early, injected restored `permission_mode` at runtime build time to stop appending duplicate `PermissionModeChanged` events on every reload, marked `title_generated = true` on manual rename, and cleaned stale `# Panics` docs in `session_mgr.rs` & `session_restore.rs`; upgraded `RedoConvOnlyEntry` (`rt.rs` / `rt_checkpoint.rs`) to preserve all popped anchors (`Vec<usize>`) across multi-step `/rewind` + `/redo-rewind`; upgraded `cli/commands/init.rs` template re-read to `read_file_strict_bounded_utf8`; wrapped `webSettings.ts::saveWebSettings` in `try/catch`; and deduplicated `MessageBubble.tsx` image rendering into `<AttachmentImages/>` with a safe raster MIME allowlist blocking `image/svg+xml`.
- **Forty-Seventh-Pass Workspace-Wide Strict Bounded Reads, `<post_compact_context>` CI Escape, `write_private` Symlink Guard, `lsp.symbols` Redaction & Sandbox Harness Parity**: added single-source `read_file_strict_bounded_utf8` and `read_file_strict_bounded_utf8_async` in `minicoding-core/src/util/mod.rs` and replaced remaining bare production `std/tokio::fs::read(_to_string)` calls across `post_compact.rs`, `harness.rs`, `hot_config.rs`, `persist.rs`, `terminal.rs`, `project_doc/loader.rs`, `desktop/config.rs`, `sdk/cred.rs`, `cli/commands/init.rs`, `lsp/manager.rs`, `lsp/tools.rs`, `symbol_index_render.rs`, and `symbol_index.rs` (closing metadata-to-read TOCTOU OOM and symlink-follow gaps, C-03/C-07); escaped `</post_compact_context>` case-insensitively via `util::escape_closing_tag_ci` (C-05); refused symlink overwrites inside `util::fs_private::write_private` and updated its stale doc comment; added sensitive-file `policy::redact` to `lsp.symbols` fallback extraction (`lsp/tools.rs`); and aligned `.idea`/`.mcp.json`/shim protections across `bwrap.rs` (with `symlink_metadata` guard) and `macos.rs` (removing stale tempfile Seatbelt doc comment).
- **Forty-Sixth-Pass Symlink-Safe `fs.list`, Bounded `read_editable_file` & `checkpoint.rs` State, `git.diff` Drain Timeout + UTF-8 Tail & `interactive_cmds.rs` Split (`!command` + `/handoff`)**: switched `fs/list.rs` (`list_flat` / `list_recursive`) to `symlink_metadata` and checked `ft.is_symlink()` first in `entry_type_of` (eliminating an unreachable `"symlink"` branch, exposing dangling symlinks, and returning `size: 0` so external symlink targets never leak metadata, C-03); closed metadata-to-read TOCTOU OOM windows via `File::take` in `fs/mod.rs::read_editable_file` and `util::read_file_bounded_utf8` in `checkpoint.rs::load_persisted_state`, plus symlink overwrite refusal in `checkpoint.rs::save_persisted_state`; added 2s pipe drain timeouts (`abort()` on hang) and `trim_incomplete_utf8_tail_len` on capped output in `git/diff.rs`; and split CLI REPL command handlers into `cli/session/interactive_cmds.rs` (bringing `interactive.rs` from 881 LOC down to ~765 LOC) while adding zero-token `!<cmd>` shell passthrough and symlink-safe `/handoff [topic]` structured context handoff (`.minicoding/handoff/<topic>.md`).
- **Forty-Fifth-Pass Case-Insensitive L2 Compaction Boundary Escape, Desktop Panic Log Redaction & Exec Blocklist, Symlink-Safe Bounded Legacy JSONL & `fs.read`, Markdown Export Summary, `web.fetch` UTF-8 Tail & `rt_turn` Dedup**: delegated `compress/fallback.rs::escape_boundary` to `util::escape_closing_tag_ci` blocking uppercase/mixed-case closing-tag injection (C-05); redacted panic payloads, refused symlink log overwrites, and expanded `BLOCKED_EXEC_EXTS` (`.hta`/`.reg`/`.msc`/`.jar`/`.cpl`/`.desktop`/`.url`/`.pyw`) in `minicoding-desktop/src/main.rs`; replaced unbounded reads with `read_legacy_file_safe` (symlink rejection + 64 MiB cap) in `legacy_jsonl.rs` and `read_file_bytes_bounded` (closing metadata-to-read TOCTOU OOM window, C-07) in `fs/read.rs`; rendered `meta.summary` in `store/src/export.rs::export_session_md`; trimmed incomplete multi-byte UTF-8 tails on capped HTTP bodies in `web/fetch.rs`; and removed duplicate `self.redo_order.lock().clear()` in `runtime/rt_turn.rs`.
- **Forty-Fourth-Pass `sdk/builder.rs` Loopback Cloud-Key Stripping, Pre-Decode MCP Image/Audio OOM Guard, Symlink-Safe Legacy Memory Cleanup, Pure-OpenAI Doc Hygiene & `script.rs` Split**: routed `sdk/builder.rs::inner_build_runtime` API key resolution through `sdk::cred::resolve_effective_api_key` so clap-inherited `OPENAI_API_KEY` is never leaked to loopback `--api-base` targets or loopback `[provider.roles.reviewer]` endpoints (C-04); guarded `mcp/client/security.rs::convert_one` against pre-decode OOM via `MAX_MCP_IMAGE_BASE64_BYTES` (4 MiB) and replaced full audio Base64 decoding with O(1) `estimate_base64_decoded_len` (C-07); switched legacy `long_term.md` removal in `cli/commands/memory_cmd.rs` to `symlink_metadata`; cleaned stale `anthropic`/`ollama` doc comments in `sdk/builder.rs` and `server/runtime_builder.rs`; and split `hooks/engine/script.rs` inline tests into `hooks/engine/script_tests.rs` (bringing `script.rs` from 859 LOC down to ~572 LOC).
- **Forty-Third-Pass MCP Transport Redaction, Scope Validation & Bounded Reads, `exec --output json --review` Single-JSON Contract & Skill Root Dir Entry-Count Cache**: redacted CLI args and HTTP URL userinfo/sensitive query parameters in `cli/commands/mcp.rs::transport_summary` (C-04), enforced `McpScope::Project` validation in `mcp approve`/`reject`, eliminated duplicate `load_all_configs` IO in `mcp list`, and corrected JSON config docs; closed TOCTOU OOM read windows via `util::read_file_bounded_utf8` in `mcp/config.rs` and `mcp/approval.rs`; extracted `execute_review_sensor` in `review.rs` so `exec --output json --review` embeds `"review"` and `"review_exit_code"` inside the single stdout JSON object instead of printing raw Markdown; and added per-root direct entry count tracking to `DiskSkillStore::list_skills` (`skills/mod.rs`).
- **Forty-Second-Pass Collision-Safe `tool_call_id` Sanitization, `exec.rs` TurnEnd Stream Drain, Web Sidebar Inline Rename & Provider Common Doc Hygiene**: tracked allocated IDs (`used: HashSet<String>`) and added `disambiguate_sanitized_id` in `providers/src/common/transform.rs` so distinct raw IDs like `call:1` and `call/1` never collide after character replacement; fixed a trailing token truncation race in `cli/commands/exec.rs::run_single_turn` by breaking on `Event::TurnEnd { .. }` and draining `render_task` for up to 500ms before abort; wired `useSetSessionTitle` into `Sidebar.tsx` with hover inline rename editing (`Pencil` + Enter/Esc) completing Web/CLI/ACP rename parity; and cleaned stale Anthropic/Gemini/Panics comments in `transform.rs`, `sse.rs`, and `credential.rs`.
- **Forty-First-Pass Safe Config Loading, Single-Source Loopback Key Resolver, Full-Stack Session Rename (`/rename` + `POST /sessions/{id}/title`), Same-Origin `POST /config/probe-models` + Web `SetupDialog` Discovery, Single-Task AppContainer Pipe Reader & ACP `session/load` Test Alignment**: added `read_config_file_safe` (symlink rejection + 256 KiB cap) and LKG symlink overwrite guard to `core/src/config.rs::load_config`; centralized C-04 loopback cloud-key & keyring isolation plus `env:<VAR>` expansion into `sdk/cred.rs::resolve_effective_api_key` shared by `serve.rs`, `models.rs`, and `control_api.rs`; wired `Storage::set_title` → `SqliteStore::set_title` (`title_locked = 1`) → `Runtime::set_session_title` → CLI `/rename <title>` and HTTP `POST /sessions/{id}/title`; exposed `POST /config/probe-models` with strict `same_url_origin` credential protection and integrated one-click live model discovery into Web `SetupDialog.tsx`; replaced per-chunk `tokio::fs::File::from_std` with a single `spawn_blocking` `read_std_capped_to_buffer` loop in `shell/background.rs`; and updated `acp_tests.rs` `session/load` assertions for the new `usage_update` notification line.
- **Fortieth-Pass Windows `CREATE_SUSPENDED | CREATE_NO_WINDOW` Fix, `ScriptHook` AppContainer Parity, Interactive `init` Live `/models` Selection, HTTP 409 Rewind Mapping, Skill Listing Size Validation & `shell/background.rs` Split**: fixed a Windows sandboxing bug where `script.rs` overwrote `CREATE_SUSPENDED` by calling `creation_flags(0x0800_0000)` after `driver.apply`, and combined `CREATE_SUSPENDED | CREATE_NO_WINDOW` in `minicoding-sandbox/src/windows.rs::apply` so all sandboxed Windows child processes keep both suspended-start Job/Token hardening and zero console window flash; wired `driver.spawn_sandboxed` (`run_sandboxed_script_hook`) into `hooks/engine/script.rs` for full Win10/11 AppContainer parity (C-26) and removed duplicate `creation_flags` in `git/apply.rs`; mapped post-compaction `ConversationOnly` rewind errors to HTTP `409 Conflict` in `server/control_api.rs`; reordered `minicoding init` to collect credentials first and run a 2s best-effort `probe_openai_models` lookup for numbered model selection; added per-file byte length tracking in `DiskSkillStore::list_skills` (`skills/mod.rs`); and split `shell/background.rs` tests into `shell/background_tests.rs` (bringing `background.rs` from 871 LOC down to ~602 LOC).
- **Thirty-Ninth-Pass `fs.grep` Binary Fast-Skip + Bounded Read, `ScriptHook` Drain-Timeout `killpg`, SQLite `title_locked`, ACP `usage_update` + `session_info_update` & `minicoding models probe`**: added `read_text_file_bounded_skip_binary` in `fs/grep.rs` (512-byte NUL probe + `File::take` cap closing TOCTOU OOM windows); invoked `kill_process_group` on stdout/stderr pipe drain timeouts in `hooks/engine/script.rs`; added `sessions.title_locked` column & migration in `sqlite/mod.rs` so `update_summary` never overwrites titles locked by ACP `session/set_title` (`sqlite/traits.rs`); emitted standard ACP 2026 `usage_update` (skipping zero-size windows) on `session/load` and `session/prompt` completion plus `session_info_update` on `session/set_title` across `acp_wire.rs`/`acp_handlers.rs`/`acp.rs`; and added `probe_openai_models` (with 2 MiB cap, per-hop SSRF + remote-to-loopback redirect guard, and symlink-safe `models.json` writes) exposed via `minicoding models probe` (`cli/commands/models.rs`) with loopback cloud-key stripping.
- **Thirty-Eighth-Pass ACP `session/set_title` + `minicoding acp` Shortcut, CLI Help Parity, Skill Cache & Bounded Read, ScopedRules Eviction & Pipeline Comment Hygiene**: implemented 2026-12 stabilized ACP `session/set_title` (`sessionCapabilities.title`, unloaded & mid-turn rename with whitespace normalization and SQLite persistence) across `sqlite/traits.rs`, `server/session_mgr.rs`, `server/acp_handlers.rs`, `server/acp.rs`, and `server/acp_tests.rs`; added `minicoding acp` top-level subcommand shortcut and updated `--provider` CLI help in `bin/cli.rs` & `cli/commands/serve.rs` to reflect the pure OpenAI stack (`openai` / `openai-responses`); upgraded `memory/skills/mod.rs` cache validation to `symlink_metadata` + `(mtime, len)` + `read_file_bounded_utf8`; added `evict_rules_cache_dir` in `scoped_rules.rs`; and cleaned stale `Anthropic` comments in `prompt/pipeline.rs` (also finalizing `memory/inject.rs`, `project_doc/inject.rs`, and `worktree.rs` hardening).
- **Thirty-Seventh-Pass ProjectRules & Worktree Parent-Dir Symlink + Cache Eviction, PolicyPersist Cache Hygiene, Case-Insensitive Memory/ProjectDoc Escaping, Remaining XML Attr Escaping, Bounded SymbolIndex & Legacy AutoMemory Reads & `actor.rs` Split**: checked `.minicoding` parent directory `symlink_metadata`, switched to bounded UTF-8 reads, and evicted stale cache entries on missing/symlink/oversized files in `policy/project_rules.rs` and `policy/persist.rs` (C-03/C-07); hardened `worktree.rs::run_setup_hook` with `.minicoding` parent symlink rejection, bounded UTF-8 script reading, Windows `CREATE_NO_WINDOW`, shared `util::read_pipe_capped`, and C-04 `policy::redact` on hook stderr; upgraded `memory/inject.rs` and `memory/project_doc/inject.rs` to case-insensitive `util::escape_closing_tag_ci` (C-05); applied `util::sanitize_xml_attr` to `<lsp_diagnostics>` (`lsp/middleware.rs`) and `<file_ref>` (`cli/session/interactive.rs`, C-05); closed scan-vs-read TOCTOU OOM window in `symbol_index.rs::parse_cached_file` via `read_file_bounded_utf8` and updated stale `repo.symbol` doc wording; guarded one-time legacy `auto.index.json`/`long_term.md` migration reads with `read_legacy_memory_file_safe` (symlink rejection + 512 KiB cap) in `memory/auto.rs`; and split `runtime/actor.rs` tests into `runtime/actor_tests.rs` (bringing `actor.rs` from 939 LOC down to ~740 LOC so every production `.rs` file stays well below 880 LOC).
- **Thirty-Sixth-Pass ACP Embedded-Context Escape, Shared XML Attr Sanitizer, Steering Attachment Parity, O(N) Dispatch Ordering, `fs.glob` Backslash Norm, `lsp.diagnostics` Redact & Web Cost/Context Sync**: promoted `sanitize_xml_attr` to `minicoding_core::util` (shared by `acp_wire.rs`, `harness.rs`, and `rt_stream.rs`) and escaped `</embedded_context>` case-insensitively in `acp_wire.rs::parse_acp_resource_block` (C-05); preserved multimodal attachments and `context_hint` across `server/http.rs::steer_session` (sharing `validate_send_message_body` C-07 limits) and `rt_stream.rs::drain_steering_messages` (offloaded to `spawn_blocking`); replaced O(N^2) tool-result reordering with an O(N) `HashMap` lookup in `runtime/dispatch.rs`; normalized Windows backslashes in `fs/glob.rs` patterns; applied C-04 `policy::redact` to `lsp.diagnostics` output in `lsp/tools.rs`; removed stale in-memory journal wording from `/undo` help in `util/slash.rs`; and invalidated `["cost", sessionId]` + `["context", sessionId]` on `turn_end` (`useChat.ts`) and `["cost", sessionId]` on `useCompactSession` (`useTurnControl.ts`).
- **Thirty-Fifth-Pass Desktop Config Secret-Ref & Write Lock, AppContainer Pipe Timeout Kill, Shared Sync Pipe & UTF-8 Tail Helpers, Session Export `--redact` & Web Undo/Rewind Cache Sync**: added `CONFIG_WRITE_LOCK`, symlink rejection (`ensure_not_symlink`), and `sanitize_config_api_key` in `minicoding-desktop/src/config.rs` so `env:<VAR>` references are preserved while plaintext secrets across `provider`/`small`/`fallbacks`/`roles` are stripped; terminated sandboxed process trees and aborted pipe tasks on `PIPE_DRAIN_GRACE` timeout in `shell/run.rs` and `git/apply.rs`; promoted single-source `read_std_pipe_capped` and `trim_incomplete_utf8_tail_len` in `minicoding-core/src/util/mod.rs` reused across `shell/run.rs`, `git/apply.rs`, `review.rs`, `workspace.rs`, and `interactive.rs`; loaded real session summaries and added `--redact` (`redact_messages_for_export`) in `cli/commands/session_cmd.rs`; invalidated `["context", sessionId]` and `["workspace"]` caches on undo/rewind/redo-rewind in `useTurnControl.ts`; and cleaned legacy provider wording in `cli/commands/exec.rs`.
- **Thirty-Fourth-Pass Derived Provider Loopback Key Isolation, Bounded `IDENTITY.md`, Bubblewrap Socket/Shim Parity, ACP Lifecycle Hardening, Mask Unified-Diff Parser & Post-Compact Rewind Guard**: added `resolve_derived_api_key` in `sdk/provider_setup.rs` so `[[provider.fallbacks]]`, `[provider.small]`, and `[provider.roles.*]` targeting loopback endpoints never inherit and leak cloud `OPENAI_API_KEY`, and hardened `load_identity_from_path` with symlink rejection + 64 KiB cap; updated Linux `bwrap.rs` to mask `/var/run/docker.sock`/`/run/docker.sock`/`/run/podman/podman.sock` with `/dev/null` and overlay `.claude`/`.cursor`/`.venv/bin`/`venv/bin`/`node_modules/.bin` read-only; added RAII `AcpShutdownGuard` (`shutdown_all`), switched ACP `session/cancel`, EOF cancel, and `session/delete` to `cancel_if_loaded` (avoiding cold-session lazy loads), and enforced `meta.is_dir()` on `session/new` workdir in `server/acp.rs` & `acp_handlers.rs`; cleaned stale non-OpenAI doc comments in `providers/src/common/router.rs`; upgraded `compress/mask.rs::extract_patch_paths` to reuse `unified_diff_header_lines` across both `+++` and `---` headers; and rejected stale pre-compaction `ConversationOnly` rewind fallbacks in `rt_checkpoint.rs`.
- **Thirty-Third-Pass 2026 Trust-Handoff & Container-Escape Defense, Seatbelt Socket/IDE Guard, `serve.rs` Loopback Key Isolation & `review.rs` Hygiene**: expanded `patch_rules.rs::targets_host_exec_config` to require explicit single-use approval for `.mcp.json`, `.claude/`, `.cursor/`, `.idea/`, `.venv/bin|scripts`, `venv/bin|scripts`, and `node_modules/.bin` (Trust Handoff Flaw / CVE-2026-48124 defense); added L0 Shell AST blocking in `shell_ast/analyzer.rs` for privileged `docker`/`podman`/`nerdctl` flags, host root/socket bind mounts, and shell writes to `docker.sock` / `.venv/bin` / `node_modules/.bin` (CVE-2026-73218 defense); added explicit Seatbelt denies for `/var/run/docker.sock` reads and `.claude`/`.cursor` writes in `minicoding-sandbox/src/macos.rs`; prevented `cli/commands/serve.rs` from leaking cloud `OPENAI_API_KEY` or `config.toml` remote keys when targeting a loopback `api_base` (and cleaned stale non-OpenAI doc comments); and added Windows `CREATE_NO_WINDOW` plus C-04 `redact()` on `git diff` stderr in `cli/commands/review.rs`.
- **Thirty-Second-Pass Streaming Shadow Git Blob Cap & Split, VCS Case-Insensitive Orphan Guard, Team/Handoff Excludes, Shared Unified-Diff Hunk Parser & CLI `@file` Hardening**: split `read_shadow_blob`/`compute_shadow_diff` from `checkpoint.rs` into `checkpoint_diff.rs` and replaced full `.output()` reads with bounded `Stdio::piped()` + `stdout.take(MAX_DIFF_BLOB_BYTES + 1)` streaming + kill-on-overflow (C-07); excluded `:!.minicoding/team` and `:!.minicoding/handoff` from `SHADOW_EXCLUDES` and hardened `remove_orphan_files` VCS checks to be case-insensitive with Win32 trailing dot/space trimming; deduplicated `unified_diff_header_lines` into `minicoding_core::util` shared by `patch_rules.rs` and `git/apply.rs`; and hardened `cli/session/interactive.rs` with case-insensitive `</file_ref>` escaping (C-05), dynamic per-prompt `AtFileHelper.workdir` refresh, and `resolve_under` directory completion containment.
- **Thirty-First-Pass Workspace Browse Audit Coalescing, Inline PEM Newline Alignment, Subagent Read-Only `task.list` + Bounded `.minicoding/handoff/` Collaboration & `web/fetch.rs` Split**: added 5s per-path dedup + 2s per-session async batch coalescing (`BrowseAuditCoalescer`) for read-only `workspace.list`/`workspace.read` audits in `server/workspace.rs` to reduce SQLite write churn; fixed `fs/read.rs::redact_streaming_pem_line` to break cleanly on whitespace after `BEGIN` and emit a separating newline before inline PEM body redaction; upgraded `sdk/subagent.rs` to expose read-only `task.list` backed by the parent session's `SqliteTaskStore` (bound in `sdk/builder.rs` and `server/runtime_builder.rs`, keeping `task.create`/`task.update`/`task.spawn` physically absent), inject bounded symlink-safe `.minicoding/handoff/` context (`MAX_HANDOFF_SCAN_ENTRIES=256`, `MAX_HANDOFF_FILES=8`, 16 KiB cap, control-char stripped, C-04 redacted), bound `append_shared_state_entry` reads with `read_file_bounded_utf8`, and escape `</subagent_shared_state>` / `</subagent_handoff>` case-insensitively (C-05); and split `web/fetch.rs` tests into `web/fetch_tests.rs` so every production source file stays under 900 LOC.
- **Thirtieth-Pass Bounded LSP Header Reader, Desktop Mixed-Line Redaction & Sidecar Timeout Kill, MCP Stdio `CREATE_NO_WINDOW` & Image Cap Placeholder, Doctor LPAC Gate & Shared `util::read_pipe_capped`**: replaced unbounded `AsyncBufReadExt::read_line` in `lsp/transport.rs` with bounded `fill_buf`/`consume` reading (`read_header_line_bounded`, C-07); redacted prefix and tail alongside `SERVER_TOKEN=` in `desktop/sidecar.rs::redact_token_line`, added `kill_sidecar(app)` cleanup on Tauri startup timeout/failure, and attached `Stdio::null()` to `taskkill`/`kill`; added Windows `CREATE_NO_WINDOW` in `mcp/client/rmcp.rs` and replaced oversized `ToolContent::Image` payloads with a `[image omitted: exceeds output cap]` placeholder instead of corrupting binary bytes in `mcp/client/wrapper.rs`; gated Windows `doctor` LPAC availability on `win_caps.appcontainer_available`; dropped unused `t.description.len()` from the system prompt cache fingerprint in `manager_helpers.rs`; and consolidated duplicate async pipe readers into `minicoding_core::util::read_pipe_capped`.
- **Twenty-Ninth-Pass ToolSummary Token Deduplication, Ordered LIFO Rewind/Redo + Snapshot Persistence, CLI Prompt Lock, `fs.grep` Path Globs, Windows `CREATE_NO_WINDOW` Parity, Hook Pipe/Stderr Hardening & SSE Lagged Close**: trimmed `ToolSummaryContributor` (`tool_summary.rs`) to emit only unexpanded deferred tool names (removing duplicated `name + description` already sent via `body["tools"]`, saving prefix context budget on small-window models) and upgraded `skill_summary.rs::sanitize_description` to strip all control characters; introduced `RedoKind` + `redo_order` across `rt.rs`/`builder.rs`/`rt_turn.rs`/`rt_checkpoint.rs`, preserved/restored `compacted_through_message_id` on rewind/redo, pruned stale `turn_msg_anchors`, persisted snapshots after every `ctx.restore(...)`, and aligned `/undo` redo placeholders; added process-wide `PROMPT_LOCK` in `cli/prompter.rs` to serialize concurrent single-key approvals; supported relative path globs and forward-slash normalization in `fs/grep.rs`; added Windows `CREATE_NO_WINDOW` (`0x0800_0000`) across `shell/mod.rs`, `git/apply.rs`, `git/diff.rs`, `worktree.rs`, and `hooks/engine/script.rs`; extracted `build_git_diff_command` in `git/diff.rs`, aborted timed-out `stdout_task`/`stderr_task` and redacted Hook `stderr` in `hooks/engine/script.rs` (C-04); broke the SSE live loop after sending `RehydrateRequired` on `RecvError::Lagged` (`server/sse.rs`); guarded `workspace_switch` with `session.is_closed()` and sorted `workspace_list` over a bounded `MAX_SCAN_ENTRIES` window before truncation (`server/workspace.rs`); and moved `handle_oversize`/`effective_compact_threshold` into `manager_helpers.rs` to keep `manager.rs` below 900 LOC.
- **Twenty-Eighth-Pass Active-Context Backfill, Cold-Session Delete Fast-Path, Closed-Session Undo Guard, Streaming PEM Redaction & Safe TOML Init Escaping**: switched `rt_turn.rs::backfill_missing_tool_results` from full `storage.load()` to `self.ctx.snapshot().await` (eliminating O(N) disk reads and post-rewind future `tool_calls` resurrection); added `SessionManager::cancel_if_loaded` and `ServerSession::is_closed` so `DELETE /sessions/{id}` no longer lazy-loads cold sessions and queued `/undo` skips deleted sessions in `http.rs` (also cleaning stale comments); tracked PEM/OpenSSH private-key block state (`advance_pem_block_state` / `redact_streaming_pem_line`) across skipped lines before `offset` in `fs/read.rs::read_large_file_segment` (C-04); and stripped control characters (`\r`/`\n`) plus switched to single-occurrence `replacen` via `escape_toml_basic_string` in `cli/commands/init.rs`.
- **Twenty-Seventh-Pass Responses API Refusal/ContentFilter/InlineArgs, Shared Context-Length/Reasoning Helpers & Full 10-Task Real Ablation Baseline**: handled `response.refusal.delta`/`done`, `response.incomplete` `incomplete_details.reason == "content_filter"` (without emitting duplicate `Stop`), and inline `item.arguments` on `response.output_item.added` in `openai_responses.rs`; unified case-insensitive `is_context_length_error_body` (covering `prompt is too long` / `input is too long` / `exceeds the context window` / `too many tokens`) and `is_reasoning_model_name` across `openai.rs` and `openai_responses.rs`; cleaned legacy multi-provider wording in `common/stream_runner.rs`; and published the verified 10-task cross-language real ablation baseline (`agnes-3.0-flash`: `baseline` 8/10 80.0% → `v2-standard` 9/10 90.0% → `v2-full` 10/10 100.0%, 94.3% Prompt Cache hit rate, $0.01797 total).
- **Twenty-Sixth-Pass Persistent Compaction Anchor, Model-Switch UI Invalidation, `ts-rs` DTO Parity Guards & Loopback Real Ablation**: persisted `compacted_through_message_id` inside `SessionState` (`snapshot.rs`) via immediate `persist_snapshot_now()` after manual, model-switch, or auto L2/L3 compaction (`rt_checkpoint.rs`/`rt.rs`/`rt_turn.rs`) and restored it in `session_mgr.rs`/`session_restore.rs` so Web compaction dividers survive restarts and idle eviction; invalidated `["messages", sessionId]` and `["context", sessionId]` in `useTurnControl.ts::useSetSessionModel` so shrinking-window model switches immediately refresh the compaction divider and context breakdown; added `ts-rs` drift tests for `SessionMeta.ts` (`minicoding-core`) and `GetSessionResponse.ts` (`minicoding-app`); and updated `eval/ablation.py` to support keyless loopback `--api-base` real runs and unified `repo.map` wording.
- **Twenty-Fifth-Pass Loopback Cloud-Key Leak Guard, AppContainer Fallback, Remaining Prompter Cancels, Verification Gate Hardening & O(1) `SseStream` Cursor**: stripped inherited cloud `OPENAI_API_KEY` when overriding `api_base` to a loopback endpoint in `server/http.rs` and `sdk/builder.rs` (C-04); matched `"sandbox spawn failed"` in `denial.rs::is_sandbox_setup_failure` so Windows AppContainer setup failures reach the C-22 fallback prompt; wrapped the remaining `prompter.prompt` awaits in `denial.rs` and `workdir.rs` with `tokio::select!` cancellation; escaped `</verification_failed>` in `rt_stream.rs` (C-05) and skipped automatic verification gates in `Plan`/`ReadOnly` modes in `rt_turn.rs`; and replaced per-event `Vec::drain(..end)` memmoves in `providers/src/common/sse.rs` with an amortized O(1) `read_pos` cursor.
- **Twenty-Fourth-Pass Readonly Task Cache Invalidation, Bounded Actor Shutdown, Non-Blocking Summarize & Preventive File Splits**: invalidated `system_prompt_cache` in `dispatch.rs::run_readonly_bucket` after successful `task.create`/`task.update` calls; added a 5s timeout + `abort()` fallback in `actor.rs::drain_on_shutdown` and offloaded `SessionCommand::Summarize` to `tokio::spawn` so 30s LLM summaries never block `CancelTurn`/`Steer`/`Shutdown`; hardened `checkpoint.rs::sanitized_git_command` with `Stdio::null()` and Windows `CREATE_NO_WINDOW`; and split `build_base_system_prompt` out of `manager.rs` into `manager_helpers.rs` and permission helpers out of `permission.rs` into `permission_exec.rs` to keep all production modules well below 900 LOC.
- **Twenty-Second-Pass Cancel-Safe Prompter Await, Empty-Model Fail-Fast, Hot-Config Mtime Fast-Path & Workspace-Switch Rule Reload**: wrapped `prompter.prompt(...)` with `tokio::select!` on turn cancellation in `permission.rs`, `dispatch.rs`, and `ui.rs` so cancelling during approval or `ui.ask` immediately emits `PermissionResolved` and never hangs; added fail-fast validation with actionable Chinese guidance when `config.provider.model` is empty in `sdk/builder.rs` and `server/runtime_builder.rs`; added O(1) `(mtime, len)` fast-path skipping (`last_config_stamp`), symlink/256 KiB guards, and `set_context_window` synchronization on hot model reload in `hot_config.rs`; injected `with_project_doc_loader` into `ContextManagerImpl` so `switch_workdir` immediately reloads the new workspace's `AGENTS.md`/`CLAUDE.md`; and unified `catalog_sync.rs` and `ui.rs` URL SSRF validation onto `minicoding_core::util::net`.
- **Twenty-First-Pass Windows Backslash Allowlist Hardening, Shared Gateway SSRF Core, Desktop Atomic Save & Test Alignment**: closed a Windows Shell AST allowlist bypass in `analyzer_allow.rs` where POSIX unescaping of unquoted backslashes (`cat ..\.env`, `type \Windows\win.ini`, `pytest \tmp\evil.py`) could pass `is_harmless_command`/`is_safe_auto_dev_command` (mirroring `analyzer.rs`'s `word_lower_for_analysis` + raw redirect/write checks); deduplicated IPv4/IPv6-tunnel SSRF blocking into `minicoding_core::util::net` shared by `mcp/client/security.rs` and `server/http_guard.rs`; upgraded `minicoding-desktop` `save_context_config` to unique atomic temp files (`unique_tmp_path` + error cleanup), added symlink/16 KiB bounds in desktop `load_api_key`, and hid the PowerShell console (`CREATE_NO_WINDOW`) with control-char stripping in `show_error_dialog`; updated `web/search.rs` to switch to GET on 301/302/303 redirects with a 2048-byte URL cap and `max_results` `1..=20` clamp; and aligned `web::fetch` XHTML-to-Markdown and `worktree` sanitized `subagent-` branch unit tests.
- **Nineteenth-Pass `plan.exit` Approval Guard, Subagent/Worktree Cascade Cancel, Session `api_base` SSRF & AppContainer Background Shell Parity**: required explicit user confirmation (`Verdict::Ask`, no `AllowAlways`) for `plan.exit` in `BuiltinPolicy::check_plan_exit`, emitted `PermissionRequested`/`PermissionResolved` events on read-only `Verdict::Ask` in `dispatch.rs`, and enforced `validate_allowed_prompts` (max 16 entries, non-empty, L0 Shell AST blacklist) in `plan/exit.rs`; added RAII `ChildTurnCancelGuard` + `spec.max_iters`/`spec.model` enforcement in `sdk/subagent.rs`, parent `canceller` listening & `1..=100` `max_iters` validation in `task/spawn.rs`, and RAII `WorktreeCancelGuard` in `worktree.rs` to eliminate orphaned subagents/worktrees on cancellation; added `validate_session_api_base` (blocking non-HTTP schemes, cloud metadata, link-local/unspecified/multicast, and IPv6 tunneling SSRF) and forbade custom `api_base` overrides on non-loopback binds in `server/http.rs` (also removing duplicate permission-mode audit writes); wired `driver.spawn_sandboxed` into `shell/background.rs` for full Win10/11 AppContainer parity across `shell.run`/`git.apply`/`shell.background`; and enforced symlink + 64 MiB caps in `sqlite/migrate.rs`.
- **Eighteenth-Pass MCP Config/Approval Hardening, HTTP Graceful Shutdown & Actor Teardown**: rejected symlinks (file and `.minicoding` parent) and enforced a 256 KiB cap in `mcp/config.rs::read_mcp_config_safe`; hardened `mcp/approval.rs::FileChoicesStore` with an in-process write mutex (`CHOICES_WRITE_LOCK`), unique atomic `0600` temp files (`write_private` + cleanup on error), and symlink/512 KiB limits; added `with_graceful_shutdown(server_shutdown_signal())` (Ctrl-C / SIGTERM) and `SessionManager::shutdown_all()` in `server/http.rs` so `_lsp_guard`, `_otel_guard`, and active sessions tear down cleanly; cancelled `root_cancel_token` inside `SessionActor::drain_on_shutdown`; and isolated Windows `doctor.rs::probe_command_exists` with `sanitized_env()` and `CREATE_NO_WINDOW`.
- **Seventeenth-Pass Desktop Sidecar Deadlock/Redaction, MCP Graceful Shutdown, CLI One-Shot MCP & Dead-Code Cleanup**: started `stderr` draining before waiting for the sidecar listening port in `minicoding-desktop/src/sidecar.rs` (preventing 4 KiB pipe deadlocks), redacted Tauri `CommandEvent::Stderr` logs (C-04), and force-killed replaced sidecar PIDs; wired `McpClient::shutdown().await` on partial startup failures and supervisor cancellation (`mcp_setup.rs`); attached MCP tools in CLI one-shot mode (`bin/cli.rs`) with `NonInteractivePrompter`; removed dead `SessionManager::resolve_permission_loaded_only` and cancelled `runtime.root_cancel_token()` on `SessionManager::delete()`; and used `saturating_add` in `bounded_io::read_line_bounded`.
- **Sixteenth-Pass ACP 1.0 Locations, MCP ReadOnly Inflight, SSRF IPv6 Tunnels & `fs.list` Truncation Order**: resolved relative tool paths against session `workdir` and converted 0-based `fs.read` `offset` to 1-based line numbers (`offset + 1`) in ACP `session/update` `locations`; restricted `RmcpClient::call` `inflight` deduplication strictly to `ToolHint::ReadOnly` tools so concurrent side-effecting MCP calls are never silently coalesced; blocked IPv6 tunneling (NAT64, 6to4, IPv4-compatible, Teredo) and multicast SSRF plus `MINICODING_*`/`DATABASE_URL`/`REDIS_URL`/`*_CREDENTIAL(S)` host env expansion in `mcp/client/security.rs`; reserved directory truncation notice budget prior to `truncate_output` in `fs.list`; and upgraded `</hook>` boundary escaping in `hooks/engine/registry.rs` to case-insensitive `escape_closing_tag_ci`.
- **Fifteenth-Pass AppContainer `git.apply` Parity, Credential Singleflight, Strict Host Parser, Skill Boundary Escape & Atomic CLI Creds**: added `pipe_stdin` / `SandboxedProcess::stdin` to `minicoding-core` & `windows_appcontainer.rs` and wired `git.apply` to `driver.spawn_sandboxed` so Windows `git.apply` shares Tier 2 AppContainer isolation; added `refresh_lock` singleflight double-checking in `CredentialResolver::resolve` to prevent concurrent keyring thundering herds; propagated early-cap truncation notices and `metadata.truncated` in `fs.list`; replaced loose `strip_host_port` with strict `parse_host_header` in `http_guard.rs` (blocking `localhost:8080@evil.com`, `[::1]evil`, and invalid ports); escaped `</skill_output>` case-insensitively and offloaded `skill.list`/`skill.read` disk I/O to `spawn_blocking` in `tools/skills/mod.rs`; and replaced the `0644`-then-`chmod` temp write in `cli/cred.rs` with atomic `0600` unique temp files (`write_private`) + stale plaintext removal on keyring store + symlink/16 KiB caps in `sdk/cred.rs`.
- **Fourteenth-Pass Permission-Mode Audit Trail, Skill Cache Invalidation & Init Symlink Guard**: recorded every `PermissionModeChanged` transition (`plan.exit` and `set_mode`) to `AuditSink` (`audit_log`) for privilege-escalation traceability (`plan_handle.rs`); fixed `DiskSkillStore::list_skills()` cache invalidation to verify root existence and per-skill `SKILL.md` mtimes so in-place edits and deleted skill directories never serve stale metadata (`skills/mod.rs`); and added `ensure_not_symlink` checks in `minicoding init` (`init.rs`) before writing `config.toml`, `.minicoding/permissions.toml`, and `AGENTS.md`.
- **Thirteenth-Pass Sandbox Parity, Skill Symlink-Dir Rejection & Policy Specificity Hardening**: masked host credential directories and files (`--tmpfs` / `--ro-bind /dev/null`) in Linux Bubblewrap (`bwrap.rs`) using `credential_dir_deny_paths()` (extended in `hardening.rs` with `.kube`, `.netrc`, `_netrc`, and `.minicoding/credentials`); switched macOS Seatbelt (`macos.rs`) from external tempfiles (`SANDBOX_NAMED_EXTERNAL`, which leaked `.sb` files after write-deny took effect) to in-memory `SANDBOX_INLINE_PROFILE` (`flags = 0`, zero tempfile leaks and zero `pre_exec` allocations); rejected symlink `.minicoding/`, `skills/`, and `<skill>/` directories in `DiskSkillStore` (`skills/mod.rs`); and lexically normalized paths + scored normalized prefix lengths in `PolicyPersist::decision_for_path` while guarding `PolicyPersist::mutate` against symlinks and oversized files.
- **Eleventh & Twelfth-Pass Dead-Code/Duplicate Elimination, Zero-Copy Symbol Index, Sensitive Hashline Guard, Windows Shell AST & SQLite Lock-Order Hardening**: removed dead `lines_to_deltas` (`stream_runner.rs`), dead `effective_context_window` (`providers/common/mod.rs`, unified onto `resolve_context_window_with_override`), and dead `policy/engine/ssrf.rs` (dropping unused `url` dep from `minicoding-core`); deduplicated `escape_closing_tag_ci` across core/providers/tools/review; eliminated `Vec<Message>` cloning in `hard_truncate.rs` via `extend_prefix_to_group_boundary_by`; added O(1) bounded single-line streaming (`read_or_skip_line_bounded`) in `spill.rs`, full stderr draining in `review.rs`, and unconditional `redo_messages_stack` + checkpoint `redo_stack` clearing on new turns; eliminated `fs.read(with_hashes=true)` vs `fs.edit`/`fs.multiedit` Checksum deadlocks on redacted sensitive files via `sensitive_redacted_hashline_guard` and explicit redacted-view notices (plus symlink-name redaction parity and removing wasted `lines().collect()`); switched `symbol_index.rs` & `repo_map.rs` snapshots to zero-copy `Arc<[SymbolEntry]>` / `Arc<HashSet<String>>` (with sensitive-file redaction); enabled `LspClientManager` `Notify` waiters before `sync_document` with a 2 MiB doc cap (`MAX_LSP_SYNC_DOC_BYTES`); enforced symlink + size bounds on `models.json` (`8 MiB`) and checkpoint indexes (`2 MiB`) plus ancestor-symlink checks in `checkpoint::remove_orphan_files`; closed Windows Shell AST bypasses by normalizing `/` + `\` paths and `.exe`/`.cmd`/`.bat`/`.com` suffixes, unpacking `cmd /c` / `cmd /k`, and catching all PowerShell `-encodedcommand` prefixes; fixed `SqliteStore::replace_memory_corpus_if_changed` `conn -> memory_corpus_hash` lock-order TOCTOU race; and added inner-loop cancellation checks in `fs.grep`.
- **Tenth-Pass Fail-Closed Required MCP Propagation, Sandbox Wait/UTF-8, Repo-Map Focus, Web Race & Eval Anti-Cheat**: propagated `required = true` MCP startup failures to exit code `1` in both `minicoding exec` (`exec.rs`) and interactive CLI (`bin/cli.rs`) instead of continuing with a warning; killed sandboxed processes and aborted pipe readers on `wait_exit_code` errors plus trimmed split trailing UTF-8 bytes at byte cap in `shell.run`; prioritized `focus_files` ahead of `max_files` truncation in `symbol_index::snapshot_repo_map_entries` so focused modules in large repos are never dropped before PageRank; bounded `POST /sessions/{id}/compact` `focus` length to 2048 chars (`400 Bad Request`); hardened `path_sandbox.rs` tilde guard with `trim_start()`; guarded `useChat.ts` async pending-permission snapshots with `activeSessionIdRef` and cleanup cancellation against cross-session dialog bleed; and added `_restore_immutable_fixture_tests` + `__pycache__` exclusion in `eval/runner.py` to prevent benchmark reward-hacking.
- **Eighth & Ninth-Pass Subagent Security Inheritance, Bounded UTF-8 Readers, Prompt Boundary Escape & Compaction Chronology**: redacted and truncated malformed provider tool-call args in `DeltaAccumulator`; inherited parent `hook_registry` and `sandbox_fail_closed` in `InProcessSubagentRunner` (SDK + Server) and logged shared-state write failures; skipped failed (`is_error=true`) write/edit/delete/apply calls in `detect_stale_read_call_ids` (`mask.rs`); switched `spill.read` to streaming line-by-line pagination instead of reading up to 16 MiB into memory; aggregated all changed sessions (including subagent runs) in `eval/metrics.py`; centrally escaped closing boundary tags (`</{boundary}>`, case-insensitive) in `PromptPipeline::build`; added shared `read_file_bounded_utf8` to prevent unbounded reads and split-UTF-8 corruption across `progress.rs`, `scoped_rules.rs`, and `subagent.rs`; offloaded synchronous `driver.spawn_sandboxed` to `spawn_blocking` in `shell/run.rs`; wired `ctx.canceller` into `repo.map`; stripped gateway namespace prefixes and added `o5` in `TiktokenTokenizer::uses_o200k_vocab`; and preserved original chronological order for pinned messages in `hard_truncate`.
- **Seventh & Eighth-Pass Deep Security, Streaming, Hashline & Concurrency Hardening**: extended `ScanMcpInjection` to `web.fetch`/`web.search`, stripped zero-width Unicode `Cf` obfuscation, and made `</tool_output>` escaping case-insensitive; upgraded `OpenAiProvider` and `OllamaProvider` to `lines_to_deltas_fallible` to surface in-stream JSON errors instead of returning silent empty replies, stripped namespaced gateway prefixes (`openai/o3-mini`, `deepseek/deepseek-r1`) for reasoning detection, and evaluated Ollama vision against the active request model; blocked high-impact tools (`fs.delete`/`git.apply`/`web.*`/`task.spawn`/`mcp__*`) and wildcard/bare `fs.write` allow rules in `.minicoding/permissions.toml`; trimmed split multi-byte UTF-8 tails in `workspace_read` and redacted/escaped `</lsp_diagnostics>` in `LspDiagnosticsMiddleware`; fixed Hashline trailing-newline handling to avoid injecting spurious blank lines; closed SSRF gaps for IPv4/IPv6 multicast, IPv4-compatible IPv6 (`::/96`), Teredo (`2001::/32`), site-local, documentation, and discard ranges; closed symlink-to-`.env` redaction bypass and `</file_attachment>` escape in `harness.rs`; synthesized unique non-empty `tool_call_id`s in `DeltaAccumulator`; added an in-process write mutex, symlink/size caps, and slash normalization to `PolicyPersist`; and hardened `minicoding-desktop` config/credential atomic writes with unique temp paths, failure cleanup, and stale plaintext `credentials` removal on keyring recovery.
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
