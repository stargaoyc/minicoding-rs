# 快速上手指南

本文说明如何构建、初始化并运行 `minicoding-rs` 的 CLI、TUI、无头 CI、代码审查、路径规则与 Web/Desktop 形态。

---

## 1. 环境要求与构建

- **Rust**：`stable` 工具链，rustc `>= 1.99`（edition 2024），`rust-toolchain.toml` 自动配置 `rustfmt` 与 `clippy`。
- **Git**：用于 `git.diff` / `git.apply`、Shadow Git 检查点与 `minicoding review`。
- **可选系统依赖**：
  - Linux 仅在显式开启 `--features seccomp` 时需要 `libseccomp-dev`；默认 Landlock + Bubblewrap 无 C 依赖。
  - 构建 Tauri 桌面壳 `minicoding-desktop --features desktop` 时需要系统 WebView 依赖（见 [`build-guide.md`](build-guide.md)）。

```bash
# 方式一：通过 cargo-binstall 安装预编译二进制
cargo binstall minicoding-app

# 方式二：从源码构建（minicoding 与 minicoding-tui）
git clone <repo-url> minicoding-rs
cd minicoding-rs
cargo build --release -p minicoding-app
```

---

## 2. 初始化配置

首次无配置直接运行 `minicoding` 会自动进入初始化向导，也可手动执行 `minicoding init`（自动探测环境变量中的 `OPENAI_API_KEY` / `DEEPSEEK_API_KEY` 并识别仓库技术栈；交互模式下可选 OpenAI、Responses API、DeepSeek 或本机环回 OpenAI 兼容网关）：

```bash
# 导出 API Key（推荐环境变量，不落明文）
export OPENAI_API_KEY="sk-..."
# 或写入系统钥匙串
minicoding cred store

# 一键非交互初始化
minicoding init --yes
```

`init` 默认生成三份文件（已存在时保留，传 `--force` 覆盖）：
1. `~/.minicoding/config.toml`（权限 `0600`）：Provider 端点、验证命令与 SQLite WAL 存储配置；
2. `<workdir>/.minicoding/permissions.toml`：按技术栈预填的安全测试命令白名单与高危拒止规则；
3. `<workdir>/AGENTS.md`：项目构建/测试命令与编码约定骨架（传 `--no-agents-md` 可跳过）。

---

## 3. 核心使用模式

### 3.1 交互式终端（CLI REPL 与 TUI）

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
| `/steer <指令>` | 在运行中的 turn 注入纠偏指令，不打断当前工具批次 |
| `/compact [focus]` | 主动触发增量结构化压缩，可选指定保留重点 |
| `/context` | 查看 System / Tools / History 与高低水位 token 占用 |
| `/cost` | 查看累计 token、Prompt Cache 命中率与实时估算费用 |
| `/rewind [steps]` | 经 Shadow Git 检查点回溯工作区代码与对话历史 |
| `/redo-rewind` | 撤销最近一次 `/rewind` |
| `/undo [steps]` | 撤销最近工作区文件改动（跨重启有效） |
| `/model [name]` | 查看或切换模型（切向更小窗口模型时自动预压缩） |
| `/handoff [slug]` | 生成当前会话交接摘要至 `.minicoding/handoff/`（CLI REPL） |
| `!<cmd>` | 在工作区直接执行本地只读/开发命令（CLI REPL） |
| `/status` / `/tokens` / `/summary` | 查看状态摘要、token 计数或生成会话总结 |

### 3.2 无头 CI 执行与只读审查

`minicoding exec` 强制非交互 `NonInteractivePrompter`（fail-closed），默认 `read-only` 沙箱：

```bash
# 自治修复 + 测试门禁 + 费用上限 + 独立只读审查
minicoding exec \
  --sandbox workspace-write \
  --auto-approve \
  --verify "cargo test --lib" \
  --max-budget-usd 1.50 \
  --review \
  "修复 src/parser.rs 的边界回归并补齐单测"

# 内存 SQLite 无痕只读运行（不写 state.db、不建检查点）
minicoding exec --ephemeral --sandbox read-only "概述当前项目模块职责"

# 独立上下文代码审查（无写入/Shell 权限）
minicoding review --base main
```

### 3.3 路径作用域规则与声明式技能

- **路径作用域规则（`.minicoding/rules/*.md` 与 `.agents/rules/*.md`）**：按文件通配符动态注入专题约束，支持 `priority: critical | high | normal | low` 置顶排序：

```markdown
---
paths:
  - "crates/minicoding-web/**/*.{ts,tsx}"
description: Web 前端状态与类型约定
---
服务端状态统一放 TanStack Query，纯 UI 状态放 Zustand，禁止手改 `src/api/generated/`。
```

- **声明式技能（`SKILL.md`）**：在 `~/.minicoding/skills/<name>/SKILL.md` 或 `<workdir>/.minicoding/skills/<name>/SKILL.md` 定义技能，通过 `skill.list` / `skill.read` 渐进加载，或用 `minicoding exec --list-skills` / `minicoding exec --skill <name> --param k=v` 参数化执行。

### 3.4 HTTP/SSE 服务、Web 界面与 ACP v1

```bash
# 构建并托管 Web 前端（默认打印随机 SERVER_TOKEN；本机调试可加 --no-auth）
pnpm --dir crates/minicoding-web install --frozen-lockfile
pnpm --dir crates/minicoding-web run build
minicoding serve --bind 127.0.0.1:8080 --web ./crates/minicoding-web/dist

# 作为标准 ACP v1 stdio 适配器接入编辑器（Zed / JetBrains）
minicoding serve --acp
```

Web 端提供 3 档主权限模式（规划 / 智能自动 / 严格审批）与独立的「容器全自动」开关，支持 `Ctrl/⌘ K` 全局命令面板、键盘审批（`Y` 允许 / `A` 永久允许 / `N` 拒绝 / `D` 永久拒绝 / `Esc` 取消）、运行中随时停止与 429 限流实时倒计时提示。

---

## 4. 常用维护与诊断命令

```bash
# 查看、实时探测或从 Models.dev 同步模型上下文窗口与价格至 ~/.minicoding/models.json
minicoding models list
minicoding models probe
minicoding models sync

# 检查 OS 沙箱硬化状态（Linux Landlock/bwrap/seccomp、macOS Seatbelt、Windows Job/AppContainer/LPAC）
minicoding doctor --security

# 导出最新配置 JSON Schema
minicoding doctor --schema

# 将旧 JSONL 会话一次性幂等迁移至 SQLite WAL (state.db)
minicoding session migrate

# 会话查看、过期清理与导出
minicoding session list --limit 20
minicoding session prune --older-than-days 30 --dry-run
minicoding session export <session_id> --format markdown
minicoding session export <session_id> --format tasks -o progress.md

# 查看/批准项目级 .minicoding/mcp.json 服务器
minicoding mcp list
minicoding mcp approve <server_name>
```
