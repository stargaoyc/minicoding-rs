# minicoding-rs

> 面向终端工程师与 CI 自治流水线的 Rust AI Coding Agent 运行时与安全执行引擎

`minicoding-rs` 是一个以 Rust 编写的开源 AI 编程助手与可嵌入智能体内核。它围绕 **“理解仓库 → 安全修改 → 自动验证 → 独立审查”** 的工程闭环构建，以 **零依赖纯 Rust Shell AST 分析 + OS 内核级沙箱 + 正交 V2 压缩 + Hashline 编辑 + Shadow Git 回溯** 作为核心护城河。

---

## 1. 产品定位与分级支持矩阵

为了避免多端分散导致体验割裂，本项目明确划分 **Tier-1 旗舰主战场** 与 **薄协议适配层**：

| 层级 | 形态 / 入口 | 核心定位 |
| :--- | :--- | :--- |
| **Tier-1 主战场** | **CLI / TUI 交互终端**（`minicoding` / `minicoding-tui`） | 开发者日常本地编程主界面：Hashline 精确编辑、LSP 诊断回灌、`repo.map` 骨架、权限行级红绿 Diff 审批、Shadow Git `/rewind`、实时成本与 Prompt Cache 命中率监控 |
| **Tier-1 主战场** | **Headless 自治执行引擎**（`minicoding exec` / `recipe` / `review`） | CI/CD 与批量重构流水线：fail-closed OS 沙箱、Verification Gate 自动自修、`--max-budget-usd` 成本硬护栏、参数化 TOML Recipes、独立只读 Code Review Sensor |
| **可嵌入内核** | **Rust SDK**（`minicoding_app::Client`） | 供第三方 Rust 程序零样板嵌入（默认无副作用、闭包权限审批、Per-Session Actor） |
| **薄协议适配层** | **HTTP/SSE Server · Web UI · Tauri Desktop · NDJSON · ACP · LSP** | 复用同一 `SessionHandle` Actor 与安全装配根的多端协议适配与可视化壳层 |

---

## 2. 核心技术特性（v2.3）

- **30 秒智能开箱引导**：`minicoding init` 自动探测 `ANTHROPIC_API_KEY` / `OPENAI_API_KEY` / `DEEPSEEK_API_KEY` 或本机 Ollama，并识别仓库项目栈（Rust / Node / Python / Go）自动预填 `[verify] command` 与对应 `AGENTS.md`，以 `0600` 权限生成极简 3 核心项 `config.toml`（默认 SQLite WAL 与 `env:VAR` 凭证引用）。
- **多 Provider、Responses API、角色路由与故障转移**：统一支持 OpenAI Chat Completions、**OpenAI Responses API (`/v1/responses`，原生服务端 Compaction)**、Anthropic（**持久化 `ThinkingBlock` + `signature`，全面支持 Extended Thinking + Tool Use 交错多跳**）与 Ollama；内置主流模型能力与定价目录（支持 `~/.minicoding/models.json` 覆盖）、`ProviderTransform` 请求规整、`[[provider.fallbacks]]` 自动故障转移、`[provider.roles]` 角色化多模型路由（`summarizer` / `fast_search` / `planner` / `reviewer`）及 `/cost` + `max_budget_usd` 实时成本护栏。
- **正交 V2 上下文引擎与检索保鲜**：严格分离稳定前缀与每轮动态上下文；L1 阶段优先检测并折叠被后续写/改/删操作覆盖的 **Stale `fs.read` 过时观测**，再按高低水位滞回执行前缀观测遮罩 + L2 结构化前缀摘要（`/compact [focus]`、`MidTurn`、`ModelSwitch` 缩窗预压缩）+ L3 原子组截断；大工具输出自动落盘并由 `spill.read` 分页回读。
- **高精度代码理解、反膨胀工具档位与多模态管道**：
  - `repo.map`（纯 Rust 符号提取 + PageRank 排序）与 Agent LSP Client（`lsp.diagnostics` / `lsp.definition` / `lsp.references` + 写后自动诊断回灌）；
  - `fs.read(with_hashes=true)` + Hashline 行区间寻址 `fs.edit` / `fs.multiedit`（校验文件 checksum 与行哈希防错改）；
  - `[tools] profile = "minimal" | "standard" | "full"` 反工具集膨胀动态裁剪；
  - 端到端多模态图片（CLI / HTTP / Web 剪贴板粘贴与上传，MIME 白名单 + 4 MiB 上限）与工作区文件附件管道。
- **Per-Session Actor 与 Outer Harness 闭环**：
  - 独立会话 Actor 支持零死锁瞬时 `CancelTurn`、全端轮中纠偏 `/steer` 与有界 `follow_up` 队列；
  - 独立 **Shadow Git 检查点**（`/rewind` / `/redo-rewind`）：不触碰用户 `.git`，跨重启持久化并精准清理检查点后新增文件；
  - **Verification Gate**（`--verify` / TOML Recipes）+ 独立上下文只读 **Code Review Sensor**（`minicoding review` / `exec --review`）+ 受控 Worktree 初始化钩子（`[tools] allow_worktree_setup_hook`）。
