# Changelog

All notable changes to `minicoding-rs` are documented here.
Versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added
- **Protocol & IDE Integration (ACP v1 / v2)**: standardized on pure ACP v1 NDJSON over stdio (`minicoding acp`), adding `session/list`, `session/load` history replay, `session/close`, `session/delete`, `session/set_title` (`session_info_update`), `usage_update`, `locations` with 1-based line numbers, multimodal `image` / `<embedded_context>` prompt blocks, and bidirectional `ui.ask` ↔ `elicitation/create` (`form` / `url`).
- **Context, Memory & Code Navigation**:
  - Added incremental delta compaction (`<previous_checkpoint>` + `<new_delta_transcript>`), soft message-count L1 micro-compaction (`soft_compact_messages`), and persistent `compacted_through_message_id` dividers in Web chat history.
  - Added index-first memory disclosure (`AutoMemoryContributor` + read-only `memory.read` tool) backed solely by SQLite `auto_memories` and FTS5 BM25.
  - Added path-scoped workspace rules (`.minicoding/rules/*.md`, `.agents/rules/*.md` with YAML frontmatter `paths`/`globs`/`priority`) and promoted `AGENTS.md` into the cacheable system prefix.
  - Added pure-Rust parallel incremental symbol indexing unified under `repo.map` (`map` / `search` / `definition` / `references` / `outline`) with automatic offline fallback for `lsp.definition`, `lsp.references`, and `lsp.symbols`.
- **Subagents, Models & UX**:
  - Added non-escalating subagent `sandbox` clamping, `max_cost_usd` budget caps, and symlink-safe `.minicoding/team/<key>.json` shared state.
  - Added `minicoding models list|sync|probe` (Models.dev catalog sync + live `/models` discovery in CLI `init` and Web `SetupDialog`), `/rename` + inline sidebar session renaming, live 429 retry countdown banners, cross-session sidebar status badges (`运行中` / `待审批`), `Shift+Tab` mode toggle (`Plan` ↔ `Auto`), single-key CLI approval (`y/a/n/N/Esc`), and layered denial attribution cards (`[policy:L0]` / `[project_rules]` / `[hook:<name>]` / `[sandbox:<platform>]`).
  - Added `cargo-binstall` metadata, Homebrew installer config, and cross-language L1–L4 evaluation & A/B ablation benchmarks (Rust, Python, JS/TS).

### Changed
- **Pure OpenAI Provider Stack**: consolidated `minicoding-providers` on `/v1/chat/completions` and `/v1/responses` with keyless loopback gateway support and zero hardcoded default model names across Rust config, CLI `init`, and Web UI.
- **Storage, Undo & Runtime Consolidation**:
  - Made SQLite WAL (`state.db`) the single primary store with a 3-connection read-only pool, persistent `session_tasks` (`SqliteTaskStore`), live `ProgressContributor` injection directly from `TaskStore` (retiring automatic `.minicoding/progress.md` workspace writes), and one-shot `minicoding session migrate` + `session export --format jsonl|md|tasks --redact` (retiring all hot-path legacy JSONL fallbacks).
  - Consolidated `/undo`, `/rewind`, `/redo-rewind`, and `/workspace/diff` onto `ShadowGitCheckpointStore` with lazy pre-write capture and independent conversation rewind anchors.
  - Unified `minicoding-server` into `minicoding serve`, `minicoding recipe` into `minicoding exec --skill`, `repo.symbol` into `repo.map`, and telemetry initialization into `minicoding_app::telemetry` with RAII `ExitCode` shutdown.
  - Switched streaming `Token` / `ReasoningDelta` events to `Arc<str>` for zero-copy multi-subscriber broadcast, added incremental active-file scanning and cached system prompt assembly, and removed the unused `PermissionContext.history` field.
- **Documentation & Hygiene**: archived historical RFCs (`docs/archive/rfcs/`) and dry-run evaluation logs (`docs/archive/eval/`), synchronized all active Chinese documentation (`docs/`), removed obsolete `design.md` / `modules.md` / legacy crate references and patch-diary comments across all 356 Rust source files, extracted `eval/arch_checks/hygiene.py`, and kept every Rust source file under 1,000 LOC with zero non-test `.unwrap()` / `.expect()`.

### Removed
- Removed `anthropic.rs`, `ollama.rs`, `common/ndjson.rs`, reverse MCP server mode (`--as-mcp-server`), `minicoding backup` (`tar`/`flate2`), `asyncRewake` background hook scheduling, in-memory `FileChangeJournal`, dual-file `LongTermMemory` / `auto.md` writes, `SimpleContextManager`, `progress.update`, hardcoded example hooks, and duplicate `minicoding-server` binary.

