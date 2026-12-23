# 系统架构与模块边界

`minicoding-rs` 采用 `7+1` Crate 单向 DAG 分层：底层协议与核心运行时集中在 L1，各能力实现彼此解耦位于 L2，`minicoding-app` 作为唯一装配根承载所有二进制与前端接入协议。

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
                        │  CLI │ TUI │ SDK │ HTTP/SSE │ ACP │ MCP │
                        └─┬──────┬──────┬──────┬──────┬──────────┘
                          │      │      │      │      │
          ┌───────────────▼──┐ ┌─▼────┐ ┌▼─────┐ ┌▼───▼───────┐
          │minicoding-sandbox│ │provi-│ │store │ │   tools    │   (L2 能力层：
          │Landlock/bwrap/   │ │ders  │ │SQLite│ │fs/shell/git│    仅依赖 core，
          │Seatbelt/AppCont. │ │OpenAI│ │Shadow│ │repo.symbol │    互不依赖)
          └────────┬─────────┘ │Anth. │ │Memory│ │LSP/MCP     │
                   │           │Ollama│ │Legacy│ └─────┬──────┘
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

| Crate | 层级 | 核心职责 | 约束 |
| :--- | :---: | :--- | :--- |
| `minicoding-core` | L1 | 数据模型、能力 Trait、`Runtime`、Per-Session Actor、`ContextManagerImpl`、纯 Rust `shell_ast`、`BuiltinPolicy`（含 `Auto` 分类器）、`HookRegistry`、`ModelCatalog`、`ToolPipeline`、`tool.search`、`ProjectPermissions` | 禁止引入网络客户端、SQLite、平台 FFI、TUI/Web 框架（由 `tests/architecture.rs` 守卫） |
| `minicoding-protocol` | L1 | JSON-RPC 2.0 DTO、`EventDto` / `EventKind`、`EventCursor`、`Workspace*` DTO、`ts-rs` TypeScript 导出 | 禁止包含业务逻辑 |
| `minicoding-sandbox` | L2 | Linux Landlock ABI4 + Bubblewrap (`--unshare-net`) + 可选 `seccomp`；macOS Seatbelt；Windows Job Object + 特权剥离 + `ReadOnly` Low MIC + 原生 AppContainer / LPAC；沙箱拒绝识别与熔断 | 禁止依赖其他 L2 Crate |
| `minicoding-providers` | L2 | OpenAI Chat、OpenAI Responses (`/v1/responses`)、Anthropic（ThinkingBlock + signature + Prompt Cache 断点）、Ollama、`ProviderTransform`、`RetryProvider`（首帧探测 + 实时 `LlmRetrying` 广播 + 多格式限流头解析）、`FallbackProvider`、`RoleRouter` | 禁止依赖其他 L2 Crate |
| `minicoding-store` | L2 | 必选 `SqliteStore`（WAL + FTS5 + `AtomicSessionOutbox` + `auto_memories` + Session Tree `parent_id`）、独立 Shadow Git 检查点、统一记忆贡献者、纯参数化 `SKILL.md` 存储、`FileAuditSink`、只读历史 `legacy_jsonl.rs` 导入与导出 | 禁止依赖其他 L2 Crate |
| `minicoding-tools` | L2 | `fs.*`（Hashline 编辑与错误修复切片）、`shell.*`（零轮询后台任务）、`web.*`（SSRF 校验）、`git.*`、`repo.map`（PageRank）、`repo.symbol`（增量离线符号索引）、Agent LSP Client（自动回退至内置符号索引）、`task.*`、`plan.*`、`worktree`、MCP Client/Server（SHA-256 锁定 + `rmcp`） | 禁止依赖 `minicoding-app` |
| `minicoding-app` | L3 | 唯一装配根（`sdk::builder` / `sdk::provider_setup` / `server::runtime_builder`）、CLI、TUI、HTTP/SSE Server、ACP、MCP Server、Rust SDK (`Client`) | 禁止双轨装配漂移 |
| `minicoding-desktop` | L3+ | Tauri 2.x 桌面壳，以 sidecar 方式拉起 `minicoding serve` 并复用系统钥匙串 | 默认不随 `--all-features` 编译 |
| `minicoding-web/` | 前端 | React 19 + TypeScript 7 + Vite 8 + Tailwind v4 SPA，提供分组工具步骤卡片、实时重试倒计时、命令面板（`Ctrl/⌘ K`）、红绿 Diff 审批与持久化 Thinking 折叠 | 禁止包含编排或权限短路逻辑 |

