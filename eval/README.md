# minicoding-rs 评估与架构门禁体系

本项目提供两套互补的自动化评估：

1. **端到端任务评估（`eval/runner.py`）**：按 L1–L4 四层验证 Coding Agent 的代码生成、精确编辑、终端操作与仓库级 issue 修复能力；
2. **架构、安全不变量与代码卫生评估（`eval/arch_metrics.py` + `eval/test_arch_invariants.py`）**：对应 `docs/rfc-v2-architecture.md` 的量化门禁，对安全边界、并发/生命周期、协议合规性及代码健康度做确定性校验与指标落盘。

## 1. 四层任务评估（L1–L4）

```text
L4 端到端  (SWE-bench 式：issue -> patch，cargo test 判定)
L3 终端    (Terminal-Bench 式：目录与文件最终状态判定)
L2 编辑    (Aider polyglot 式：既有代码 bug 修复，2 次机会)
L1 基础    (HumanEval 式：单文件函数实现与单测编译判定)
```

### 核心指标

- **Resolution Rate**：每层独立统计的通过率
- **Cost per Task**：基于 `eval/metrics.py` 从会话日志提取的输出 token 费用估算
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
```

### 当前任务清单

| ID | 层 | 目录 | 任务 | 判定方式 | 覆盖能力 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| L1-001 | L1 基础 | `tasks/L1_basic` | Rust `fib(n)` 实现与单测 | 编译 + `cargo test` | `fs.write` + `shell.run` |
| L2-001 | L2 编辑 | `tasks/L2_edit` | 修复 `add` 函数减法 bug | 既有仓库 + `cargo test` | `fs.read` + `fs.edit` + `shell.run` |
| L3-001 | L3 终端 | `tasks/L3_terminal` | 创建前后端目录与入口文件 | 文件存在与内容检查 | `shell.run` + `fs.write` |
| L4-001 | L4 端到端 | `tasks/L4_e2e` | 实现 `sum` 修复仓库失败单测 | `cargo test` 全绿 | 多轮工具链闭环 |

## 2. 架构与安全不变量评估

`eval/arch_metrics.py` 输出 JSON 指标报告（`eval/arch_metrics_report.json`），统计：

- Rust 文件数、总代码行数、上帝文件分布（`>500 LOC` / `>1000 LOC`）
- 非测试代码中的 `.unwrap()` / `.expect()` 计数
- 内联补丁日记注释行数与 Top 10 噪声文件
- 76 项安全、并发/生命周期、跨平台、装配一致性、Phase 3 存储/管道/拆解、Shell AST、Per-Session Actor、7+1 Crate 收敛、Prompt Cache 零击穿、大输出落盘与 `spill.read`、MCP 延迟发现、Bubblewrap、配置 Schema、V2 压缩管道、Hashline 编辑、Mid-Turn Steering、Shadow Git 回溯、Agent LSP Client + `repo.map`、SQLite Outbox + Verification Gate、ProviderTransform/故障转移与 TOML Recipes 不变量通过率
