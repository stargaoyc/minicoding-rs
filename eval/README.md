# minicoding-rs 评估与架构门禁体系

本项目提供两套互补的自动化评估：

1. **端到端任务评估（`eval/runner.py`）与消融实验（`eval/ablation.py`）**：按 L1–L4 四层（8 个真实工程任务）验证 Coding Agent 的代码生成、多点 Hashline 精确编辑、编译器诊断自修、终端操作与跨文件重构/回归定位能力，并支持 `baseline` vs. `v2-full` 可复现 A/B 消融对比；
2. **架构、安全不变量与代码卫生评估（`eval/arch_metrics.py` + `eval/test_arch_invariants.py`）**：对应 `docs/rfc-v2-architecture.md`、`docs/rfc-0004-v2-2-flagship-closure-and-harness.md` 与 `docs/rfc-0005-v2-3-harness-excellence.md` 的量化门禁，对安全边界、并发/生命周期、协议合规性及代码健康度做确定性校验与指标落盘。

## 1. 四层任务评估（L1–L4，8 任务套件）

```text
L4 端到端  (SWE-bench 式：跨文件重构 / UTF-8 回归定位 / issue -> patch，cargo test 判定)
L3 终端    (Terminal-Bench 式：目录与文件最终状态判定)
L2 编辑    (Aider polyglot 式：单点/多点 Hashline 编辑与编译器诊断自修，2 次机会)
L1 基础    (HumanEval 式：单文件函数实现与单测编译判定)
```

### 核心指标

- **Resolution Rate**：每层独立统计的通过率
- **Cost & Cache Hit %**：基于 `eval/metrics.py` 从 JSONL 或 SQLite WAL (`state.db`) 会话存储提取 `input_tokens` / `output_tokens` / `cache_read_tokens` / `cache_hit_pct` / `cost_usd`
- **Steps / Tool Calls**：每任务平均 LLM 迭代轮次与工具调用次数
- **失败模式归类**：汇总非零退出码与 `check.sh` 失败输出

### 使用方法

```bash
# 1. 架构与安全不变量测试（推荐每次改动前/后运行）
python3 eval/arch_metrics.py --output eval/arch_metrics_report.json
pytest -v eval/test_arch_invariants.py

# 2. Mock LLM 端到端框架冒烟
python3 eval/runner.py

# 3. 真实 LLM 评估
OPENAI_API_KEY=sk-xxx python3 eval/runner.py --real --provider openai --model gpt-4o

# 4. 仅运行指定层
python3 eval/runner.py --layer L2

# 5. 可复现 A/B 消融对比（baseline vs. v2-full，输出 eval/ablation_report.md）
python3 eval/ablation.py --dry-run
OPENAI_API_KEY=sk-xxx python3 eval/ablation.py --real --provider openai --model gpt-4o
```

### 当前任务清单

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

## 2. 架构与安全不变量评估

`eval/arch_metrics.py` 输出 JSON 指标报告（`eval/arch_metrics_report.json`），统计：

- Rust 文件数、总代码行数、上帝文件分布（`>500 LOC` / `>1000 LOC`）
- 非测试代码中的 `.unwrap()` / `.expect()` 计数
- 内联补丁日记注释行数与 Top 10 噪声文件
- 90 项安全、并发/生命周期、跨平台、装配一致性、Phase 3 存储/管道/拆解、Shell AST（含 PowerShell `-enc`、编码管道混淆阻断与 `.minicoding/` / `.husky` / Host-Side Handoff 写保护）、HTTP `Host` 头 DNS Rebinding 防护、项目级声明式 `.minicoding/permissions.toml`、Per-Session Actor、7+1 Crate 收敛、Prompt Cache 零击穿、大输出落盘 + Silent-Success 测试输出折叠与 `spill.read`、MCP 延迟发现、Bubblewrap、配置 Schema、V2 压缩管道、Hashline 编辑与可执行修复指引、Mid-Turn Steering、Shadow Git 跨重启回溯与孤儿清理、Agent LSP Client + `repo.map`、SQLite 原子 Outbox + Verification Gate、ProviderTransform/故障转移/首帧流重试、动态模型目录/预算护栏（含子 Agent 成本冒泡）/多模态附件、独立 Review Sensor + Worktree Setup Hook、`minicoding init` + 权限红绿 Diff 预览 + Web/HTTP 控制面、Anthropic Thinking+Tools + 统一总输入计费口径 + 流内结构化错误 + OpenAI Responses API、角色化多模型路由 + `ToolProfile` 反膨胀与 `/context` 对齐、Stale Read 优先遮罩、HTTP/Web 多模态附件 + 专业网格视觉、Windows Job 内存限额 + 智能 `init` + A/B 消融套件与 8 任务评估不变量通过率
