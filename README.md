# minicoding-rs

> 面向终端工程师与 CI 自治流水线的 Rust AI Coding Agent 运行时与安全执行引擎（`AGPL-3.0-only`）

`minicoding-rs` 围绕 **“理解仓库 → 安全修改 → 自动验证 → 独立审查”** 的工程闭环构建，以 **零依赖纯 Rust Shell AST 分析 + 三平台 OS 内核级沙箱 + 正交 V2 压缩 + Deferred Tool Loading + Hashline 编辑 + Shadow Git 回溯** 作为核心底座，单一 Rust 内核同时驱动 CLI、TUI、HTTP/SSE Server、Web SPA、Tauri 桌面端、ACP/MCP 协议适配与嵌入式 Rust SDK。

---

## 1. 三条黄金工作流

### 本地交互式开发（首次启动自动引导）

```bash
cargo build --release -p minicoding-app
minicoding                     # 首次无配置自动启动 30 秒 init 向导；或进入多轮 REPL
minicoding-tui                 # 全屏终端 UI（与 CLI 共享历史、权限提示与状态渲染）
minicoding session list        # 默认展示最近 20 条会话（支持 --all / prune / export）
```

### CI / 非交互自治修复与独立审查

```bash
minicoding exec --sandbox workspace-write --auto-approve \
  --verify "cargo test --lib" \
  --max-budget-usd 1.50 \
  --review \
  "修复 src/parser.rs 的边界回归并补齐单测"

minicoding exec --ephemeral --sandbox read-only "只读总结当前仓库架构"  # 内存 SQLite 无痕运行
minicoding review --base main                                           # 独立只读 Code Review Sensor
minicoding recipe run fix-lint --param crate=core                       # 参数化 SKILL.md Recipe
```

### 嵌入自有 Rust 系统 / Web 托管

```bash
minicoding-server --bind 127.0.0.1:8080 --web ./crates/minicoding-web/dist
minicoding serve --as-mcp-server
```

