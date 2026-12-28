# minicoding-rs

A Rust AI coding agent runtime and local execution harness (`AGPL-3.0-only`).

One core runtime drives the CLI, full-screen TUI, headless CI runner, HTTP/SSE server, Web UI, Tauri desktop app, ACP v1 editor adapter, and an embeddable Rust SDK.

## Quick Start

```bash
# Install prebuilt binaries via cargo-binstall (or GitHub Releases shell/PowerShell/Homebrew installers)
cargo binstall minicoding-app

# Or build from source (minicoding + minicoding-tui; Rust 1.99+, edition 2024)
cargo build --release -p minicoding-app

# Configure provider credentials (env var or OS keyring)
export OPENAI_API_KEY="sk-..."
# or: minicoding cred store

# Optional: sync latest model context windows & pricing from models.dev
minicoding models sync

# Interactive CLI (runs first-launch setup wizard if no config exists)
minicoding

# Full-screen terminal UI
minicoding-tui
```

### Headless CI & Review

```bash
# Non-interactive fix with workspace sandbox, test verification, budget cap, and read-only review
minicoding exec --sandbox workspace-write --auto-approve \
  --verify "cargo test --lib" \
  --max-budget-usd 1.50 \
  --review \
  "Fix edge-case regression in src/parser.rs and add unit tests"

# Zero-footprint read-only run (in-memory SQLite, no disk writes)
minicoding exec --ephemeral --sandbox read-only "Summarize the module layout"

# Standalone read-only diff review against main
minicoding review --base main

# Session management
minicoding session list          # last 20 sessions (--all / prune / export)
```

### Web UI & ACP Editor Adapter

```bash
# Build and serve the Web UI on localhost
pnpm --dir crates/minicoding-web install --frozen-lockfile
pnpm --dir crates/minicoding-web run build
minicoding serve --bind 127.0.0.1:8080 --web ./crates/minicoding-web/dist

# Run as a standard ACP v1 stdio adapter (Zed / JetBrains)
minicoding serve --acp
```

