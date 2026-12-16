# Changelog

All notable changes to `minicoding-rs` are documented here.
Versions follow [Semantic Versioning](https://semver.org/).

## [2.3.0] - 2026-12-16

### Added
- **Anthropic Extended Thinking + Tools**: persisted `ContentBlock::Thinking { thinking, signature }` and `signature_delta` handling so interleaved thinking + tool calls round-trip cleanly; non-Anthropic channels automatically strip thinking blocks via `ProviderTransform`.
- **Native OpenAI Responses API**: added `OpenAiResponsesProvider` (`/v1/responses`) with reasoning summaries, `prompt_cache_key`, `truncation: "auto"`, and `supports_remote_compaction = true`.
- **Role-Based Routing & Tool Anti-Bloat**: wired `[provider.roles]` (`summarizer` / `fast_search` / `planner` / `reviewer`) into `RoleRouter` across compaction, subagents, and review sensor; added `[tools] profile = "minimal" | "standard" | "full"` with aligned `/context` token accounting.
- **Context Freshness & Silent-Success Compaction**: L1 masking now detects and prioritizes stale `fs.read` observations superseded by later edits; `ToolOutputSpillMiddleware` compacts verbose passing test output (≥30 `test ... ok` / `PASSED` lines) while preserving full logs for `spill.read` and keeping failures verbatim.
- **Declarative Project Permissions**: added `<workdir>/.minicoding/permissions.toml` (`allow` / `deny`, evaluated after L0 blacklists, with Shell AST prefix safety) and auto-generation in `minicoding init`.
- **HTTP/Web Multimodal & UI Polish**: end-to-end multimodal image attachments (clipboard paste + file upload, ≤4 MiB), persisted `Thinking` block collapsible rendering in `MessageBubble`, and minimal engineering `GridBackground`.
- **Actionable Hashline Errors**: `fs.edit` and `fs.multiedit` return an up-to-date Hashline slice around the target lines on checksum/hash mismatch so models can self-correct without an extra `fs.read` round-trip.
- **Reproducible A/B Ablation Harness**: added `eval/ablation.py` (`baseline` vs. `v2-full`) and expanded architecture/security invariants to 90 checks (94 pytest cases).

### Security
- **Zero-Trust Hardening**: blocked encoded pipelines into shells/interpreters (`base64`/`xxd`/`gzip` etc. `| sh`) and PowerShell `-enc`/`-encodedcommand` in the pure-Rust Shell AST analyzer.
- **Host-Side Handoff Protection**: protected `.minicoding/*`, `.cargo/config*`, `.vscode/{tasks,settings}.json`, `.github/workflows/*`, `.husky/*`, `.direnv/*`, `.gitmodules`, `.envrc`, `.pre-commit-config.*`, `.npmrc`, `.yarnrc.yml`, `.pypirc`, and `pip.conf` with restricted single-use `Ask` (no `AllowAlways`, unaffected by `AcceptEdits`/`BypassPermissions`).
- **HTTP DNS-Rebinding Guard**: added `Host` header validation middleware rejecting untrusted hostnames with `403 Forbidden`.
- **Windows Job Object Memory Cap**: enforced 4 GiB `JOB_OBJECT_LIMIT_JOB_MEMORY` alongside 64-process cap and added WSL2/Docker detection in `minicoding doctor --security`.

### Fixed
- **Anthropic Usage Accounting**: normalized Anthropic `usage.input_tokens` to unified total input (`raw + cache_read + cache_write`), fixing context calibration, cache hit ratio, and `estimate_usage_cost_usd`.
- **Subagent Cost Rollup**: propagated child `SessionCostStats` into parent `SessionCostStats` so `/cost` and `max_budget_usd` cannot be bypassed via `task.spawn`.
- **Stream Reliability**: added fallible SSE error mapping (`response.failed` / `overloaded_error`), first-chunk retryable stream error recovery in `RetryProvider`, and `RetryProvider::supports_remote_compaction()` forwarding.
- **Cross-Platform Tooling**: enforced explicit UTF-8 encoding across `eval/*.py`, fixed `gen-types-post.mjs` comment syntax, and removed duplicate TS exports in `minicoding-web`.

## [2.2.0] - 2026-12-15

### Added
- **Dynamic Model Catalog, `/cost` & Budget Guardrail**: built-in model window/pricing catalog (`~/.minicoding/models.json` override), live `SessionCostStats`, and fail-closed `max_budget_usd` enforcement.
- **Outer Harness & Onboarding**: added independent read-only Code Review Sensor (`minicoding review` / `exec --review`), AST-guarded `.minicoding/worktree-setup` hook (opt-in via `tools.allow_worktree_setup_hook`), `minicoding init` smart setup wizard, colored diff previews on permission prompts, and HTTP/Web session control API (`/compact`, `/context`, `/rewind`, `/redo-rewind`, `/cost`, `/steer`).
- **Failover & Atomic Outbox**: wired `[[provider.fallbacks]]` into `FallbackProvider`, three-axis compaction (`PreTurn`/`MidTurn`/`ModelSwitch`), and SQLite single-transaction `AtomicSessionOutbox` into `Runtime`.
- **Benchmark Suite**: expanded `eval/tasks/` to 8 L1–L4 engineering tasks with SQLite/cache metrics extraction.

## [2.1.0] - 2026-12-15

### Added
- **Orthogonal V2 Compaction Engine**: high/low watermark hysteresis, L1 observation masking, L2 chronological prefix summary (`<transcript_data>` injection guard), L3 atomic tool-group truncation, `/compact [focus]`, and `/context`.
- **Hashline Editing**: `fs.read(with_hashes=true)` with 12-hex file checksum + 4-hex line anchors and bottom-up atomic `fs.edit` / `fs.multiedit`.
- **Mid-Turn Steering & Shadow Git Checkpoints**: `/steer` + bounded FollowUp queue in `SessionActor`; isolated Shadow Git checkpoints (`/rewind` / `/redo-rewind`) that never touch user `.git`.
- **Code Intelligence & Verification**: Agent-side LSP Client (`lsp.diagnostics`/`definition`/`references` + post-edit diagnostic injection), pure-Rust `repo.map` (symbol extraction + PageRank), Verification Gate (`--verify`), `ProviderTransform`, and TOML Recipes (`minicoding recipe`).

## [2.0.0] - 2026-12-14

### Changed
- **7+1 Crate Physical Consolidation**: consolidated 18 fine-grained crates into a strict 7+1 unidirectional DAG (`core`, `protocol`, `sandbox`, `providers`, `store`, `tools`, `app` + independent `desktop` & `web`) with `minicoding-app` as the single composition root.
- **Per-Session Actor & Pure-Rust Shell AST**: replaced lock-heavy session orchestration with `SessionActor`/`SessionHandle` + atomic `WorkspaceSnapshot`, and replaced string-split shell rules with a zero-dependency recursive-descent POSIX/Bash AST security analyzer.
- **SQLite WAL + FTS5 & Spill Middleware**: added `SqliteStore`, `minicoding migrate-storage`, `ToolOutputSpillMiddleware` + `spill.read`, deferred MCP discovery, Linux Bubblewrap (`--unshare-net`), `docs/config.schema.json`, and automated architecture invariant gates (`eval/test_arch_invariants.py`).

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
