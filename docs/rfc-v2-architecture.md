# RFC-001: minicoding-rs V2 架构演进与工程治理方案

- **状态**: Phase 0 / Phase 1 / Phase 2 / Phase 3 全部代码演进已落盘（49 项自动化架构与安全不变量门禁就绪，待全量编译与回归验收）
- **基线版本**: `v1.0.0`（commit `d9072bf`）
- **目标版本**: `v2.0.0`（分阶段平滑演进，每阶段保持可编译、可测试、可回滚）

---

## 1. 背景与现状诊断

`v1.0.0` 完成了功能面覆盖（18 个 Cargo crate + Web + Desktop，支持 CLI / TUI / Web / Desktop / MCP / NDJSON / ACP / LSP），但在生产级稳定性、安全边界闭合度与可维护性上存在五个结构性根因，导致高危缺陷在局部修复后持续复发：

1. **编排层膨胀为 God Object**：`minicoding-core` 虽声明“零实现”，但 `Runtime` 聚合根持有 25+ 依赖与 7 种同步原语（`std::sync::{Mutex, RwLock}`、`tokio::sync::{Mutex, RwLock}`、`Atomic{Bool, U32, U64}`），单个文件超过 1,500 行。`switch_workdir` 仅更新 `Runtime.workdir`，导致 `sandbox_policy`、`PolicyPersist`、`FileChangeJournal`、`PromptContext`、`DiskSkillStore` 五处锚点永久分裂。
2. **过度垂直拆分与双轨装配漂移**：将 400 行内存账本等小模块独立拆为 18 个 crate 且禁止横向依赖，导致缺失单一 Composition Root。`minicoding-sdk/src/builder.rs`（1,324 行）与 `minicoding-server/src/runtime_builder.rs`（481 行）各自装配一遍，Web/Desktop 缺失 Hooks、AutoMemory 注入、Subagent、MCP Client 与 PromptPipeline；脱敏、SSRF、子进程 env 白名单、keyring 读取各存在 2~4 套漂移实现。
3. **双写无对账与双序号空间错位**：会话同时维护 `JsonlStorage`（消息日志）、`JsonlEventStore`（事件流）、`SnapshotStore`、`index.json` 与 `EventCursor`（含高频瞬态 `Token`）。`Runtime::persist_event` 与 `ServerSession::push_event` 各自编号，使 SSE durable recovery 无法与持久化 `seq` 对齐；并发写依赖 `fs2` 锁与 `unlink`，存在锁脑裂与阻塞 Tokio 调度线程问题。
4. **安全防线倒置与单测盲区**：策略层 `builtin.rs` 膨胀至 2,750 行，靠字符串切分枚举 Shell 危险命令，漏掉 `fs.multiedit`、`git.apply`、`git diff --output=...`、带参 wrapper（`timeout 10 rm -rf /`）等旁路；只读桶绕过 `PermissionPolicy` 使 `check_file_read` 成为死代码；`ServerSession` 强 `Arc` 循环引用导致后台 task 与内存永久泄漏；TUI 串行命令循环阻塞 `CancelTurn`；Anthropic 多工具结果未合并同角色消息。
5. **代码噪声与 AI 生成痕迹过重**：源码与注释中大量混杂演进流水账（如“此前……现改为……”、“§x-Px 修复”、“已实测复现”、防御性自我辩解），掩盖了真实不变量；部分文档与代码脱节（如 `eval/README.md` 引用不存在的调研路径与任务条目）。

---

## 2. V2 目标架构

V2 采用 **Unified Engine + Per-Session Actor FSM + Middleware Pipeline + SQLite WAL Single Source of Truth** 架构：

