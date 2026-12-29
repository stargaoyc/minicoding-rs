# minicoding-rs 评估与架构门禁体系

本目录提供两套自动化评估工具：

1. **端到端任务评估与 A/B 消融（`eval/runner.py`、`eval/ablation.py`）**：通过 L1–L4 四层共 10 个跨语言工程任务（Rust / Python / JS-TS）验证代码生成、Hashline 多点编辑、编译器诊断自修、终端操作与跨文件重构/回归定位能力，并支持 `baseline` 与 `v2-full` 可复现消融对比。
2. **架构、安全与卫生不变量门禁（`eval/arch_metrics.py` + `eval/test_arch_invariants.py`）**：对应 [`docs/archive/rfcs/`](../docs/archive/rfcs/README.md) 的量化门禁，对安全边界、并发/生命周期、协议合规性及代码健康度执行确定性静态校验与指标落盘。

---

## 1. 四层任务评估（L1–L4，10 任务）

```text
L4 端到端  跨文件重构 / UTF-8 回归定位 / Python & JS-TS 多语言缺陷修复 / issue -> patch
L3 终端    目录与文件最终状态判定
L2 编辑    单点/多点 Hashline 编辑与编译器诊断自修（2 次机会）
L1 基础    单文件函数实现与单测编译判定
```

### 核心指标

- **Resolution Rate**：每层独立统计的通过率。
- **Cost & Cache Hit %**：`eval/metrics.py` 从 JSONL 或 SQLite WAL (`state.db`) 提取 `input_tokens`、`output_tokens`、`cache_read_tokens`、`cache_hit_pct` 与 `cost_usd`。
- **Steps / Tool Calls**：每任务平均 LLM 迭代轮次与工具调用次数。

### 使用方法

```bash
# 1. 166 项架构与安全不变量门禁（170 项 pytest 用例）
python eval/arch_metrics.py --output eval/arch_metrics_report.json
python -m pytest -v eval/test_arch_invariants.py

# 2. Mock LLM 端到端冒烟（覆盖全部 L1-L4 共 10 任务）
python eval/mock_server.py &
python eval/runner.py

# 3. 真实 LLM 评估（支持 --layer L1|L2|L3|L4）
OPENAI_API_KEY=sk-xxx python eval/runner.py --real --provider openai --model gpt-4o

# 4. 可复现 A/B 消融对比（输出 eval/ablation_report.md 与 eval/ablation_results.json）
python eval/ablation.py --dry-run
MINICODING_EVAL_MOCK_BASE=http://127.0.0.1:8765 python eval/ablation.py
OPENAI_API_KEY=sk-xxx python eval/ablation.py --real --provider openai --model gpt-4o
```

### 任务清单

| ID | 层 | 目录 | 任务 | 判定方式 | 覆盖能力 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| L1-001 | L1 基础 | `tasks/L1_basic` | Rust `fib(n)` 实现与单测 | 编译 + `cargo test` | `fs.write` + `shell.run` |
| L2-001 | L2 编辑 | `tasks/L2_edit` | 修复 `add` 函数减法 bug | 既有仓库 + `cargo test` | `fs.read` + `fs.edit` + `shell.run` |
| L2-010 | L2 编辑 | `tasks/L2_hashline_multi` | TokenBucket 3 处逻辑缺陷修复 | `cargo test` 全绿 | `fs.read(with_hashes=true)` + `fs.multiedit` |
| L2-011 | L2 编辑 | `tasks/L2_diag_fix` | 借用/泛型约束/返回类型编译错误自修 | `cargo test` 全绿 | `lsp.diagnostics` / 编译器诊断闭环 |
| L3-001 | L3 终端 | `tasks/L3_terminal` | 创建前后端目录与入口文件 | 文件存在与内容检查 | `shell.run` + `fs.write` |
| L4-001 | L4 端到端 | `tasks/L4_e2e` | 实现 `sum` 修复仓库失败单测 | `cargo test` 全绿 | 多轮工具链闭环 |
| L4-010 | L4 端到端 | `tasks/L4_struct_refactor` | 跨文件结构体新增 `timeout_ms` 字段与构造器重构 | `cargo test` 全绿 | `repo.map` + 跨文件重构 |
| L4-011 | L4 端到端 | `tasks/L4_regression_debug` | 修复 UTF-8 截断 panic 与行号 off-by-one | `cargo test` 全绿 | 回归调试 + 单测补齐 |
| L4-012 | L4 端到端 | `tasks/L4_py_bugfix` | Python 滑动窗口限流边界与配额缺陷修复 | `python -m unittest` 全绿 | Python 多文件缺陷定位与验证闭环 |
| L4-013 | L4 端到端 | `tasks/L4_ts_bugfix` | JS/TS ESM 深度合并原型污染与数组误合并修复 | `node --test` 全绿 | JS/TS 安全缺陷修复与验证闭环 |