### Security
- **Permission & Hook Enforcement (L0 / C-01 / C-21 / C-23 / C-25)**:
  - Unified restricted-prompt protection (`verdict_forbids_auto_allow`) and strict verdict merging (`merge_verdicts_stricter`) across both side-effect (`permission.rs`) and read-only (`dispatch.rs`) channels so `PreToolUse` / `PermissionRequest` `HookDecision::Allow` cannot bypass single-use approval on protected paths (`.minicoding/`, `.agents/`, `AGENTS.md`, Host-Side Handoff configs, or `plan.exit`), and serialized read-only approvals after `PreToolUse` hooks.
  - Resolved in-repo symlinks to canonical workspace-relative paths inside `BuiltinPolicy` / `patch_rules` and `normalize_rule_rel_path` so symlink aliases cannot bypass L0 VCS blacklists, C-23 / Host-Side Handoff guards, or `.minicoding/permissions.toml` `deny` rules; collapsed unoffered `AllowAlways` / `DenyAlways` replies in `switch_workdir`.
  - Hardened Shell AST analysis against `${...}` and `case` pattern command substitutions, wrapped process substitutions, Unix write verbs (`cp`/`ln`/`install`/`chmod`/`chown`/`touch`) targeting protected paths/shims, privileged container flags, and Windows backslash/suffix allowlist bypasses.
  - Enforced `plan.exit` confirmation showing all up to 16 pre-approved prompts with control-character sanitization, recorded audit logs for all interactive approvals, forbade `external-sandbox` in declarative `SKILL.md`, and gated declarative `SKILL.md` `verify_command` execution behind explicit `--auto-approve` plus L0 Shell AST checks.
- **Credential Isolation & Boundary Escaping (C-04 / C-05)**:
  - Prevented cloud `OPENAI_API_KEY` and OS keyring leakage to loopback or cross-origin `api_base` overrides across CLI, SDK, Server, Desktop, and `POST /config/probe-models`.
  - Applied `policy::redact` across upstream HTTP error bodies, retry banners, Hook stderr/audit, MCP outputs, LSP JSON results, Shadow Git UTF-8 diff blobs and git stderr, `ProjectDocLoader` output, runtime/CLI/review error outputs, subagent summaries, desktop panic logs, and `session export --redact` (including `tool_calls` inputs).
  - Applied case-insensitive closing-tag escaping and XML attribute sanitization across PromptPipeline sections, `<hook_context>`, `<skill_output>`, `<git_diff>`, `<embedded_context>`, `<lsp_diagnostics>`, and L2 compaction checkpoints (blocking `[summarized` header spoofing).
- **Sandbox, Symlink & SSRF Hardening (C-03 / C-07 / C-22)**:
  - Enforced symlink checks (`symlink_metadata` + Unix `O_NOFOLLOW` + parent directory checks) and strict bounded reads across `spill.rs` (both read and write paths), SQLite database and `-wal`/`-shm` sidecars, Shadow Git checkpoint directories, `ProjectDocLoader` top-level files, config/hot-config/policy/skill/MCP loaders, `assert_within_workdir`, and `fs.list` / `fs.delete` (blocking `~` prefix) / `git.apply`.
  - Hardened Windows Tier 2 AppContainer/LPAC (`CREATE_SUSPENDED | CREATE_NO_WINDOW`, explicit LPAC threading across `shell.run`/`shell.background`/`git.apply`/`ScriptHook`), Linux Bubblewrap (credential/socket masking, cross-platform path joining) and Landlock canonical `TMPDIR` containment, macOS inline Seatbelt profiles (blocking control chars in paths), and Desktop `open_workspace_file` (blocking `//` UNC paths, symlinks, control chars, and expanded OS executable extensions) + `--flag=value` sidecar args.
  - Blocked duplicate `Host` headers in HTTP DNS-rebinding guard, rejected non-raster MIME types before Base64 decoding across HTTP `/messages` / `/steer` / ACP / Web, validated `POST /sessions` model names & positive timeouts and `exec --max-budget-usd`, enforced RFC 3986 redirect joining + IPv6-tunnel SSRF blocking, and added regex/header/output byte caps across `fs.grep`, `lsp.*`, `repo.map`, `shell.output`, and `review.rs`.

### Fixed
- **Providers & Streaming**: allocated distinct tool-call indices when OpenAI Responses gateways omit or reorder `response.output_item.added`, preserved `.done` metadata and argument fallbacks without duplication, enabled HTTP 402 failover in `FallbackProvider`, fixed `CircuitBreaker` `cooldown == 0` permanent-trip semantics, and fixed `minicoding_llm_cache_hit_ratio_pct` total-input denominator calculation.
- **Runtime & Tools**: serialized `Runtime::init_event_stream` under `event_seq` lock, eliminated idle-eviction TOCTOU via atomic `SessionManager::delete_if_idle`, offloaded `ProjectPermissions::load_from_workdir` to `spawn_blocking`, added early-stop pagination for large (`> 2 MiB`) `spill.read` logs, ensured positive PGID checks and process-group cleanup on wait/drain errors across `shell.run`/`worktree.rs`/`ScriptHook`/`git.apply`, validated hot-reload `turn_timeout_sec > 0` and model names, decoded HTML entities and unwrapped DuckDuckGo `/l/?uddg=` redirect URLs in `web.search`, rejected empty `fs.multiedit` arrays without touching disk, propagated `truncated` flags on capped `fs.grep` / `fs.read` / `shell.output` results, and surfaced TUI `/model` & `/plan` errors.
- **Web & Desktop**: sanitized Markdown `<a href>` schemes (`http`/`https`/`mailto` only) with `rel="noopener noreferrer"`, guarded CJK IME `Enter` composition (`keyCode !== 229`) in chat input and completion menus, preserved `0` values and `env:VAR` key references in `SetupDialog` / `desktop.ts`, chained external `AbortSignal` with explicit timeout tracking in `api/client.ts`, deduplicated `sidecar-exited` listeners, and wrapped `localStorage` access in `try/catch`.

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