```text
+----------------------------------------------------------------------+
|                Thin Frontends (纯协议客户端，零业务逻辑)                |
|   CLI (one-shot / exec) | TUI (ratatui) | Web (React) | Desktop      |
|   IDE Adapters (ACP / LSP)              | External MCP Server        |
+----------------------------------+-----------------------------------+
                                   | JSON-RPC 2.0 / UDS or HTTP+SSE
                                   v
+----------------------------------------------------------------------+
|              Unified Agent Engine / Local Daemon (单一装配根)          |
|                                                                      |
|  [Session Supervisor]                                                |
|    Per-Session Actor Task (独占 &mut SessionState，零锁竞争)           |
|      - Input:  mpsc::Receiver<SessionCommand> (Submit/Cancel/Approve)|
|      - FSM:    Idle -> Streaming -> WaitingApproval -> ExecTools     |
|      - Scope:  Arc<WorkspaceSnapshot> (原子工作区快照，整体替换)       |
|                                                                      |
|  [Unified Tool Middleware Pipeline]                                  |
|    ToolCall -> PathGuard -> Policy & Hook Gate -> Approval Gate      |
|             -> Sandbox Subprocess Runner -> Secret Redactor          |
|             -> Audit & Undo Journal                                  |
|                                                                      |
|  [Single Source of Truth Storage: SQLite WAL + FTS5]                 |
|    sessions | events (唯一单调 seq) | messages_view | approvals      |
|    audit_log | memory_fts5 (替代手写 JSONL/index.json/BM25/fs2 锁)    |
+----------------------------------------------------------------------+
```

### 2.1 Crate 拓扑收敛（18 Crates -> 7 Crates）

| V2 Crate | 合并来源 | 职责边界 |
| :--- | :--- | :--- |
| `minicoding-protocol` | `protocol` | Wire DTO、JSON-RPC 2.0、SSE 帧契约、`ts-rs` 导出 |
| `minicoding-engine` | `core` + `context` + `policy` + `hooks` + `journal` + `extension-sdk` | Actor FSM、压缩管道、统一权限/Hook 中间件、内存 Undo 账本、Prompt Pipeline |
| `minicoding-sandbox` | `sandbox` | Linux Landlock/seccomp、macOS Seatbelt、Windows Job Object、统一 Subprocess Runner |
| `minicoding-providers` | `providers` | OpenAI / Anthropic / Ollama 适配、消息角色归并、凭证解析与重试 |
| `minicoding-tools` | `tools` + `mcp` | 内置工具 + MCP Client/Server 包装，统一接入 Engine 中间件 |
| `minicoding-store` | `storage` + `memory` | SQLite WAL 单一真相源（事件流、快照、审计、权限持久化、记忆与 FTS5 检索、SKILL.md） |
| `minicoding-app` / 前端壳 | `sdk` + `server` + `cli` + `tui` + `desktop` + `web` | 单一 `EngineFactory` 装配根；HTTP/SSE/ACP/LSP 统一宿主；各端纯薄壳 |

### 2.2 关键机制设计

1. **Per-Session Actor 与可回收生命周期**：
   - 每个活跃会话由单个 Actor 持有 `SessionState`；`Submit`、`Cancel`、`ResolvePermission`、`SwitchWorkspace` 均通过控制通道投递，`Cancel` 与 `Approve` 在 `tokio::select!` 中即时响应，彻底消除 TUI 取消死锁。
   - 后台订阅任务仅持有 `Weak<ServerSession>` 并监听会话级 `CancellationToken`，会话关闭或空闲驱逐时立即终止所有关联任务，保证强引用计数归零。
2. **单一工具执行拦截管道（Middleware Pipeline）**：
   - 所有只读、写入、`git.apply`、MCP 工具及 `workspace/read` 共享同一路径校验、脱敏引擎（`LazyLock` 预编译、无早退流水线）、环境白名单（含 Windows 必备系统变量）与审计落盘。
   - `WorkspaceSnapshot` 封装 `workdir`、`sandbox_policy`、`policy_scope`、`project_doc` 与 `skills`，切换工作区执行整包替换而非局部写字段。