> 注：`eval/ablation.py` 已内置三态模式标注（`dry-run` / `mock` / `real`）与已发布真实基线防误覆盖守卫；仓库当前 `eval/ablation_report.md` 已收录 `agnes-3.0-flash` 全 10 任务跨语言真实消融基线（`baseline` 8/10 80.0% / Cache 88.5% / $0.00790 → `v2-standard` 9/10 90.0% / Cache 92.3% / $0.01738 → `v2-full` **10/10 100.0% / Cache 94.3% / $0.01797**，`v2-full` 仅增 +3.4% 成本即达成全通）。所有 `tasks/*/check.sh` 均已启用 `set -euo pipefail`，避免管道吞掉 `cargo test` 失败码。

---

## 2. 架构、安全与卫生不变量（166 项）

`eval/arch_metrics.py` 输出 JSON 指标报告（`eval/arch_metrics_report.json`），统计并校验：

- **代码卫生**：Rust 文件数、总行数、全仓大文件分布（`>1000 LOC` 文件强制为 0，含测试文件）、非测试 `.unwrap()`/`.expect()` 计数（强制为 0）、AI 补丁日记注释行数（强制为 0）与 Emoji 噪声计数。
- **166 项确定性不变量**：覆盖 7+1 Crate 单向 DAG、纯 Rust Shell AST（含编码管道与 PowerShell `-enc` 拦截）、Host-Side Handoff 与 `.minicoding/` 写保护、项目级声明式 `.minicoding/permissions.toml`、OS 沙箱（含 Windows 10/11 Job Object + 保留 `SeChangeNotifyPrivilege` 的特权剥离 + `ReadOnly` Low Integrity MIC + Tier 2 原生 `AppContainer`/LPAC/`HANDLE_LIST`/安全工具链只读 ACE）、HTTP `Host` 头 DNS Rebinding 守卫、Per-Session Actor 与 Mid-Turn Steering、Prompt Cache 零击穿、正交 V2 压缩与 Stale Read 优先遮罩、Silent-Success 测试输出折叠与 `spill.read`、Hashline 编辑与可执行修复指引、Shadow Git 主导的跨重启 `/undo`（含 `**/node_modules` 递归排除与 `ReadOnly` 跳过快照）与持久化 `workspace_diff`、Agent LSP Client（含 RAII 退出清理）+ `repo.map`、必选 SQLite WAL 核心后端（含 `auto_memories` 单源、`memory_fts` 指纹缓存、`minicoding session list --limit/--all`、`session prune`、`session export`、`exec --ephemeral` 与历史 JSONL 只读导入）与零 `fs2` 原生文件锁、`toml 1.x`、纯 OpenAI 协议栈（Chat Completions + Responses API + 本机环回免鉴权）、角色路由 `RoleRouter` + Deferred Tool Loading (`tool.search`) + Subagent `ToolProfile` 真实裁剪、子 Agent 成本冒泡护栏、HTTP/Web 多模态 Base64 兼容附件、首次启动自动 `init` 引导、恒常启用 `PromptPipeline`、零轮询后台 Shell、统一 `util::terminal` 终端共享抽象 / 纯参数化 `SKILL.md` 引擎，以及接入 CI 且三态透明标注的全 10 任务评估套件。
