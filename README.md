# minicoding-rs

> 面向终端工程师与 CI 自治流水线的 Rust AI Coding Agent 运行时与安全执行引擎（`AGPL-3.0-only`）

`minicoding-rs` 围绕 **“理解仓库 → 安全修改 → 自动验证 → 独立审查”** 的工程闭环构建，以 **零依赖纯 Rust Shell AST 分析 + OS 内核级沙箱 + 正交 V2 压缩 + Hashline 编辑 + Shadow Git 回溯** 作为核心底座，单一 Rust 内核同时驱动 CLI、TUI、HTTP/SSE Server、Web SPA、Tauri 桌面端、NDJSON/ACP/LSP/MCP 协议适配与嵌入式 Rust SDK。

---

## 1. 三条黄金工作流

### 本地交互式开发（30 秒开箱）

```bash
cargo build --release -p minicoding-app
minicoding init --yes          # 自动探测 API Key/Ollama、识别技术栈、生成 config.toml + AGENTS.md + .minicoding/permissions.toml
minicoding --session           # 多轮 REPL（支持 /compact /context /cost /steer /rewind /plan）
minicoding-tui                 # 全屏终端 UI
```

### CI / 非交互自治修复与独立审查

```bash
minicoding exec --sandbox workspace-write --auto-approve \
  --verify "cargo test --lib" \
  --max-budget-usd 1.50 \
  --review \
  "修复 src/parser.rs 的边界回归并补齐单测"

minicoding review --base main                        # 独立只读 Code Review Sensor
minicoding recipe run fix-lint --param crate=core    # 参数化 TOML Recipe
```

### 嵌入自有 Rust 系统 / Web 托管

```bash
minicoding-server --bind 127.0.0.1:8080 --web ./crates/minicoding-web/dist
minicoding serve --as-mcp-server
```

