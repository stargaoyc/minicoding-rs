# 总体架构与模块边界

`minicoding-rs` 采用 **7+1 Crate 严格单向 DAG + Per-Session Actor + Unified Tool Middleware Pipeline + SQLite WAL 原子 Outbox** 架构，所有前端形态共享同一 Rust 内核与单一装配根。

---

## 1. Crate 分层与依赖图

```text
                        ┌─────────────────────────────────────────┐
                        │  minicoding-desktop (Tauri 2.x sidecar) │
                        │  minicoding-web/    (React 19 + Vite 8) │
                        └────────────────────┬────────────────────┘
                                             │ HTTP/SSE + JSON-RPC 2.0
                        ┌────────────────────▼────────────────────┐
                        │        minicoding-app (L3 唯一宿主)      │
                        │  CLI │ TUI │ SDK │ HTTP/SSE │ NDJSON    │
                        │  ACP │ LSP Server │ Review │ Recipes    │
                        └─┬──────┬──────┬──────┬──────┬──────────┘
                          │      │      │      │      │
          ┌───────────────▼──┐ ┌─▼────┐ ┌▼─────┐ ┌▼───▼───────┐
          │minicoding-sandbox│ │provi-│ │store │ │   tools    │   (L2 能力层：
          │Landlock/bwrap/   │ │ders  │ │SQLite│ │fs/shell/git│    仅依赖 core，
          │Seatbelt/JobObj   │ │OpenAI│ │JSONL │ │LSP/repo.map│    互不依赖)
          └────────┬─────────┘ │Anth. │ │Shadow│ │MCP/worktree│
                   │           │Ollama│ │Memory│ └─────┬──────┘
                   │           └──┬───┘ └──┬───┘       │
                   └──────────────┴────┬───┴───────────┘
                                       ▼
          ┌───────────────────────────────────────────────────────┐
          │   minicoding-core (L1 编排引擎与零重依赖核心)           │
          │   Model │ Traits │ Runtime │ Actor │ V2 Compaction    │
          │   Shell AST │ Policy │ Hooks │ Catalog │ ToolPipeline │
          └────────────────────────────┬──────────────────────────┘
                                       ▲
          ┌────────────────────────────┴──────────────────────────┐
          │   minicoding-protocol (L1 线协议 DTO + EventCursor)    │
          └───────────────────────────────────────────────────────┘
```

### 各 Crate 职责

| Crate | 层级 | 核心职责 | 显式禁止 |
| :--- | :---: | :--- | :--- |
| `minicoding-core` | L1 | 数据模型、能力 Trait、`Runtime`、Per-Session Actor、`ContextManagerImpl`（V2 压缩）、`BuiltinPolicy` + 纯 Rust `shell_ast`、`HookRegistry`、`ModelCatalog`、`ToolPipeline`（溢出落盘与 Silent-Success 折叠）、`ProjectPermissions` | 禁止引入网络客户端、SQLite、平台 FFI、TUI/Web 框架（由 `tests/architecture.rs` 守卫） |
| `minicoding-protocol` | L1 | JSON-RPC 2.0 请求/响应/通知 DTO、`EventDto`、`EventCursor`、`ts-rs` TypeScript 导出 | 禁止包含业务逻辑 |
| `minicoding-sandbox` | L2 | Linux Landlock ABI4 + Bubblewrap (`--unshare-net`) + `seccomp`（opt-in）、macOS Seatbelt、Windows Job Object（64 进程 + 4 GiB 内存上限）、沙箱拒绝检测与熔断器 | 禁止依赖其他 L2 Crate |
| `minicoding-providers` | L2 | OpenAI Chat、OpenAI Responses (`/v1/responses`)、Anthropic（ThinkingBlock + signature + Prompt Cache 断点）、Ollama、`ProviderTransform`、`RetryProvider`（含首帧错误探测）、`FallbackProvider`、`RoleRouter` | 禁止依赖其他 L2 Crate |
| `minicoding-store` | L2 | `JsonlStorage`、`SqliteStore`（WAL + FTS5 + `AtomicSessionOutbox` + Session Tree `parent_id`）、独立 Shadow Git 检查点、`MemoryStore`、`SkillStore`、`FileAuditSink` | 禁止依赖其他 L2 Crate |
| `minicoding-tools` | L2 | `fs.*`（含 Hashline 编辑与可执行错误切片）、`shell.*`、`web.*`（SSRF 保护）、`git.*`、`repo.map`（纯 Rust 符号提取 + PageRank）、Agent LSP Client + 写后诊断中间件、`task.*`、`plan.*`、`worktree`、MCP Client/Server（`rmcp` + 延迟发现） | 禁止依赖 `minicoding-app` |
| `minicoding-app` | L3 | 唯一装配根（`sdk::builder` / `sdk::provider_setup` / `server::runtime_builder`）、CLI、TUI、HTTP+SSE Control API、NDJSON、ACP、LSP Server、Rust SDK (`Client`) | 禁止出现双轨逻辑漂移 |
| `minicoding-desktop` | L3+ | Tauri 2.x 桌面壳，以 sidecar 方式拉起 `minicoding-server` 并复用系统 keyring | 默认不随 `--all-features` 编译 |
| `minicoding-web/` | 前端 | React 19 + Vite 8 + Tailwind v4 SPA，支持 SSE 断线游标恢复、红绿 Diff 审批、多模态图片粘贴、持久化 Thinking 折叠展示 | 禁止包含业务/权限短路逻辑 |

