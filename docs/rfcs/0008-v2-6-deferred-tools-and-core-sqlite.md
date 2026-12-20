# RFC-0008: v2.6 Deferred Tool Loading, Session Hygiene, Mandatory SQLite Core & Always-On PromptPipeline

- **状态**: Implemented
- **目标版本**: `v2.6.0`
- **日期**: 2026-12-20
- **前置 RFC**: [RFC-0007](0007-v2-5-single-source-storage-and-lpac.md)

---

## 1. 背景与目标

基于 `agnes-3.0-flash` 真实 8 任务消融数据（`v2-standard` 8/8 100% vs `v2-full` 7/8 87.5%，且全量工具首轮输入达 13.8K tokens）与真实终端日志诊断，本提案聚焦 5 项高 ROI 工程演进：

1. **Deferred Tool Loading（按需展开工具 Schema）**：
   - 保持默认 `ToolProfile::Full` 不变，但引入 `[tools] deferred_tools = true`（默认开启）与内置只读工具 `tool.search`；
   - 首轮仅向 LLM 下发核心高频工具（`Standard` 集 + `tool.search`），将低频扩展与外部工具（`web.*`、`lsp.*`、`shell.background/output/kill`、`memory.write`、`ui.ask`、`mcp__*`）压缩为 `ToolSummary` 中的单行名称目录（~40 tokens）；
   - LLM 调用 `tool.search` 后即刻返回完整 JSON Schema 并将其展开注入后续请求，同时 `ToolRegistry::dispatch` 始终可直接派发，兼顾首轮低 Token / 零工具分心与全量能力按需可达；采用共享 `Arc<RwLock<BTreeMap<String, ToolSchema>>>` + `Arc<RwLock<BTreeSet<String>>>`，零 `Arc` 引用环。
2. **会话列表体验与临时会话卫生**：
   - `minicoding session list` 默认展示最近 20 条（`--limit 20` / `--all` 查看全部）；
   - 新增 `minicoding session prune --days <N> [--dry-run]` 原子清理 SQLite 过期历史会话；
   - `minicoding exec --ephemeral` 与只读 `minicoding review` 使用内存 SQLite（`StorageBundle::in_memory_sqlite()`）且跳过常驻 `ConfigWatcher`，杜绝短命脚本污染 `~/.minicoding/state.db`。
3. **取消空壳 `extensions` feature 门控，`PromptPipeline` 恒常启用**：
   - 移除 `minicoding-app/Cargo.toml`、`sdk/provider_setup.rs`、`cli/commands/doctor.rs` 中残余的 `extensions` feature 分支，`PromptPipeline` 成为无条件常驻能力。
4. **`sqlite` 正式成为必选核心后端，JSONL 收口为纯只读读取器 + 导出器**：
   - `minicoding-store/Cargo.toml` 将 `rusqlite` 设为非可选必选依赖（保留 `sqlite = []` 空兼容 feature 防外部构建脚本中断），清理全仓 `#[cfg(feature = "sqlite")]` / `#[cfg(not(feature = "sqlite"))]` 双轨条件编译；
   - `StorageBundle::open_default` 恒常打开 SQLite WAL，`StorageBundle::open_legacy_jsonl_readonly()` 返回零写方法的只读 `LegacyJsonlReader` 专供历史列表合并、迁移导入与 `session export`。
5. **实测发现的运行时性能与行为修复**：
   - `exec` 与 `review` 显式注入 `NonInteractivePrompter`，彻底杜绝 TTY 下挂起等待人工确认；
   - `ShadowGitCheckpointStore` 增加 `:(exclude,glob)**/node_modules` 等递归排除，且 `Runtime` 在 `SandboxPolicy::ReadOnly` 下跳过轮前快照捕获；
   - `catalog.rs` 对未知模型去重单次告警；
   - `shell/background.rs` 将 `100ms` `try_wait` 轮询升级为零轮询 `tokio::select!` (`child.wait()` + `oneshot` 终止通道)。