---

## 2. Per-Session Actor 与事件流模型

每个会话由独立 `SessionActor` 驱动，外部宿主（CLI / TUI / HTTP Server / ACP / SDK）仅持有可克隆的 `SessionHandle`：

- **控制面与数据面分流**：`CancelTurn`、`GetStatus`、`GetContextBreakdown`、`GetCostStats`、`PushSteering`、`SwitchWorkdir`、`SetModel`、`Compact`、`Rewind` 经独立控制通道即时处理，运行中可随时取消且不死锁。
- **有限状态机（`TurnPhase`）**：`Idle -> Preparing -> Streaming -> ExecutingTools -> Compacting -> Cancelling -> Idle`，由 RAII 守卫在所有退出路径复位；单会话同时间仅运行一个 turn，支持轮中 `/steer` 与有界 `follow_up` 队列。
- **原子工作区快照（`WorkspaceSnapshot`）**：将 `workdir` 与 `sandbox_policy` 封装在单一 `Arc<RwLock<WorkspaceSnapshot>>` 中，`switch_workdir` 同步刷新策略持久化、检查点、Prompt 上下文与技能目录。
- **SSE 游标与瞬态快路径**：
  - HTTP SSE 接入采用先订阅 `subscribe_sequenced()` 后派发异步任务，消除首包竞态；
  - `EventCursor::allocate_ephemeral_seq()` 为高频瞬态事件（`Token`、`ReasoningDelta`、`LlmRetrying`）单调赋序并直通实时广播，不写入 1024 槽状态历史环；
  - `EventCursor::evicted_through` 仅在历史环实际发生淘汰时推进，避免瞬态间隙导致断线重连误判 `Unrecoverable`。

---

## 3. 上下文引擎、规则分层与增量压缩

### 3.1 System Prompt 顺序与缓存前缀
`PromptPipeline` 恒常启用，按固定顺序拼装：
1. **稳定可缓存前缀（第 1–6 段，`cacheable = true`）**：`Identity` → `System` → **`ProjectRules`（`AGENTS.md` 分层文档，按重要性置顶至第 3 位）** → `TaskGuidelines` → `Communication` → `Environment`。
2. **动态尾段（第 7–9 段，`cacheable = false`）**：`ToolSummary`（含未展开延迟工具单行索引）、`Extension`（**Path-Scoped Rules**、**单一源 SQLite `auto_memories` 实时记忆**、由 `task.*` 自动同步的跨会话 `.minicoding/progress.md`、Hook 注入）、`Skills`。
3. 稳定前缀与瞬态尾段以 `EPHEMERAL_SYSTEM_DELIMITER` 分隔，Anthropic 适配器仅对稳定前缀与工具定义末位打缓存断点；OpenAI Chat/Responses 透传 `prompt_cache_key`。

### 3.2 路径作用域规则（Path-Scoped Rules）
`ScopedRulesContributor` 递归读取 `<workdir>/.minicoding/rules/*.md` 与 `<workdir>/.agents/rules/*.md`（拒绝符号链接，单文件 ≤ 16 KiB，最多 32 文件，总注入 ≤ 24 KiB，经脱敏处理）：
- 支持 YAML Frontmatter 的 `paths:`、`globs:`（含 `**`、`*`、`?`、`{a,b}`）与 `priority:`（`critical`/`high`/`normal`/`low` 置顶排序）；
- 无 `paths`/`globs` 的规则始终生效；声明路径条件的规则仅当 `PromptContext::active_files`（由 `ContextManagerImpl` 自动从近期工具调用与用户输入提取）命中任一 glob 时注入。

### 3.3 正交 V2 压缩与防 Context Collapse
触发路径涵盖 `PreTurn`（超 85% 高水位压回 60% 低水位）、`MidTurn`（单轮工具累积超限或 400 `ContextLength` 应急压缩）、`ModelSwitch`、`Manual`（`/compact [focus]`）及轻量级 `soft_compact_messages`：

