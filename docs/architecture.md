# 系统架构与模块边界

`minicoding-rs` 采用 `7+1` Crate 单向 DAG 分层：底层协议与核心运行时集中在 L1，各能力实现位于 L2 且彼此不依赖，`minicoding-app` 作为唯一装配根承载所有二进制与接入协议。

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
          ┌───────────────▼──┐ ┌─▼──────┐ ┌▼─────┐ ┌▼───▼───────┐
          │minicoding-sandbox│ │provi-  │ │store │ │   tools    │   (L2 能力层：
          │Landlock/bwrap/   │ │ders    │ │SQLite│ │fs/shell/git│    仅依赖 core，
          │Seatbelt/AppCont. │ │OpenAI  │ │Shadow│ │repo.map    │    互不依赖)
          └────────┬─────────┘ │Resp.API│ │Memory│ │LSP/MCP     │
                   │           │Retry   │ │Skills│ └─────┬──────┘
                   │           └──┬─────┘ └──┬───┘       │
                   └──────────────┴────┬─────┴───────────┘
                                       ▼
          ┌───────────────────────────────────────────────────────┐
          │   minicoding-core (L1 编排引擎与零重依赖核心)           │
          │   Model │ Traits │ Runtime │ Actor │ Compaction       │
          │   Shell AST │ Policy │ Hooks │ Catalog │ ToolPipeline │
          └────────────────────────────┬──────────────────────────┘
                                       ▲
          ┌────────────────────────────┴──────────────────────────┐
          │   minicoding-protocol (L1 线协议 DTO + EventCursor)    │
          └───────────────────────────────────────────────────────┘