3. **单一事件序号与持久化边界**：
   - 持久化事件使用数据库单调递增 `event_id`；瞬态流式块（`Token`、`ReasoningDelta`）标记为 `ephemeral` 且不占用持久化序号，断线恢复语义明确无歧义。
4. **工程规范去噪（De-AI 规范）**：
   - 源码注释只描述**当前不变量、接口契约与非显而易见的设计原因**；禁止在源码中保留补丁日记、审查编号、自我辩解与时间线流水账（历史演进归档在 Git Commit 与 CHANGELOG）。
   - 禁止在测试路径中用 `cfg!(test)` 静默关闭生产安全校验；测试通过显式依赖注入（如 `PolicyConfig` / `Resolver`）实现隔离。

---

## 3. 分阶段演进计划

| 阶段 | 核心目标 | 交付物 | 验收退出门禁 |
| :--- | :--- | :--- | :--- |
| **Phase 0（已完成）** | 止血 P0 安全漏洞、内存/任务泄漏、协议必现 Bug 与代码去噪 | 安全边界闭合、生命周期泄漏修复、Anthropic/Context/Skills/Journal/TUI/Windows/Web 鉴权修复、自动化架构指标审计器 | `pytest eval/test_arch_invariants.py` 全绿；`cargo test --workspace` 全绿；全仓 AI 补丁日记注释清零 |
| **Phase 1（已完成）** | 单一装配根 + 统一工具中间件 + 工作区全锚点同步 | `minicoding-server` 复用 `minicoding-sdk` 公共装配原语；统一 `SAFE_ENV_WHITELIST` 与 `minicoding_policy::redact`；`switch_workdir` 同步 6 处锚点；`run_readonly_bucket` 强制执行 `PermissionPolicy` 与 `PreToolUse` Hook；MCP Server 接入 L0 Deny 策略与项目级凭证展开防护 | CLI 与 Server 能力矩阵 100% 一致（含 Hooks / AutoMemory / Subagent / PromptPipeline） |
| **Phase 2（核心已落地）** | 显式 Turn FSM + 双序号空间精确映射 + 非阻塞存储 | `Runtime::turn_phase()` 显式状态机 + `root_cancel_token.child_token()` 取消树；`EventCursor` 维护 `cursor_seq <-> persisted_seq` 双向检查点映射并区分瞬态事件；存储层同步 IO 与锁操作下沉 `spawn_blocking` 且消除 flock unlink 脑裂；CI 集成 `arch-invariants` 门禁 | 42 项架构与安全不变量 100% 通过；压测 500 会话创建-取消-驱逐无泄漏 |
| **Phase 3（已完成核心落地）** | SQLite WAL 持久化 + 统一存储工厂 + 迁移工具 + 中间件管道 + 上帝文件拆解 | 已落地：`StorageBackend`（`jsonl` / `sqlite`）配置与统一 `StorageBundle` 工厂，全端（CLI/SDK/Server）零碎片切换；`SqliteStore`（WAL + FTS5，统一实现 `Storage`/`EventStore`/`SnapshotStore`/`AuditSink` + 启动期 sync API）；`minicoding migrate-storage` 子命令与幂等 `migrate_jsonl_to_sqlite`；`ToolPipeline` 中间件管道端到端接入只读与副作用执行链；拆解 `rt.rs` -> `dispatch.rs`、`builtin.rs` -> `shell_rules.rs`/`patch_rules.rs`、`sdk/builder.rs` -> `session_load.rs`/`provider_setup.rs` | `cargo clippy -- -D warnings` 全绿；49 项架构与安全不变量 100% 通过；全量单测覆盖率 >= 85%；10k 会话列出 P99 < 20ms |

---

## 4. 完整测试矩阵与量化指标评估体系

### 4.1 四层测试矩阵

