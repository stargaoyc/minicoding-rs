# 快速上手指南

本文说明如何在 5 分钟内构建、初始化并运行 `minicoding-rs` 的 CLI、TUI、Headless CI、代码审查、Recipes 与 Web/Desktop 形态。

---

## 1. 环境要求与构建

- **Rust**：`stable` 工具链，rustc `>= 1.99`（edition 2024），`rust-toolchain.toml` 会自动拉取 `rustfmt` 与 `clippy`。
- **Git**：用于 `git.diff` / `git.apply`、独立 Shadow Git 检查点与 `minicoding review`。
- **可选系统依赖**：
  - Linux 仅在显式开启 `--features seccomp` 时需要 `libseccomp-dev`；默认 Landlock + Bubblewrap 无需编译期 C 依赖。
  - 仅构建桌面壳 `minicoding-desktop --features desktop` 时需要 Tauri 系统库（见 [`build-guide.md`](build-guide.md)）。

```bash
git clone <repo-url> minicoding-rs
cd minicoding-rs

# 构建完整应用宿主（包含 minicoding / minicoding-server / minicoding-tui）
cargo build --release -p minicoding-app
```

---

## 2. 30 秒开箱初始化

`minicoding init` 会自动探测环境变量（`ANTHROPIC_API_KEY` / `OPENAI_API_KEY` / `DEEPSEEK_API_KEY`）或本机 Ollama，并识别当前仓库技术栈（Rust / Node.js / Python / Go）：

```bash
# 先导出任一 Provider 密钥（推荐环境变量，不落明文）
export OPENAI_API_KEY="sk-..."
# 或使用系统钥匙串持久化存储
minicoding cred store

# 一键初始化
minicoding init --yes
```

`init` 会生成三份文件（已存在时默认保留，传 `--force` 覆盖）：
1. `~/.minicoding/config.toml`（权限 `0600`）：极简 3 项核心配置（Provider / Verify 命令 / SQLite WAL 存储），高级项以注释折叠；
2. `<workdir>/.minicoding/permissions.toml`：按技术栈预填的安全测试命令白名单（如 `shell.run:cargo test`）与高危拒止规则；
3. `<workdir>/AGENTS.md`：项目构建/测试命令与 Hashline 编辑约定骨架（传 `--no-agents-md` 可跳过）。

---

## 3. 核心使用模式

### 3.1 交互式终端（CLI REPL & TUI）

```bash
# 命令行多轮 REPL
minicoding --session

# 单次问答
minicoding "分析 crates/minicoding-core/src/runtime/rt.rs 的循环终止条件"

# 仅规划不改文件（Plan 只读模式）
minicoding --session --plan

# 全屏终端 UI
minicoding-tui
```

常用会话斜杠命令（CLI 与 TUI 共用同一解析器）：

| 命令 | 作用 |
| :--- | :--- |
| `/plan` | 切换只读规划模式 / 正常模式 |
| `/steer <指令>` | 在当前 turn 运行中实时纠偏，不打断已进行的工具批次 |
| `/compact [focus]` | 主动触发 V2 结构化前缀压缩，可选指定保留重点 |
| `/context` | 查看 System / Tools / History 与高低水位 token 占用 |
| `/cost` | 查看本会话累计 token、Prompt Cache 命中率与实时估算费用 |
| `/rewind [steps]` | 经独立 Shadow Git 检查点回溯工作区代码与对话历史 |
| `/redo-rewind` | 撤销最近一次 `/rewind` |
| `/undo [steps]` | 仅撤销内存 `FileChangeJournal` 记录的最近文件编辑 |
| `/model [name]` | 查看或切换模型（切向更小窗口模型时自动触发 `ModelSwitch` 预压缩） |
| `/status` / `/tokens` / `/summary` | 查看状态摘要、token 计数或生成会话总结 |

### 3.2 Headless 自治执行（CI / 批量重构）

`minicoding exec` 强制非交互 fail-closed 模式，默认 `read-only` 沙箱，推荐与 `--verify`、`--max-budget-usd`、`--review` 组合：

```bash
minicoding exec \
  --sandbox workspace-write \
  --auto-approve \
  --verify "cargo test --lib" \
  --max-budget-usd 1.50 \
  --review \
  "修复 src/parser.rs 的边界回归并补齐单测"
```

### 3.3 独立上下文只读代码审查（Review Sensor）

```bash
# 审查当前工作区未提交改动
minicoding review

# 审查相对 main 分支的全部改动
minicoding review --base main
```

`review` 在完全隔离的只读上下文中运行（无写入/Shell 权限），避免与主开发会话的上下文自我确认偏置。

### 3.4 参数化工作流配方（TOML Recipes）

在 `<workdir>/.minicoding/recipes/*.toml` 或 `~/.minicoding/recipes/*.toml` 定义声明式配方：

```toml
name = "fix-lint"
description = "修复指定 crate 的 Clippy 告警"
sandbox = "workspace-write"
verify_command = "cargo clippy -p {{crate}} --all-targets -- -D warnings"

[[params]]
name = "crate"
required = true

prompt_template = "运行 clippy 并修复 {{crate}} 中的所有告警，不改变公共 API。"
```

```bash
minicoding recipe list
minicoding recipe run fix-lint --param crate=minicoding-core --auto-approve
```

### 3.5 HTTP/SSE Server、Web UI 与 MCP Server

```bash
# 构建 Web 前端（首次需安装依赖）
pnpm --dir crates/minicoding-web install --frozen-lockfile
pnpm --dir crates/minicoding-web run build

# 启动本机 HTTP/SSE Server 并托管 Web UI（默认打印随机 SERVER_TOKEN）
minicoding-server --bind 127.0.0.1:8080 --web ./crates/minicoding-web/dist

# 作为 MCP Server 通过 stdio 暴露给其他 Agent
minicoding serve --as-mcp-server
```

---

## 4. 常用维护与诊断命令

```bash
# 检查 OS 沙箱硬化状态（Linux Landlock/bwrap/seccomp、macOS Seatbelt、Windows Job + WSL/Docker 探测）
minicoding doctor --security

# 导出最新 JSON Schema 到 stdout
minicoding doctor --schema

# 将旧 JSONL 会话一次性幂等迁移至 SQLite WAL (state.db)
minicoding migrate-storage

# 审批/查看项目级 .minicoding/mcp.json 服务器
minicoding mcp list
minicoding mcp approve <server_name>

# 会话管理与备份
minicoding session list
minicoding backup create
```

---

## 5. 配置速览

完整字段约束见 [`config.schema.json`](config.schema.json)。典型高级配置片段：

```toml
[provider]
default = "anthropic"          # openai | openai-responses | anthropic | ollama
api_base = "https://api.anthropic.com"
api_key = "env:ANTHROPIC_API_KEY"
model = "claude-sonnet-4-20250514"

# 自动故障转移（429 / 5xx 冷却 60s 切换）
[[provider.fallbacks]]
kind = "openai-responses"
api_base = "https://api.openai.com/v1"
api_key = "env:OPENAI_API_KEY"
model = "gpt-5"

# 角色化多模型路由（summarizer / fast_search / planner / reviewer）
[provider.roles.fast_search]
kind = "openai"
api_key = "env:OPENAI_API_KEY"
model = "gpt-4o-mini"

[context]
budget_ratio = 0.85
compress = true
max_budget_usd = 5.0

[tools]
profile = "full"               # minimal (6 核心工具) | standard | full
allow_worktree_setup_hook = false

[storage]
backend = "sqlite"             # jsonl | sqlite

[verify]
command = "cargo test --lib"
max_retries = 3
review_diff = false
```