Embeddable Rust SDK usage is documented in [`docs/api.md`](docs/api.md#3-嵌入式-rust-sdkminicoding-appsdk).

---

## Core Capabilities

### Security & Isolation
- **Pure-Rust Shell AST**: Zero-dependency POSIX/Bash parser that unwraps `sh -c`, `eval`, and `find -exec`, and blocks encoded pipelines (`base64`/`xxd`/`gzip` into shells) and PowerShell `-enc`.
- **Permission Layers**: Un-overridable L0 blacklist (`.git`/`.hg`/`.svn`, `.minicoding/*` & `.agents/*` deletions, symlink patches, dangerous shell patterns), 3 primary modes (`Plan` / `Auto` / `Default`) plus container-only `BypassPermissions` (with `accept_edits` deserialized as an `Auto` alias), project-level `.minicoding/permissions.toml`, and single-use approval (no `AllowAlways`) for `AGENTS.md`, `.minicoding/*`, `.agents/*`, and host execution configs (`.cargo/config*`, `.vscode/*`, `.github/workflows/*`, `.husky/*`, `.gitmodules`, `.envrc`, `.npmrc`).
- **OS Sandboxes**:
  - Linux: Landlock ABI4, Bubblewrap (`--unshare-net`), and optional `seccomp`.
  - macOS: Seatbelt (`sandbox_init`).
  - Windows 10/11: Job Object (64-process / 4 GiB memory cap), privilege stripping, `ReadOnly` Low Integrity MIC, and opt-in Tier 2 AppContainer / LPAC (`MINICODING_WINDOWS_APPCONTAINER=1` / `MINICODING_WINDOWS_LPAC=1`).
- **Supply Chain & Local Server**: Optional SHA-256 binary pinning for stdio MCP servers, built-in `ScanMcpInjection` PostToolUse hook, default Bearer token auth, and `Host` header DNS-rebinding checks.

### Context, Rules & Editing
- **Prompt Caching & Rules**: `AGENTS.md` sits in the cacheable system prefix (slot 3) alongside stable instructions; path-scoped rules in `<workdir>/.minicoding/rules/*.md` and `.agents/rules/*.md` (`paths:` / `globs:` / `priority:`) activate only when matching files are touched.
- **Incremental Compaction**: High/low watermark compaction with stale `fs.read` masking, soft message-count L1 micro-compaction (`soft_compact_messages`), incremental delta checkpoints (merging `<previous_checkpoint>` with new turns to avoid context collapse), and atomic tool-group truncation.
- **Code Navigation & Editing**: Hashline line-addressed edits (`fs.read(with_hashes=true)` + `fs.edit`/`fs.multiedit` with error-recovery slices), unified `repo.map` (PageRank skeleton + parallel incremental offline symbol `search`/`definition`/`references`/`outline`), Agent LSP client with post-edit diagnostics and automatic fallback to the built-in symbol index.
- **Deferred Tool Loading**: `tool.search` keeps initial tool schemas small and expands `web.*`, `lsp.*`, `mcp__*`, and background shell tools on demand. Large tool outputs spill to `0600` per-session logs readable via `spill.read`; verbose passing test runs fold into compact summaries.

### Runtime, Providers & Storage
- **Providers, Subagents & Reliability**: Pure OpenAI protocol stack covering OpenAI Chat Completions (`/v1/chat/completions`) and OpenAI Responses API (`/v1/responses`), with automatic keyless loopback support (`is_loopback_api_base`) for local Ollama (`/v1`), vLLM, and LM Studio, and zero hardcoded legacy model defaults. Supports `minicoding models list|sync` (Models.dev catalog sync with mtime hot-reload), `[[provider.fallbacks]]`, `[provider.roles]` routing, multi-format `Retry-After` parsing with 429 backoff, real-time retry countdowns across CLI/TUI/Web, `/cost` + `max_budget_usd` caps, and typed subagents with non-escalating OS sandbox clamping, per-subagent `max_cost_usd` budgets, and controlled `.minicoding/team/<key>.json` shared state.
- **Per-Session Actor & Checkpoints**: Independent session actor with instant cancellation (`Esc` / `POST /cancel`), mid-turn `/steer`, zero-copy `Event::Token(Arc<str>)` broadcast, incremental system prompt caching, and lazy Shadow Git checkpoints (zero TTFT overhead on pure Q&A / read-only turns) powering `/undo`, `/rewind`, and workspace diffs without touching the user's `.git`.
- **Single-Source SQLite Storage**: Mandatory SQLite WAL (`state.db`) with a dedicated writer connection + 3-connection read-only pool (`PRAGMA query_only = ON`) for sessions, atomic message/event outbox, FTS5 search, and single-source `auto_memories` (automatically migrating legacy `long_term.md` on startup). Legacy JSONL directories are completely removed from hot paths and migrated on demand via `minicoding session migrate` (portable export via `minicoding session export`).

---

## Real-Model Ablation Baseline (`agnes-3.0-flash`, L1–L4, 8 Tasks)

| Profile | Pass Rate | Avg Steps | Avg Cache Hit % | Total Cost (USD) | Notes |
| :--- | :---: | :---: | :---: | :---: | :--- |
| `baseline` | 7/8 (87.5%) | 5.38 | 89.2% | $0.00669 | Minimal 6-tool set, no compaction, no verify gate |
| `v2-standard` | **8/8 (100.0%)** | 7.12 | 90.6% | $0.01069 | Standard tools + V2 compaction + stale-read masking + verify gate |
| `v2-full` | 7/8 (87.5%) | 5.75 | **94.5%** | $0.00809 | Full toolset (now paired with `tool.search` deferred loading) |

See [`eval/README.md`](eval/README.md) and [`eval/ablation_report.md`](eval/ablation_report.md) for task definitions and reproduction commands.

---

## Workspace Layout (`7+1` Unidirectional DAG)

```text
minicoding-rs/
├── Cargo.toml                   # 7 core/capability/app crates + 1 desktop crate (edition 2024, MSRV 1.99)
├── AGENTS.md                    # Development conventions and architectural constraints
├── docs/                        # Reference docs, config.schema.json, rfcs/ (0001-0010), archive/
├── eval/                        # 10-task Rust/Python/JS benchmark, ablation runner, and 152 invariant checks
├── deploy/observability/        # Docker Compose stack (OTel Collector, Jaeger, Prometheus, Grafana)
└── crates/
    ├── minicoding-core/         # L1: models, traits, runtime, actor, compaction, Shell AST, policy, hooks
    ├── minicoding-protocol/     # L1: JSON-RPC 2.0 DTOs, EventCursor, ts-rs exports
    ├── minicoding-sandbox/      # L2: Landlock/bwrap/seccomp, Seatbelt, Windows Job/AppContainer/LPAC
    ├── minicoding-providers/    # L2: Pure OpenAI (Chat Completions + Responses API), Transform, Retry, Fallback, RoleRouter
    ├── minicoding-store/        # L2: SQLite WAL/FTS5/Outbox, Shadow Git, memory, skills, read-only JSONL
    ├── minicoding-tools/        # L2: fs (Hashline), shell, web, git, repo.map (unified skeleton + symbols), LSP, worktree, MCP
    ├── minicoding-app/          # L3: single composition root (CLI, TUI, SDK, HTTP/SSE, ACP v1)
    ├── minicoding-desktop/      # Tauri 2.x desktop shell (feature `desktop`)
    └── minicoding-web/          # React 19 + TypeScript 7 + Vite 8 + Tailwind v4 SPA
```

---

## Documentation

| Area | Links |
| :--- | :--- |
| **Getting Started** | [Getting Started](docs/getting-started.md) · [Build Guide](docs/build-guide.md) · [Troubleshooting](docs/troubleshooting.md) |
| **Architecture & API** | [Architecture](docs/architecture.md) · [API & SDK Reference](docs/api.md) · [Config JSON Schema](docs/config.schema.json) · [Data Model & Storage](docs/data-model.md) |
| **Security & Governance** | [Security & Permissions](docs/security.md) · [Runtime Rules (C-01..C-35)](docs/rules.md) · [Hooks Protocol](docs/hooks.md) · [Observability & Audit](docs/observability.md) |
| **RFCs & Evaluation** | [Architecture RFC (0001–0010)](docs/rfcs/README.md) · [Eval & Invariants](eval/README.md) · [Changelog](CHANGELOG.md) · [v1.x Archive](docs/archive/README.md) |

---

## License

[AGPL-3.0-only](LICENSE)