---

## 2. Per-Session Actor 并发模型

为消除共享锁竞争与取消阻塞，每个会话由独立 `SessionActor` 驱动，外部（CLI / TUI / HTTP Server / SDK）仅持有轻量可克隆的 `SessionHandle`：

- **命令通道分流**：控制面命令（`CancelTurn`、`GetStatus`、`GetContextBreakdown`、`GetCostStats`、`PushSteering`、`SwitchWorkdir`、`SetModel`、`Compact`、`Rewind`）通过独立控制通道即时响应，**零死锁中断**运行中的 turn。
- **有限状态机（`TurnPhase`）**：`Idle -> Preparing -> Streaming -> ExecutingTools -> Idle`，借助 RAII 守卫在任意错误或取消路径重置状态；同会话并发提交受单 turn 门闩保护，允许入队有界 `follow_up` 或走 Mid-Turn Steering。
- **原子工作区快照（`WorkspaceSnapshot`）**：将 `workdir` 与 `sandbox_policy` 封装在单一 `Arc<RwLock<WorkspaceSnapshot>>` 中，`switch_workdir` 同步刷新 `PolicyPersist`、`FileChangeJournal`、`PromptContext`、`DiskSkillStore` 五处锚点。

---

## 3. 正交 V2 上下文引擎与 Prompt Cache 保护

### 3.1 缓存前缀零击穿
- `PromptPipeline` 使用 `EPHEMERAL_SYSTEM_DELIMITER` 严格切分**稳定前缀**（身份、工具规则、`AGENTS.md`、长期记忆）与**每轮瞬态尾块**（`<hook_context>`、提醒）。
- Anthropic 适配器仅对稳定前缀块与工具列表末位打 `cache_control: ephemeral` 断点；OpenAI Chat/Responses 透传 `prompt_cache_key`。

### 3.2 三轴压缩管道（高低水位滞回）
触发轴分为 `PreTurn`（超 85% 高水位压回 60% 低水位）、`MidTurn`（单轮工具累积超限或 400 `ContextLength` 紧急压回）、`ModelSwitch`（切换至更小窗口模型时预压缩）与 `Manual`（`/compact [focus]`）：

1. **L1 观测遮罩（`mask.rs`）**：
   - **阶段 0（Stale Read 优先折叠）**：扫描时间线，若某路径在 `fs.read` 之后发生了 `fs.write` / `fs.edit` / `fs.multiedit` / `fs.delete` / `git.apply`，优先将该过时读结果折叠为 `[observation masked (stale: path modified in later turn): ...]`；
   - **阶段 1（前缀观测遮罩）**：保留尾部最新受保护窗口，按时间升序折叠早期大工具输出，不破坏前缀顺序。
2. **L2 结构化连续前缀摘要（`summarize.rs` / `fallback.rs`）**：
   - 优先路由至 `ModelRole::Summarizer`（其次 `[provider.small]`，再其次主 provider）；
   - 严格取最旧连续前缀并按 `tool_group` 对齐 `assistant(tool_calls)` 与 `tool_result` 边界，绝不跨时间线抠洞；
   - 摘要输入强制包裹 `<transcript_data>` 防 Prompt Injection，失败时降级至确定性启发式摘要。
3. **L3 原子组前缀截断（`hard_truncate.rs`）**：仅在 L1/L2 后仍超水位时按原子工具组整组丢弃最旧前缀，并受 `CompressCircuitBreaker`（防 thrash 死循环）监控。

