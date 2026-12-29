# minicoding-rs

本地优先的 Rust AI 编程代理运行时与执行沙箱（`AGPL-3.0-only`）。

同一套内核驱动 CLI、全屏 TUI、无头 CI 执行器、HTTP/SSE 服务、Web 界面、Tauri 桌面应用、ACP v1 编辑器适配层与嵌入式 Rust SDK。

---

## 快速开始

```bash
# 方式一：安装预编译二进制
cargo binstall minicoding-app

# 方式二：从源码构建（minicoding 与 minicoding-tui；需 Rust 1.99+，edition 2024）
cargo build --release -p minicoding-app

# 配置凭证（推荐环境变量或系统钥匙串，配置中不落明文密钥）
export OPENAI_API_KEY="sk-..."
# 或存入系统钥匙串：
minicoding cred store

# 可选：同步最新模型上下文窗口与定价目录
minicoding models sync

# 启动交互式 CLI（无配置时自动进入初始化向导）
minicoding

# 启动全屏终端界面
minicoding-tui
```

### 无头 CI 与只读代码审查

```bash
# 非交互式修复：工作区沙箱 + 测试验证 + 费用上限 + 独立只读审查
minicoding exec --sandbox workspace-write --auto-approve \
  --verify "cargo test --lib" \
  --max-budget-usd 1.50 \
  --review \
  "修复 src/parser.rs 的边界回归并补齐单测"

# 无痕只读模式（内存 SQLite，不写入磁盘）
minicoding exec --ephemeral --sandbox read-only "概括各模块职责"

# 独立只读审查当前分支相对 main 的改动
minicoding review --base main

# 会话管理
minicoding session list          # 最近 20 条会话（支持 --all / prune / export / migrate）
```

### Web 界面与编辑器 ACP v1 适配

```bash
# 构建前端并通过本地服务托管
pnpm --dir crates/minicoding-web install --frozen-lockfile
pnpm --dir crates/minicoding-web run build
minicoding serve --bind 127.0.0.1:8080 --web ./crates/minicoding-web/dist

# 作为标准 ACP v1 stdio 适配器接入编辑器（Zed / JetBrains）
minicoding serve --acp
```