1. **软消息数 L1 微压缩**：默认 `[context] soft_compact_messages = 80`，当消息数达阈值且距上次微压缩新增 ≥ 24 条时，仅执行零 LLM 开销的 L1 旧工具结果折叠（保留最近 8 条尾部），降低多步短工具链的 TPM 压力。
2. **L1 观测遮罩（`mask.rs`）**：优先折叠已被后续编辑覆盖的过时 `fs.read`（Stale Read Detection），再按时间从旧到新折叠早期大工具输出。
3. **L2 增量式结构化前缀摘要（`summarize.rs` / `fallback.rs`）**：
   - 仅摘要最旧连续前缀并按 `tool_group` 对齐 `tool_use`/`tool_result` 原子边界；
   - 二次及后续压缩自动抽离前序 `[summarized #N ...]` 为 `<previous_checkpoint>`，仅对新增历史 `<new_delta_transcript>` 执行增量 delta 合并，避免反复重摘要丢失早期关键决策；
   - LLM 失败或超时按降级链回落 `heuristic_summary_incremental()`，仍保留前序检查点主体（55% 预算）并追加增量摘要。
4. **L3 原子组前缀截断（`hard_truncate.rs`）**：仅在 L1/L2 后仍超水位时整组丢弃最旧前缀，受 `CompressCircuitBreaker` 监控防 thrash。

---

## 4. 工具管线与离线代码导航

1. **波次并发调度（`dispatch.rs`）**：相邻 `SideEffect::None` 只读调用并行执行（上限 `tools.parallel_reads`，仍过路径沙箱与 `PreToolUse` Hook）；副作用调用严格串行并按原顺序回填。
2. **工具中间件（`ToolPipeline`）**：
   - `ToolOutputSpillMiddleware`：成功 `shell.run` 产出大量重复通过行（`test ... ok` / `PASSED`）时自动折叠为汇总并保留失败输出原文；超 32 KiB 文本以 `0600` 落盘供 `spill.read` 分页读取。
   - `LspDiagnosticsMiddleware`：写文件后自动拉取语言服务器诊断并附加至工具结果。
3. **高精度编辑与离线符号跳转**：
   - `fs.read(with_hashes=true)` + Hashline `fs.edit` / `fs.multiedit`（校验失配附带最新目标行切片，保留 Windows CRLF）；
   - `repo.map`（符号提取 + PageRank 骨架）与 `repo.symbol`（按 `(path, mtime, len)` 增量缓存，支持 `search` / `definition` / `references` / `outline`，引用检索经缓存标识符集合剪枝）；
   - `lsp.definition` / `lsp.references` / `lsp.symbols` 在无外部语言服务器时自动回退至内置增量符号索引。
4. **Deferred Tool Loading**：默认 `[tools] deferred_tools = true`，首轮仅下发核心工具与 `tool.search`，其余低频与 `mcp__*` 工具按需展开。

---

## 5. Multi-Provider 通道与容错

| 组件 | 职责 |
| :--- | :--- |
| `ProviderTransform` | 规整消息角色序列、清洗超长 `tool_call_id`、为非 Anthropic 通道剥离 `Thinking` 块、为推理模型剥离不支持的采样参数 |
| `OpenAiProvider` / `OpenAiResponsesProvider` | 分别对接 `/v1/chat/completions` 与 `/v1/responses`，支持 `supports_vision` 覆盖、`prompt_cache_key`、流内错误映射与远端 Compaction 声明 |
| `AnthropicProvider` | 持久化 `ContentBlock::Thinking { thinking, signature }` 支持 Thinking+Tools 多跳、双缓存断点、统一总输入 token 计费口径 |
| `RetryProvider` | 统一解析 `retry-after-ms`、`Retry-After`（秒/浮点/HTTP-Date）与 `x-ratelimit-reset-*`；无头 429 退避放大 4×；支持首帧流错误探测并通过 `Event::LlmRetrying` 向 CLI/TUI/Web 广播实时重试倒计时 |
| `FallbackProvider` | 读取 `[[provider.fallbacks]]`，在 429/5xx 时冷却 60s 自动切换并清空旧主模型覆盖名 |
| `RoleRouter` | 将 `[provider.roles]` 映射至 `Summarizer`、`FastSearch`、`Planner`、`Reviewer` |