---

## 4. 工具管线与高精度编辑闭环

1. **波次并发调度（`dispatch.rs`）**：相邻 `SideEffect::None` 工具聚合并行执行（上限 `tools.parallel_reads`，仍经 `PermissionPolicy` 校验路径边界与 `PreToolUse` Hook）；副作用工具严格串行，结果按原 `tool_calls` 顺序回填。
2. **统一中间件管线（`ToolPipeline`）**：
   - `ToolOutputSpillMiddleware`：
     - **Silent Success, Verbose Failure**：成功 `shell.run` 若产出 `>= 30` 行重复通过日志（`test ... ok` / `PASSED`）且无任何错误/失败标记，自动落盘完整日志并在上下文保留紧凑汇总；失败输出原样完整保留；
     - **大输出落盘**：超 32 KiB 文本以 `0600` 权限落盘至 `~/.minicoding/tmp/<session>/<call_id>.log`，上下文保留头尾预览并引导使用会话隔离只读工具 `spill.read` 分页查阅。
   - `LspDiagnosticsMiddleware`：写文件工具执行后自动触发对应语言服务器（`rust-analyzer` / `typescript-language-server` / `pyright` / `gopls`）并将新增 Error/Warning 诊断回灌工具结果。
3. **Hashline 行寻址编辑**：`fs.read(with_hashes=true)` 返回 12 位全文件 SHA-256 checksum 与每行 4 位内容哈希；`fs.edit` / `fs.multiedit` 按行号降序原子替换，并在发生 `StaleChecksum` / `LineHashMismatch` 时直接附带目标行附近最多 15 行最新 Hashline 切片（Error-as-Fix-Instruction）。
4. **反工具集膨胀（`ToolProfile`）**：通过 `tools.profile = "minimal" | "standard" | "full"` 动态裁剪每轮下发的 Tool Schema，并与 `/context` 空间统计严格对齐。

---

## 5. Multi-Provider 抽象与路由

| 组件 | 职责 |
| :--- | :--- |
| `ProviderTransform` | 按目标协议规整消息序列（合并相邻同角色、修复首消息角色、剥离非 Anthropic 通道的 `ContentBlock::Thinking`） |
| `OpenAiResponsesProvider` | 原生对接 `/v1/responses`，支持 `instructions`、`function_call`/`function_call_output`、`input_image`、`reasoning`、`prompt_cache_key`、流内 `response.failed` 错误映射与远端 Compaction 声明 |
| `AnthropicProvider` | 支持 Extended Thinking + Tool Use 交错多跳（持久化 `ContentBlock::Thinking { thinking, signature }`）、双缓存断点、流内 `overloaded_error` 映射，并将 `input_tokens` 统一折算为总输入口径（`uncached + cache_read + cache_write`） |
| `RetryProvider` | 指数退避 + splitmix64 抖动 + `Retry-After` 上限截断 + **流首帧可重试错误探测**（尚未输出任何 delta 时透明重试） |
| `FallbackProvider` | 读取 `[[provider.fallbacks]]`，在 429/5xx 时冷却 60s 自动切换并清空旧主模型覆盖名 |
| `RoleRouter` | 将 `[provider.roles]` 路由至 `Summarizer`、`FastSearch`（Explore 子 Agent）、`Planner`（Plan 子 Agent）与 `Reviewer`（独立审查传感器） |
| `ModelCatalog` + `SessionCostStats` | 内置主流模型窗口/定价表 + `~/.minicoding/models.json` 覆盖；子 Agent 成本自动通过 `SessionCostStats::merge` 冒泡至父会话并纳入 `max_budget_usd` 护栏 |

---

## 6. 独立 Shadow Git 检查点与 Outer Harness

- **Shadow Git 检查点（`minicoding-store/src/checkpoint.rs`）**：在 `~/.minicoding/checkpoints/<session_hash>/` 维护独立裸 git 仓，绝不触碰用户 `.git`；记录每轮前后快照（覆盖 `shell.run` 产生的改动），跨重启持久化，`/rewind` 精确清理检查点之后的新增文件并支持 `/redo-rewind`。
- **Verification Gate**：在 `exec` / `recipe` 结束前自动在沙箱内执行 `[verify] command`，失败时将退出码与诊断回灌模型自修（上限 `max_retries`）。
- **独立只读 Review Sensor**：`minicoding review` / `exec --review` 以独立只读工具集与上下文审查 `git diff`，可选路由至 `[provider.roles.reviewer]`。