Rust 嵌入 SDK 示例见 [`docs/api.md`](docs/api.md#2-嵌入式-rust-sdkminicoding-app)。

---

## 2. 核心技术特性（v2.3）

- **纵深安全防线（默认零信任）**：
  - 零依赖纯 Rust POSIX/Bash **Shell AST** 分析器（递归解包 `sh -c`/`eval`/`find -exec`，拦截编码管道 `base64/xxd | sh` 与 PowerShell `-enc`）；
  - **Host-Side Handoff 防护**：对 `AGENTS.md`、`.minicoding/*`、`.cargo/config*`、`.vscode/tasks.json`、`.github/workflows/*`、`.husky/*`、`.gitmodules`、`.envrc`、`.npmrc` 等执行配置强制受限单次审批（无 `AllowAlways`）；
  - 项目级声明式权限文件 `<workdir>/.minicoding/permissions.toml`（`deny` 优先于 `allow`，Shell 白名单强制过 Shell AST 防拼接）；
  - OS 沙箱：Linux Landlock ABI4 + Bubblewrap（`--unshare-net`）+ 可选 `seccomp`、macOS Seatbelt、Windows Job Object（64 进程 + 4 GiB 内存硬限额）；
  - HTTP `Host` 头 DNS Rebinding 守卫、脱敏红绿行级 Diff 审批预览（CLI/TUI/Web 全端覆盖）与 `0600` `audit.log` 全量留痕。
- **多 Provider、Responses API 与角色化路由**：
  - 支持 OpenAI Chat Completions、**OpenAI Responses API (`/v1/responses`，原生服务端 Compaction)**、Anthropic（**持久化 `ThinkingBlock` + `signature`，完整支持 Thinking+Tools 交错多跳**与统一总输入计费口径）与 Ollama；
  - 内置动态模型目录（支持 `~/.minicoding/models.json` 覆盖）、`ProviderTransform`、`[[provider.fallbacks]]` 故障转移、`[provider.roles]` 角色路由（`summarizer`/`fast_search`/`planner`/`reviewer`）、`RetryProvider` 首帧流错误恢复与含子 Agent 成本冒泡的 `/cost` + `max_budget_usd` 护栏。
- **正交 V2 上下文引擎与工具链**：
  - 稳定前缀与瞬态上下文严格分离（Prompt Cache 零击穿）；L1 优先折叠过时 `fs.read`（Stale Read Detection）+ L2 结构化前缀摘要（`<transcript_data>` 防注入）+ L3 原子组截断；
  - `Silent Success, Verbose Failure` 自动折叠全绿测试噪音，大输出以 `0600` 落盘由 `spill.read` 按需分页回读；
  - `fs.read(with_hashes=true)` + Hashline 编辑（校验失配时直接回附最新 Hashline 修复切片）、`repo.map`（符号提取 + PageRank）、Agent LSP Client（写后自动诊断回灌）、`[tools] profile`（`minimal`/`standard`/`full`）动态裁剪；
  - CLI / HTTP / Web 端到端多模态图片附件（MIME 白名单 + 4 MiB 上限）。
- **Per-Session Actor、Outer Harness 与 SQLite Outbox**：
  - 独立会话 Actor 支持零死锁瞬时 `CancelTurn`、轮中纠偏 `/steer` 与有界 FollowUp 队列；
  - 独立 **Shadow Git 检查点**（`/rewind` / `/redo-rewind`），跨重启持久化且不触碰用户 `.git`；
  - SQLite WAL（FTS5 全文检索 + Session Tree + 单事务 `AtomicSessionOutbox`）与 JSONL 双后端，支持 `minicoding migrate-storage` 幂等迁移。

---

## 3. 项目结构（7+1 Crate 单向 DAG）

```text
minicoding-rs/
├── Cargo.toml / Cargo.lock      # 7 核心/能力/应用 Crate + 1 独立桌面壳（edition 2024, MSRV 1.99+）
├── AGENTS.md                    # 开发期编码、架构与安全不变量约束
├── docs/                        # 规范文档、config.schema.json、rfcs/、archive/
├── eval/                        # 8 任务端到端评估 + A/B 消融套件 + 90 项自动化架构/安全门禁
├── deploy/observability/        # 一键 OTel Collector + Jaeger + Prometheus + Grafana
└── crates/
    ├── minicoding-core/         # L1 内核：模型/Trait/Actor/V2 压缩/Shell AST/策略/Hooks/模型目录
    ├── minicoding-protocol/     # L1 线协议：JSON-RPC 2.0 DTO + EventCursor + ts-rs 导出
    ├── minicoding-sandbox/      # L2 OS 沙箱：Linux Landlock/Bubblewrap/seccomp + Seatbelt + Job Object
    ├── minicoding-providers/    # L2 LLM 通道：OpenAI/Responses/Anthropic/Ollama + Transform/Retry/Fallback/RoleRouter
    ├── minicoding-store/        # L2 存储与记忆：JSONL + SQLite WAL/Outbox/FTS5 + Shadow Git + Skills/Memory
    ├── minicoding-tools/        # L2 工具集：fs(Hashline)/shell/web/git/repo.map/LSP Client/worktree/MCP
    ├── minicoding-app/          # L3 唯一宿主：CLI / TUI / SDK / HTTP+SSE / NDJSON / ACP / LSP / MCP Server
    ├── minicoding-desktop/      # 独立 Tauri 2.x 桌面壳（feature gate `desktop`）
    └── minicoding-web/          # React 19 + TypeScript 7 + Vite + Tailwind v4 SPA
```

---

## 4. 文档导航

| 类别 | 文档 |
| :--- | :--- |
| **入门与构建** | [快速上手](docs/getting-started.md) · [构建与发布指南](docs/build-guide.md) · [常见问题排查](docs/troubleshooting.md) |
| **架构与接口** | [系统架构与模块边界](docs/architecture.md) · [API / SDK / 配置参考](docs/api.md) · [配置 JSON Schema](docs/config.schema.json) · [数据模型与存储](docs/data-model.md) |
| **安全与治理** | [安全与权限架构](docs/security.md) · [运行时大模型约束](docs/rules.md) · [Hooks 协议](docs/hooks.md) · [可观测性与审计](docs/observability.md) |
| **演进与评估** | [架构演进 RFC (0001–0005)](docs/rfcs/README.md) · [评估与架构门禁](eval/README.md) · [变更日志](CHANGELOG.md) · [v1.x 历史归档](docs/archive/README.md) |

---

## 5. 许可证

[AGPL-3.0-only](LICENSE)