```

### 各 Crate 职责与边界

| Crate | 层级 | 核心职责 | 边界约束 |
| :--- | :---: | :--- | :--- |
| `minicoding-core` | L1 | 数据模型、能力 Trait、`Runtime`、Per-Session Actor、`ContextManagerImpl`、纯 Rust `shell_ast`、`BuiltinPolicy`（含 `Auto` 分类器）、`HookRegistry`、`ModelCatalog`、`ToolPipeline`、`tool.search`、`ProjectPermissions` | 禁止引入网络客户端、SQLite、平台 FFI、TUI/Web 框架（由 `tests/architecture.rs` 静态校验） |
| `minicoding-protocol` | L1 | JSON-RPC 2.0 DTO、`EventDto`/`EventKind`、`EventCursor`、`Workspace*` DTO、`ts-rs` TypeScript 类型导出 | 禁止包含业务逻辑 |
| `minicoding-sandbox` | L2 | Linux Landlock + Bubblewrap（`--unshare-net`）+ 可选 `seccomp`；macOS Seatbelt；Windows Job Object + 令牌特权剥离 + `ReadOnly` Low MIC + 原生 AppContainer/LPAC；沙箱拒绝识别与熔断 | 禁止依赖其他 L2 Crate |
| `minicoding-providers` | L2 | 纯 OpenAI 协议栈（`OpenAiProvider` Chat Completions + `OpenAiResponsesProvider` `/v1/responses`）、`ProviderTransform`、`RetryProvider`、`FallbackProvider`、`RoleRouter`、模型目录同步与 `/models` 实时探测 | 禁止依赖其他 L2 Crate |
| `minicoding-store` | L2 | 必选 `SqliteStore`（WAL + 只读连接池 + FTS5 + `AtomicSessionOutbox` + `auto_memories` + `session_tasks` + Session Tree `parent_id`）、独立 Shadow Git 检查点、索引优先记忆贡献者、`SKILL.md` 存储、只读一次性 `legacy_jsonl.rs` 迁移读取与导出 | 禁止依赖其他 L2 Crate |
| `minicoding-tools` | L2 | `fs.*`（含 Hashline 编辑）、`shell.*`（零轮询后台任务）、`web.*`（SSRF + IP Pinning）、`git.*`、统一 `repo.map`（PageRank 骨架 + 增量离线符号索引）、Agent LSP 客户端（自动回退至内置符号索引）、`task.*`、`plan.*`、`worktree`、MCP 客户端（SHA-256 锁定 + `rmcp`） | 禁止依赖 `minicoding-app` |
| `minicoding-app` | L3 | 唯一装配根（`sdk::builder` / `sdk::provider_setup` / `server::runtime_builder`）、CLI、TUI、HTTP/SSE 服务、ACP v1、嵌入式 Rust SDK（`Client`） | 禁止装配漂移 |
| `minicoding-desktop` | L3+ | Tauri 2.x 桌面壳，以 sidecar 拉起 `minicoding serve` 并复用系统钥匙串 | 默认不随 `--all-features` 编译 |
| `minicoding-web/` | 前端 | React 19 + TypeScript 7 + Vite 8 + Tailwind v4 SPA，提供分组工具卡片、重试倒计时、命令面板（`Ctrl/⌘ K`）、红绿 Diff 审批与推理块折叠 | 禁止包含编排或权限短路逻辑 |

---

## 2. Per-Session Actor 与事件流模型

每个会话由独立 `SessionActor` 驱动，外部宿主（CLI / TUI / HTTP Server / ACP / SDK）仅持有可克隆的 `SessionHandle`：

- **控制面与数据面分流**：`CancelTurn`、`GetStatus`、`GetContextBreakdown`、`GetCostStats`、`PushSteering`、`SwitchWorkdir`、`SetModel`、`Compact`、`Rewind` 经独立控制通道即时处理，运行中可随时取消。
- **有限状态机（`TurnPhase`）**：`Idle -> Preparing -> Streaming -> ExecutingTools -> Compacting -> Cancelling -> Idle`，由 RAII 守卫在所有退出路径复位；单会话同时间仅运行一个 turn，支持轮中 `/steer` 与有界 `follow_up` 队列。
- **原子工作区快照（`WorkspaceSnapshot`）**：将 `workdir` 与 `sandbox_policy` 封装在单一 `Arc<RwLock<WorkspaceSnapshot>>` 中，`switch_workdir` 同步刷新策略持久化、检查点、Prompt 上下文与技能目录。
- **SSE 游标与瞬态快路径**：
  - HTTP SSE 在返回前同步完成 `subscribe_sequenced()`，消除首包竞态；
  - `EventCursor::allocate_ephemeral_seq()` 为高频瞬态事件（`Token`、`ReasoningDelta`、`LlmRetrying`）单调赋序并直通实时广播，不写入 1024 槽状态历史环；
  - `EventCursor::evicted_through` 仅在历史环实际发生淘汰时推进；服务重启后若客户端断点落在重启前已持久化区间（`after_seq < seeded_durable`），自动先走持久化重放再无缝衔接内存实时环事件。

---

## 3. 上下文引擎、规则分层与增量压缩

### 3.1 System Prompt 顺序与缓存前缀
`PromptPipeline` 按固定顺序拼装系统提示词：
1. **稳定可缓存前缀（第 1–6 段，`cacheable = true`）**：`Identity` → `System` → `ProjectRules`（`AGENTS.md` 分层文档）→ `TaskGuidelines` → `Communication` → `Environment`。
2. **动态尾段（第 7–9 段，`cacheable = false`）**：`ToolSummary`（含延迟工具单行索引）、`Extension`（路径作用域规则、SQLite `auto_memories` 实时记忆、直连 SQLite `session_tasks` 的任务进度段 `ProgressContributor`、Hook 注入）、`Skills`。
3. 稳定前缀与动态尾段由 `EPHEMERAL_SYSTEM_DELIMITER` 分隔，避免每轮动态内容变化破坏 OpenAI Chat/Responses 前缀缓存（`prompt_cache_key`）；所有带边界标签的段在拼装层统一执行大小写不敏感闭合标签转义（C-05）。

### 3.2 路径作用域规则（Path-Scoped Rules）
`ScopedRulesContributor` 递归读取 `<workdir>/.minicoding/rules/*.md` 与 `<workdir>/.agents/rules/*.md`（拒绝符号链接，单文件 ≤ 16 KiB，最多 32 文件，总注入 ≤ 24 KiB，经脱敏处理）：
- 支持 YAML Frontmatter 的 `paths:`、`globs:`（支持 `**`、`*`、`?`、`{a,b}`）与 `priority:`（`critical`/`high`/`normal`/`low` 置顶排序）；
- 无 `paths`/`globs` 的规则始终生效；声明路径条件的规则仅当当前活跃文件命中任一 glob 时注入。

### 3.3 增量压缩管道
触发路径涵盖 `PreTurn`（超 85% 高水位压回 60% 低水位）、`MidTurn`（单轮工具累积超限或上游 `ContextLength` 应急压缩）、`ModelSwitch`、`Manual`（`/compact [focus]`）及轻量级 `soft_compact_messages`：

1. **软消息数 L1 微压缩**：默认 `[context] soft_compact_messages = 80`，达到阈值且距上次微压缩新增 ≥ 24 条时，零 LLM 开销折叠早期旧工具输出（保留最近 8 条尾部）。
2. **L1 观测遮罩（`mask.rs`）**：优先折叠已被后续写改覆盖的过时 `fs.read`，再按时间从旧到新折叠早期大工具输出。
3. **L2 增量式结构化前缀摘要（`summarize.rs` / `fallback.rs`）**：按 `tool_group` 对齐 `tool_use`/`tool_result` 原子边界；二次及以上压缩保留 `<previous_checkpoint>`，仅对新增历史 `<new_delta_transcript>` 执行 delta 合并；LLM 失败或超时按降级链回落启发式增量摘要。
4. **L3 原子组前缀截断（`hard_truncate.rs`）**：仅在 L1/L2 后仍超水位时整组丢弃最旧前缀，受 `CompressCircuitBreaker` 监控防反复震荡。

---

## 4. 工具管线与代码导航

1. **波次并发调度（`dispatch.rs`）**：相邻 `SideEffect::None` 只读调用并行执行（上限 `tools.parallel_reads`，仍走路径沙箱与 `PreToolUse` Hook）；副作用调用严格串行并按原调用序回填。
2. **工具中间件（`ToolPipeline`）**：
   - `ToolOutputSpillMiddleware`：成功 `shell.run` 产出大量重复通过行（`test ... ok` / `PASSED`）时自动折叠为摘要并保留失败输出原文；超 32 KiB 文本以 `0600` 落盘供 `spill.read` 流式分页读取。
   - `LspDiagnosticsMiddleware`：写文件后自动拉取语言服务器诊断并经脱敏与标签转义附加至工具结果。
3. **高精度编辑与统一代码导航**：
   - `fs.read(with_hashes=true)` 为每行附加 4 位哈希，`fs.edit`/`fs.multiedit` 按行哈希校验并支持批量原子编辑；哈希失配时返回最新带哈希切片辅助自修。
   - `repo.map` 统一承载 PageRank 仓库骨架（`action="map"`）与并行增量离线符号检索（`search` / `definition` / `references` / `outline`，共享 mtime 缓存索引），同时作为 `lsp.*` 在无语言服务器环境下的自动回退。

---

## 5. Provider 规整与可靠性层

| 组件 | 职责 |
| :--- | :--- |
| `OpenAiProvider` | 标准 `/v1/chat/completions` 流式 SSE 实现，支持兼容网关与本机环回免密钥访问 |
| `OpenAiResponsesProvider` | `/v1/responses` 原生 SSE 实现，支持 `reasoning` 增量、工具调用与 `previous_response_id` |
| `ProviderTransform` | 规整消息角色序列、清洗超长或冲突 `tool_call_id`、剥离持久化 `Thinking` 块、为推理模型剥离不支持的采样参数 |
| `RetryProvider` | 建链及首帧前 429/5xx 指数退避，支持 `retry-after-ms`、`Retry-After`、`x-ratelimit-reset-*`，实时广播 `Event::LlmRetrying` |
| `FallbackProvider` | 主模型耗尽重试或触发 402/429/5xx 时按顺序故障转移至 `[[provider.fallbacks]]` |
| `RoleRouter` | 按 `[provider.roles]` 为不同任务角色路由专用模型与参数，供子 Agent 按职责分派 |