Rust 嵌入 SDK 示例见 [`docs/api.md`](docs/api.md#2-嵌入式-rust-sdkminicoding-app)。

---

## 2. 核心技术特性（v2.6）

- **纵深安全防线（默认零信任）**：
  - 零依赖纯 Rust POSIX/Bash **Shell AST** 分析器（递归解包 `sh -c`/`eval`/`find -exec`，拦截编码管道 `base64/xxd | sh` 与 PowerShell `-enc`）；
  - **Host-Side Handoff 防护**：对 `AGENTS.md`、`.minicoding/*`、`.cargo/config*`、`.vscode/tasks.json`、`.github/workflows/*`、`.husky/*`、`.gitmodules`、`.envrc`、`.npmrc` 等执行配置强制受限单次审批（无 `AllowAlways`）；
  - 项目级声明式权限文件 `<workdir>/.minicoding/permissions.toml`（`deny` 优先于 `allow`，Shell 白名单强制过 Shell AST 防拼接）；
  - 三平台原生 OS 沙箱：Linux Landlock ABI4 + Bubblewrap（`--unshare-net`）+ 可选 `seccomp`；macOS Seatbelt；Windows 10/11 Job Object（64 进程 + 4 GiB 内存硬限额）+ 保留 `SeChangeNotifyPrivilege` 的特权剥离 + `ReadOnly` Low Integrity MIC + **原生 Tier 2 AppContainer / LPAC**（`MINICODING_WINDOWS_APPCONTAINER=1` / `MINICODING_WINDOWS_LPAC=1`，零 Docker/WSL，含 `HANDLE_LIST` 白名单与不含凭证的安全工具链只读 ACE）；
  - HTTP `Host` 头 DNS Rebinding 守卫、脱敏红绿行级 Diff 审批预览（CLI/TUI/Web 全端覆盖）与 `0600` `audit.log` 全量留痕。
- **多 Provider、Responses API 与角色化路由**：
  - 支持 OpenAI Chat Completions、**OpenAI Responses API (`/v1/responses`，原生服务端 Compaction)**、Anthropic（**持久化 `ThinkingBlock` + `signature`，完整支持 Thinking+Tools 交错多跳**与统一总输入计费口径）与 Ollama；
  - 内置动态模型目录（支持 `~/.minicoding/models.json` 覆盖）、`ProviderTransform`、`[[provider.fallbacks]]` 故障转移、`[provider.roles]` 角色路由（`summarizer`/`fast_search`/`planner`/`reviewer`）、`RetryProvider` 首帧流错误恢复与含子 Agent 成本冒泡的 `/cost` + `max_budget_usd` 护栏。
- **正交 V2 上下文引擎与抗膨胀工具链**：
  - 恒常启用 9 段 `PromptPipeline`，稳定前缀与易变尾段严格分离（真实模型实测 Prompt Cache 命中率 **89.2%–94.5%**）；L1 优先折叠过时 `fs.read`（Stale Read Detection）+ L2 结构化前缀摘要（`<transcript_data>` 防注入）+ L3 原子组截断；
  - **Deferred Tool Loading（`tool.search`）**：默认开启 `[tools] deferred_tools = true`，首轮仅下发核心高频工具与 `tool.search`，将 `web.*`/`lsp.*`/`shell.background`/`memory.write`/`ui.ask`/`mcp__*` 压缩为单行索引并按需即时展开，兼顾低首轮 Token 与全量能力可达；
  - `Silent Success, Verbose Failure` 自动折叠全绿测试噪音，大输出以 `0600` 落盘由 `spill.read` 按需分页回读；
  - `fs.read(with_hashes=true)` + Hashline 编辑（校验失配回附修复切片，CRLF 保留）、`repo.map`（符号提取 + PageRank）、Agent LSP Client（写后自动诊断回灌 + RAII 退出防孤儿锁）、Subagent `ToolProfile` + `ReadOnly` 物理隔离、零轮询后台 Shell 与端到端多模态图片附件。
- **Per-Session Actor、Shadow Git 与必选 SQLite 核心**：
  - 独立会话 Actor 支持零死锁瞬时 `CancelTurn`、轮中纠偏 `/steer` 与有界 FollowUp 队列；
  - 独立 **Shadow Git 检查点**全面主导 `/undo`、`/rewind` 与 Web `/workspace/diff`（跨重启持久、覆盖 `fs.*` 与 `shell.run`、`**/node_modules` 递归排除、`ReadOnly` 跳过快照）；
  - **SQLite WAL + FTS5 必选单库核心**（`state.db` 统一承载会话消息、单事务 `AtomicSessionOutbox`、`auto_memories` 单源与 `memory_fts` 中文/英文全文检索），历史 JSONL 收口为纯只读迁移导入与 `minicoding session export` 导出；零 `fs2` 依赖（改用标准库原生文件锁）与 `toml 1.0` 支持。

---

## 3. 真实模型消融基线（`agnes-3.0-flash`, L1–L4 共 8 任务）

| Profile | Pass Rate | Avg Steps | Avg Cache Hit % | Total Cost (USD) | 说明 |
| :--- | :---: | :---: | :---: | :---: | :--- |
| `baseline` | 7/8 (87.5%) | 5.38 | 89.2% | $0.00669 | Minimal 6 工具集，无压缩，无校验门 |
| `v2-standard` | **8/8 (100.0%)** | 7.12 | 90.6% | $0.01069 | Standard 工具集 + V2 压缩 + Stale Read 遮罩 + Verification Gate |
| `v2-full` | 7/8 (87.5%) | 5.75 | **94.5%** | $0.00809 | Full 工具集（v2.6 起默认叠加 `tool.search` 延迟加载消除工具分心） |

> 完整任务定义、复现命令与三态防误覆盖守卫见 [`eval/README.md`](eval/README.md) 与 [`eval/ablation_report.md`](eval/ablation_report.md)。

---

## 4. 项目结构（7+1 Crate 单向 DAG）

```text
minicoding-rs/
├── Cargo.toml / Cargo.lock      # 7 核心/能力/应用 Crate + 1 独立桌面壳（edition 2024, MSRV 1.99+）
├── AGENTS.md                    # 开发期编码、架构与安全不变量约束
├── docs/                        # 规范文档、config.schema.json、rfcs/ (0001-0008)、archive/
├── eval/                        # 8 任务端到端评估 + A/B 消融套件 + 102 项自动化架构/安全门禁
├── deploy/observability/        # 一键 OTel Collector + Jaeger + Prometheus + Grafana
└── crates/
    ├── minicoding-core/         # L1 内核：模型/Trait/Actor/V2 压缩/Shell AST/策略/Hooks/tool.search/模型目录
    ├── minicoding-protocol/     # L1 线协议：JSON-RPC 2.0 DTO + EventCursor + ts-rs 导出
    ├── minicoding-sandbox/      # L2 OS 沙箱：Landlock/Bubblewrap/seccomp + Seatbelt + Win10/11 AppContainer/LPAC/Low MIC
    ├── minicoding-providers/    # L2 LLM 通道：OpenAI/Responses/Anthropic/Ollama + Transform/Retry/Fallback/RoleRouter
    ├── minicoding-store/        # L2 存储与记忆：必选 SQLite WAL/Outbox/FTS5 + Shadow Git + Skills/Memory + 只读 JSONL 导入/导出
    ├── minicoding-tools/        # L2 工具集：fs(Hashline)/shell/web/git/repo.map/LSP Client/worktree/MCP
    ├── minicoding-app/          # L3 唯一宿主：CLI / TUI / SDK / HTTP+SSE / ACP / MCP Server
    ├── minicoding-desktop/      # 独立 Tauri 2.x 桌面壳（feature gate `desktop`）
    └── minicoding-web/          # React 19 + TypeScript 7 + Vite 8 + Tailwind v4 SPA
```

---

## 5. 文档导航

| 类别 | 文档 |
| :--- | :--- |
| **入门与构建** | [快速上手](docs/getting-started.md) · [构建与发布指南](docs/build-guide.md) · [常见问题排查](docs/troubleshooting.md) |
| **架构与接口** | [系统架构与模块边界](docs/architecture.md) · [API / SDK / 配置参考](docs/api.md) · [配置 JSON Schema](docs/config.schema.json) · [数据模型与存储](docs/data-model.md) |
| **安全与治理** | [安全与权限架构](docs/security.md) · [运行时大模型约束](docs/rules.md) · [Hooks 协议](docs/hooks.md) · [可观测性与审计](docs/observability.md) |
| **演进与评估** | [架构演进 RFC (0001–0008)](docs/rfcs/README.md) · [评估与架构门禁](eval/README.md) · [变更日志](CHANGELOG.md) · [v1.x 历史归档](docs/archive/README.md) |

---

## 6. 许可证

[AGPL-3.0-only](LICENSE)