嵌入式 Rust SDK 用法见 [`docs/api.md`](docs/api.md#3-嵌入式-rust-sdkminicoding-appsdk)。

---

## 核心特性

### 安全与沙箱隔离
- **纯 Rust Shell AST 分析器**：零外部依赖的 POSIX/Bash 递归下降词法/语法分析器，拆包 `sh -c`/`eval`/`find -exec`，提取 `${...}` 与 `case` 模式中的嵌套命令替换，拦截编码管道（`base64`/`xxd`/`gzip` 等送入 shell）、PowerShell `-enc`、容器逃逸参数与工作区可执行 shim 篡改。
- **分层权限策略**：不可覆盖的 L0 黑名单（`.git`/`.hg`/`.svn`、删除 `.minicoding/` 与 `.agents/`、symlink 补丁、危险命令模式）；3 档主模式（`Plan` / `Auto` / `Default`）及容器专用 `BypassPermissions`；支持仓库级 `.minicoding/permissions.toml`；对 `AGENTS.md`、`.minicoding/`、`.agents/` 与宿主机隐式执行配置（`.cargo/config*`、`.vscode/*`、`.github/workflows/*`、`.husky/*`、`.gitmodules`、`.envrc`、`.npmrc`、`.mcp.json`）强制单次审批且禁止 `AllowAlways`。
- **操作系统级沙箱**：
  - Linux：Landlock（ABI4 + 规范化 `TMPDIR` 校验）、Bubblewrap（`--unshare-net`）及可选 `seccomp`。
  - macOS：原生 Seatbelt（`sandbox_init`）。
  - Windows 10/11：Job Object（64 进程 / 4 GiB 内存上限）、令牌特权剥离、`ReadOnly` Low Integrity MIC，以及可选原生 AppContainer / LPAC（`MINICODING_WINDOWS_APPCONTAINER=1` / `MINICODING_WINDOWS_LPAC=1`）。
- **供应链与本地服务防护**：stdio MCP 服务支持 SHA-256 二进制锁定与内置 `ScanMcpInjection` 钩子；HTTP 服务默认启用 Bearer Token、`Host` 头 DNS Rebinding 防护与跨源 `api_base` 密钥隔离。

### 上下文、规则与代码导航
- **前缀缓存与路径规则**：`AGENTS.md` 位于稳定可缓存系统前缀；`<workdir>/.minicoding/rules/*.md` 与 `.agents/rules/*.md` 支持 `paths:`/`globs:`/`priority:`，仅在命中当前活跃文件时动态注入。
- **增量上下文压缩**：高低水位压缩、过时 `fs.read` 优先遮罩、轻量消息数 L1 微压缩、增量 delta 摘要检查点与原子工具组截断。
- **代码导航与编辑**：Hashline 行哈希编辑（`fs.read(with_hashes=true)` + `fs.edit`/`fs.multiedit`）、统一 `repo.map`（PageRank 代码骨架 + 并行增量离线符号 `search`/`definition`/`references`/`outline`）、Agent LSP 客户端（含写后自动诊断，无语言服务器时回退内置符号索引）。
- **延迟工具加载与输出落盘**：`tool.search` 按需展开扩展工具 Schema；超过 32 KiB 的工具输出落盘至 `0600` 会话隔离日志供 `spill.read` 分页读取；冗长通过测试日志自动折叠为摘要。

### 运行时、协议与存储
- **纯 OpenAI 协议栈**：原生支持 OpenAI Chat Completions（`/v1/chat/completions`）与 OpenAI Responses API（`/v1/responses`），本机环回 OpenAI 兼容网关（vLLM / LM Studio / `llama.cpp` 等）自动免密钥接入，无硬编码过时默认模型。支持 `minicoding models list|probe|sync`、`[[provider.fallbacks]]` 故障转移、`[provider.roles]` 角色路由、多格式 `Retry-After` 退避倒计时、`/cost` 与 `max_budget_usd` 预算护栏，以及类型化子 Agent。
- **单会话 Actor 与 Shadow Git 检查点**：独立 `SessionActor` 支持即时取消（`Esc` / `POST /cancel`）、轮中 `/steer`、零拷贝 `Event::Token(Arc<str>)` 广播与懒触发 Shadow Git 检查点，在不修改用户 `.git` 的前提下支持 `/undo`、`/rewind` 与工作区差异查看。
- **单一源 SQLite 存储**：强制启用 SQLite WAL（`state.db`，单写连接 + 只读连接池），承载会话、原子消息/事件 Outbox、FTS5 全文检索、任务表与 `auto_memories`。旧 JSONL 数据通过 `minicoding session migrate` 按需导入，不参与运行时热路径。

---

## 实测消融基线（`agnes-3.0-flash`，L1–L4，10 项跨语言任务）

| 配置档位 | 通过率 | 平均步数 | 平均缓存命中率 | 总费用（USD） | 说明 |
| :--- | :---: | :---: | :---: | :---: | :--- |
| `baseline` | 8/10 (80.0%) | 5.4 | 88.5% | $0.00790 | 最小 6 工具集，关闭压缩与验证门禁 |
| `v2-standard` | 9/10 (90.0%) | 9.1 | 92.3% | $0.01738 | 标准工具集 + 增量压缩 + 过时读遮罩 + 跨语言验证门禁 |
| `v2-full` | **10/10 (100.0%)** | 10.5 | **94.3%** | $0.01797 | 全量工具集（Hashline + 统一 `repo.map` + 增量压缩 + 验证门禁） |

任务定义与复现步骤见 [`eval/README.md`](eval/README.md) 与 [`eval/ablation_report.md`](eval/ablation_report.md)。

---

## 工作区结构（`7+1` 单向 DAG）

```text
minicoding-rs/
├── Cargo.toml                   # 7 个核心/能力/应用 crate + 1 个桌面 crate（edition 2024，MSRV 1.99）
├── AGENTS.md                    # 工程规范与架构约束
├── docs/                        # 现行中文文档、config.schema.json 与 archive/（含历史 RFC 0001-0010）
├── eval/                        # 10 项基准任务、消融脚本与 162 项架构安全不变量
├── deploy/observability/        # 本地观测栈（OTel Collector、Jaeger、Prometheus、Grafana）
└── crates/
    ├── minicoding-core/         # L1：数据模型、Trait、Runtime、Actor、上下文压缩、Shell AST、策略、Hooks
    ├── minicoding-protocol/     # L1：JSON-RPC 2.0 DTO、EventCursor、ts-rs 类型导出
    ├── minicoding-sandbox/      # L2：Landlock/bwrap/seccomp、Seatbelt、Windows Job/AppContainer/LPAC
    ├── minicoding-providers/    # L2：纯 OpenAI（Chat Completions + Responses API）、Transform、Retry、Fallback、RoleRouter
    ├── minicoding-store/        # L2：SQLite WAL/FTS5/Outbox、Shadow Git、记忆、技能、只读 JSONL 迁移
    ├── minicoding-tools/        # L2：fs（Hashline）、shell、web、git、repo.map、LSP、worktree、MCP
    ├── minicoding-app/          # L3：唯一装配根（CLI、TUI、SDK、HTTP/SSE、ACP v1）
    ├── minicoding-desktop/      # Tauri 2.x 桌面壳（feature `desktop`）
    └── minicoding-web/          # React 19 + TypeScript 7 + Vite 8 + Tailwind v4 前端
```

---

## 文档导航

| 主题 | 文档 |
| :--- | :--- |
| **使用与构建** | [快速上手](docs/getting-started.md) · [构建指南](docs/build-guide.md) · [常见问题](docs/troubleshooting.md) |
| **架构与接口** | [系统架构](docs/architecture.md) · [API 与 SDK 参考](docs/api.md) · [配置 Schema](docs/config.schema.json) · [数据模型与存储](docs/data-model.md) |
| **安全与观测** | [安全与权限设计](docs/security.md) · [运行时约束（C-01..C-35）](docs/rules.md) · [Hooks 协议](docs/hooks.md) · [可观测性与审计](docs/observability.md) |
| **评估与历史归档** | [评估与不变量](eval/README.md) · [变更日志](CHANGELOG.md) · [历史文档归档](docs/archive/README.md) · [历史架构 RFC (0001–0010)](docs/archive/rfcs/README.md) |

---

## 许可证

[AGPL-3.0-only](LICENSE)
