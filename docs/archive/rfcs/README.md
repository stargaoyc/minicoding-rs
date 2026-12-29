# Architecture RFCs

本目录记录 `minicoding-rs` 自 v2.0 起的架构演进提案（均已落地）：

| 编号 | 文档 | 目标版本 | 状态 | 核心范围 |
| :--- | :--- | :---: | :---: | :--- |
| RFC-0001 | [0001-v2-architecture.md](0001-v2-architecture.md) | `v2.0.0` | Implemented | 单一装配根、SQLite WAL + FTS5、`ToolPipeline` 与安全边界收口 |
| RFC-0002 | [0002-actor-ast-consolidation.md](0002-actor-ast-consolidation.md) | `v2.0.0` | Implemented | 零依赖纯 Rust Shell AST、Per-Session Actor、`18 -> 7+1` Crate 物理收敛 |
| RFC-0003 | [0003-v2-1-harness-evolution.md](0003-v2-1-harness-evolution.md) | `v2.1.0` | Implemented | 正交 V2 压缩管道、Hashline 编辑、Mid-Turn Steering、Shadow Git 回溯、Agent LSP Client + `repo.map`、SQLite Outbox + Verification Gate + Recipes |
| RFC-0004 | [0004-v2-2-closure-and-harness.md](0004-v2-2-closure-and-harness.md) | `v2.2.0` | Implemented | 全链路接线收口、动态模型目录、`/cost` + `max_budget_usd`、多模态附件、独立只读 Review Sensor、`minicoding init`、红绿 Diff 审批预览、8 任务评估套件 |
| RFC-0005 | [0005-v2-3-harness-excellence.md](0005-v2-3-harness-excellence.md) | `v2.3.0` | Implemented | Anthropic Thinking+Tools 持久化、OpenAI Responses API、`RoleRouter` + `ToolProfile`、Stale Read 优先遮罩、HTTP/Web 多模态、Windows 内存限额、A/B 消融与零信任加固 |
| RFC-0006 | [0006-v2-4-flagship-consolidation.md](0006-v2-4-flagship-consolidation.md) | `v2.4.0` | Implemented | Windows 10/11 原生 AppContainer + Low MIC 沙箱、SQLite FTS5 记忆收口（移除手写 BM25）、移除空壳 ExtensionHost、终端共享抽象、Web Diff 切至 Shadow Git、Subagent `ToolProfile` 真实裁剪、纯参数化 `SKILL.md` 与外环 CI 门禁 |
| RFC-0007 | [0007-v2-5-single-source-storage-and-lpac.md](0007-v2-5-single-source-storage-and-lpac.md) | `v2.5.0` | Implemented | AppContainer 进阶（LPAC + `HANDLE_LIST` + 安全工具链只读策略 + Error 203 修复）、零 `fs2` 标准库文件锁、`toml 1.0`、首次启动自动 `init` 引导、`AutoMemory` 单源 `state.db`、JSONL 只读导入/`session export`、Shadow Git 主导 `/undo` 与 `eval/ablation.py` 三态防误报守卫 |
| RFC-0008 | [0008-v2-6-deferred-tools-and-core-sqlite.md](0008-v2-6-deferred-tools-and-core-sqlite.md) | `v2.6.0` | Implemented | Deferred Tool Loading (`tool.search` 按需展开 Schema)、`session list --limit/--all` + `session prune` + `exec --ephemeral`、取消 `extensions` 门控使 `PromptPipeline` 恒常启用、`sqlite` 必选核心后端（JSONL 仅只读读取 + 导出）、ReadOnly 跳过快照与零轮询后台 Shell |
| RFC-0009 | [0009-v3-0-flagship-ux-and-governance.md](0009-v3-0-flagship-ux-and-governance.md) | `v3.0.0` | Implemented | Auto Mode 安全分类器、PreToolUse `Defer` + 教学式报错、统一 `tool.search` 退役重复 MCP 检索、取消 `memory`/`hooks`/`file-undo` 门控、供应链 SHA-256 锁定 + `ScanMcpInjection`、跨会话进度协议、`AutoMemory` 精简与 Web/Desktop 旗舰 UX 升级 |
| RFC-0010 | [0010-internal-structural-debt-reduction.md](0010-internal-structural-debt-reduction.md) | `v3.1.0` | Implemented | 内部结构减负：SSE 同步订阅竞态根治、历史 JSONL 五合一收口为单一纯只读 `legacy_jsonl.rs`、拆分 `runtime/rt.rs` 与 `sqlite/mod.rs` 超千行大文件、消除生产动态 `.unwrap()`/`.expect()` |
