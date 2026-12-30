# minicoding-rs 评估与架构门禁

本目录包含两套自动化验证工具：

1. **端到端任务基准与 A/B 消融（`eval/runner.py`、`eval/ablation.py`）**：覆盖 L1–L4 共 10 项跨语言工程任务（Rust / Python / JS-TS），验证代码生成、多点编辑、编译器诊断修复、终端操作与跨文件重构，并支持不同配置档位的可复现消融对比。
2. **架构与安全门禁（`eval/arch_metrics.py`、`eval/test_arch_invariants.py`）**：静态采集工作区代码卫生指标并校验安全边界、依赖方向与协议不变量。

---

## 1. 跨语言任务基准（L1–L4，10 项任务）

| 层级 | 验证目标 | 判定方式 |
| :--- | :--- | :--- |
| **L1 基础** | 单文件算法实现与单测 | 编译并通过 `cargo test` |
| **L2 编辑** | 单点/多点编辑与编译错误自修 | 通过 `cargo test` |
| **L3 终端** | 目录结构与入口文件创建 | 校验目标文件与内容 |
| **L4 端到端** | 跨文件重构、回归调试、Python / JS-TS 多语言缺陷修复 | 通过 `cargo test` / `unittest` / `node --test` |

### 常用命令

```bash
# 1. 运行架构与代码卫生门禁（173 项静态检查 / 177 项 pytest 用例）
python eval/arch_metrics.py --output eval/arch_metrics_report.json
python -m pytest -q --tb=short eval/test_arch_invariants.py

# 2. Mock LLM 端到端冒烟（覆盖全部 10 项任务）
python eval/mock_server.py &
python eval/runner.py

# 3. 真实模型评估（支持 --layer L1|L2|L3|L4）
OPENAI_API_KEY=sk-xxx python eval/runner.py --real --provider openai --model gpt-4o

# 4. 可复现 A/B 消融对比（输出 eval/ablation_report.md 与 eval/ablation_results.json）
python eval/ablation.py --dry-run
MINICODING_EVAL_MOCK_BASE=http://127.0.0.1:8765 python eval/ablation.py
OPENAI_API_KEY=sk-xxx python eval/ablation.py --real --provider openai --model gpt-4o
```

### 任务清单

| ID | 层级 | 目录 | 任务内容 | 验证命令 |
| :--- | :--- | :--- | :--- | :--- |
| L1-001 | L1 | `tasks/L1_basic` | Rust `fib(n)` 实现与单测 | `cargo test` |
| L2-001 | L2 | `tasks/L2_edit` | 修复 `add` 函数逻辑错误 | `cargo test` |
| L2-010 | L2 | `tasks/L2_hashline_multi` | 修复 `TokenBucket` 3 处边界缺陷 | `cargo test` |
| L2-011 | L2 | `tasks/L2_diag_fix` | 根据编译诊断修复借用与泛型约束错误 | `cargo test` |
| L3-001 | L3 | `tasks/L3_terminal` | 创建前后端目录与入口文件 | 校验脚本 |
| L4-001 | L4 | `tasks/L4_e2e` | 实现 `sum` 修复失败单测 | `cargo test` |
| L4-010 | L4 | `tasks/L4_struct_refactor` | 跨文件为结构体新增 `timeout_ms` 并更新构造器 | `cargo test` |
| L4-011 | L4 | `tasks/L4_regression_debug` | 修复 UTF-8 截断 panic 与行号偏移 | `cargo test` |
| L4-012 | L4 | `tasks/L4_py_bugfix` | 修复 Python 滑动窗口限流配额缺陷 | `python -m unittest` |
| L4-013 | L4 | `tasks/L4_ts_bugfix` | 修复 JS/TS 深度合并原型污染与数组合并问题 | `node --test` |

`eval/ablation_report.md` 收录了 `agnes-3.0-flash` 在全部 10 项任务上的实测基线：`baseline` 8/10（80.0%，缓存命中 88.5%，$0.00790）→ `v2-standard` 9/10（90.0%，缓存命中 92.3%，$0.01738）→ `v2-full` 10/10（100.0%，缓存命中 94.3%，$0.01797）。历史 `dry-run` 草稿与原始日志归档于 `docs/archive/eval/`。

---

## 2. 架构、安全与代码卫生门禁（173 项）

`eval/arch_metrics.py` 生成结构化报告（`eval/arch_metrics_report.json`），覆盖以下维度：

| 门禁类别 | 核心校验项 |
| :--- | :--- |
| **代码卫生** | 禁止超过 1,000 行的 Rust 源文件（含测试）、禁止非测试代码出现 `.unwrap()` / `.expect()`、禁止补丁日记式注释 |
| **依赖边界** | 强制 `7+1` Crate 单向 DAG，确保 `minicoding-core` 不引入网络、SQLite 或平台重依赖 |
| **安全与沙箱** | L0 不可覆盖黑名单、Shell AST 防绕过、Host-Side Handoff 写保护、Linux/macOS/Windows OS 沙箱、HTTP `Host` 守卫与凭据脱敏 |
| **运行时与存储** | Per-Session Actor 并发隔离、增量上下文压缩、Shadow Git 检查点、SQLite WAL 单一主存储与原子 Outbox |
| **协议与前端** | 纯 OpenAI 协议栈（Chat Completions + Responses API）、ACP v1 线协议、Web/Desktop 渲染安全与鉴权边界 |

> 注：具体的行为级与边界条件回归主要通过各 Crate 的 Rust `#[test]` 与前端 `vitest` 用例验证，`arch_metrics.py` 聚焦于跨仓架构边界与静态卫生约束。