- **纵深安全防线**：
  - 零依赖纯 Rust POSIX/Bash 递归下降 **Shell AST** L0 黑名单分析器；
  - Linux Landlock ABI4 + Bubblewrap（`--unshare-net`）+ macOS Seatbelt + Windows Job Object（64 进程 + 4 GiB 作业内存硬上限 + UI 隔离 + `doctor` WSL2/Docker 探测）；
  - 权限审批强制展示经 C-04 脱敏的**红绿行级 Diff 预览**（CLI / TUI / Web 全端覆盖），消除“盲点 Allow”；
  - 全量决策落 `audit.log`（`0600`），凭证严格与子进程/项目级 MCP 隔离。
- **SQLite WAL 原子 Outbox 与 Event Sourcing**：支持 JSONL 与 SQLite WAL（FTS5 全文检索 + Session Tree `parent_id` + 单事务原子消息/事件提交后广播），支持快照回放、SSE 断线游标恢复与无损迁移（`minicoding migrate-storage`）。

---

## 3. 快速开始

```bash
# 1. 构建发布版本
cargo build --release -p minicoding-app

# 2. 30 秒开箱初始化（自动探测 API Key / Ollama，默认生成 SQLite 配置与 AGENTS.md）
minicoding init --yes

# 3. 交互式终端会话（CLI REPL 或全屏 TUI）
minicoding --session
minicoding-tui

# 4. Headless 自治执行（沙箱 + 自动验证门 + 成本上限 + 独立只读审查）
minicoding exec --sandbox workspace-write --auto-approve \
  --verify "cargo test --lib" \
  --max-budget-usd 1.50 \
  --review \
  "修复 src/parser.rs 的边界回归并补齐单测"

# 5. 独立只读 Code Review Sensor（审查当前改动或相对基线）
minicoding review --base main

# 6. 运行参数化 TOML Recipe 工作流
minicoding recipe list
minicoding recipe run fix-lint --param crate=minicoding-core

# 7. 启动 HTTP/SSE Server 或 MCP Server
minicoding-server --bind 127.0.0.1:8080 --web ./crates/minicoding-web/dist
minicoding serve --as-mcp-server
```

---

## 4. 项目结构（7+1 Crate 严格单向 DAG）

```text
minicoding-rs/
├── Cargo.toml / Cargo.lock      # workspace 配置与锁文件（7 核心 Crate + 1 独立桌面壳）
├── deny.toml / cliff.toml       # 依赖许可与 changelog 门禁
├── .pre-commit-config.yaml      # 本地 pre-commit 质量门禁
├── AGENTS.md                    # 仓库编码、架构与安全不变量约束
├── docs/                        # 架构设计、RFC-0002/0003/0004/0005、config.schema.json
├── eval/                        # 8 任务端到端评估 + A/B 消融套件 + 90 项自动化架构/安全不变量门禁
└── crates/
    ├── minicoding-core/         # L1 核心引擎：模型/Trait/Actor/V2 压缩/Shell AST/Hooks/模型目录/Harness
    ├── minicoding-protocol/     # L1 线协议：JSON-RPC 2.0 DTO + SSE EventCursor + ts-rs 导出
    ├── minicoding-sandbox/      # L2 OS 沙箱：Linux Landlock/Bubblewrap + macOS Seatbelt + Windows Job Object
    ├── minicoding-providers/    # L2 LLM 通道：OpenAI/Anthropic/Ollama + Transform + Retry + FallbackProvider
    ├── minicoding-store/        # L2 存储与记忆：JSONL + SQLite WAL/Outbox/FTS5 + Shadow Git + Skills/Memory
    ├── minicoding-tools/        # L2 工具集：fs(Hashline)/shell/web/git/repo.map/LSP Client/worktree/MCP
    ├── minicoding-app/          # L3 唯一应用宿主：CLI/TUI/SDK/HTTP+SSE/NDJSON/ACP/LSP Server
    ├── minicoding-desktop/      # 独立 Tauri 2.x 桌面壳（feature gate `desktop`）
    └── minicoding-web/          # React 19 + Vite + Tailwind v4 Web 前端
```

---

## 5. 文档导航

| 类别 | 文档 |
| :--- | :--- |
| **核心演进 RFC** | [RFC-V2 架构](docs/rfc-v2-architecture.md) · [RFC-0002 Actor/AST 收敛](docs/rfc-0002-actor-ast-consolidation.md) · [RFC-0004 v2.2 旗舰收口](docs/rfc-0004-v2-2-flagship-closure-and-harness.md) · [RFC-0005 v2.3 Harness 演进](docs/rfc-0005-v2-3-harness-excellence.md) |
| **系统设计** | [详细设计](docs/design.md) · [模块边界](docs/modules.md) · [安全与权限](docs/security.md) · [Hooks 协议](docs/hooks.md) · [配置 Schema](docs/config.schema.json) |
| **使用与评估** | [上手指南](docs/getting-started.md) · [产品手册](docs/product-manual.md) · [构建指南](docs/build-guide.md) · [评估与架构门禁](eval/README.md) |

---

## 6. 许可证

[AGPL-3.0-only](LICENSE)