1. **静态架构与质量不变量测试（`eval/test_arch_invariants.py`）**：
   - 安全不变量：黑名单覆盖、`git.apply` 路径/symlink/沙箱、脱敏无早退、MCP `exec` 默认 fail-closed、Web 静态路由免鉴权、凭证解析不跨端串 key、Windows Job 失败强杀。
   - 并发与生命周期不变量：`ServerSession` 无强 `Arc` 环、TUI `CancelTurn` 非阻塞、`FileChangeJournal` 字节预算闭环。
   - 协议与逻辑不变量：Anthropic 同角色归并与 `is_error`、`SKILL.md` frontmatter 切分与 CRLF 兼容、压缩阈值一致性、紧急压缩后配对修复。
   - 代码健康度：AI 补丁日记注释密度、上帝文件数量、非测试 `unwrap()`/`expect()` 计数。
2. **Rust 单元与回归测试（`cargo test --workspace --exclude minicoding-desktop --all-features`）**：
   - 每个 P0/P1 修复均配套最小确定性回归测试，不依赖外网与真实 LLM。
3. **跨平台与协议集成测试**：
   - Linux（Landlock + seccomp）、macOS（Seatbelt）、Windows（Job Object + 盘符路径 + CRLF）编译与测试矩阵。
   - HTTP/SSE + Web 首屏加载 + 断线重连 + 多工具并行调用 E2E 测试。
4. **端到端 Agent 能力评估（`eval/runner.py`）**：
   - 覆盖 L1（代码生成）、L2（精准编辑）、L3（终端编排）、L4（仓库级 Issue 修复），输出通过率、步数、Token 成本与耗时。

### 4.2 量化评估指标与目标阈值

所有架构与质量指标由 `eval/arch_metrics.py` 自动采集并输出至 `eval/arch_metrics_report.json`：

| 指标名称 | 采集方式 | V1.0.0 基线 | Phase 0 目标 | V2.0.0 终态目标 |
| :--- | :--- | :---: | :---: | :---: |
| **P0 安全与架构不变量通过率** | `pytest eval/test_arch_invariants.py` | 见基线报告 | **100%** | **100%** |
| **关键模块 AI 补丁日记注释行数** | 正则扫描源码注释演进流水账 | 显著偏高 | **重点修复文件清零，全仓下降 >= 30%** | **< 10 行（全仓）** |
| **源码/脚本 Emoji 残留数** | 正则扫描 `.rs`/`.py` | 存在残留 | **关键路径清零** | **0** |
| **上帝文件数（> 1,000 LOC）** | 统计 `crates/**/*.rs` | 15+ | 控制不新增 | **<= 3** |
| **单文件最大代码行数** | 统计 `crates/**/*.rs` | 2,750 (`builtin.rs`) | <= 2,900 | **<= 800** |
| **重复基础设施实现数** | 脱敏/SSRF/Env 白名单/Builder 计数 | 4 类多份漂移 | 脱敏收口、凭证隔离修复 | **全部收敛为 1 份** |
| **会话驱逐后任务/内存泄漏** | 生命周期引用计数与任务退出测试 | 必然泄漏（强环） | **0 泄漏（Weak + Token）** | **0 泄漏** |
| **核心库单测行覆盖率** | `cargo llvm-cov` | >= 80%（排除 4 端） | >= 80% | **>= 85%（含 server）** |

### 4.3 本地验证命令

```bash
# 1. 采集架构与代码质量量化指标报告
python3 eval/arch_metrics.py --output eval/arch_metrics_report.json

# 2. 运行架构、安全与去噪不变量测试套件
pytest -v eval/test_arch_invariants.py

# 3. 运行 Rust 全量静态检查与单测（本地具备 Rust 工具链时）
cargo fmt --all -- --check
cargo clippy --workspace --exclude minicoding-desktop --all-targets -- -D warnings
cargo test --workspace --exclude minicoding-desktop

# 4. 运行四层 Agent 能力评估
python3 eval/runner.py
```
