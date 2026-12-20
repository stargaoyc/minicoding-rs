# RFC-0009: v3.0 Flagship Consolidation, Auto-Mode Safety Classifier, Supply-Chain Governance, Progress Protocol & Modern Web/Desktop UX

- **状态**: Implemented (Wave 1 + Wave 2 + Wave 3)
- **目标版本**: `v3.0.0`
- **日期**: 2026-12-20
- **前置 RFC**: [RFC-0008](0008-v2-6-deferred-tools-and-core-sqlite.md)

---

## 1. 目标与范围

本提案面向 `v3.0.0` 旗舰开源版本，覆盖 9 项架构收敛、安全治理与终端/Web/Desktop 用户体验升级：

1. **Auto Mode 安全分类器（`PermissionMode::Auto`）**：
   - 借助纯 Rust Shell AST 与策略边界构建确定性安全分类器：工作区内非受保护文件编辑（`fs.write`/`fs.edit`/`fs.multiedit`/`git.apply`）与确定性本地构建/测试/检查命令（`cargo check/test/clippy/fmt/build`、`pytest`、`ruff`、`pnpm/npm test|lint|typecheck|build`、`go test/vet`、`git status/diff/log/add`）自动 `Allow`；
   - `fs.delete`、受保护执行配置（Host-Side Handoff）、网络/子代理派生、未知/复合命令全部 fail-safe 回退 `Ask` 交由人工审批。
2. **PreToolUse `HookDecision::Defer` 与结构化“教学式报错”**：
   - 新增 `HookDecision::Defer`，允许 `PreToolUse` Hook 在策略或 Auto Mode 放行前强制挂起转入人工确认（`Ask`）；
   - 为 `shell.run` 权限拒绝、`tool.search` 未命中（返回最接近的 3 个延迟工具名）与 `fs.edit` 文本未匹配（提示 `fs.read(with_hashes=true)` Hashline 编辑）提供结构化纠偏指引。
3. **统一 MCP 延迟工具发现至单一 `tool.search`**：
   - 退役独立的 `McpSearchToolsTool` / `McpCallTool` 及重复 BM25 索引（`mcp/client/deferred.rs`、`mcp/server/tool_search.rs`），所有 MCP 工具统一注册进 `ToolRegistry`，由 `tool.search` 按需展开。
4. **移除空壳 Cargo features 与废弃兼容句柄**：
   - 取消 `minicoding-app` 中不控外部依赖的 `memory` / `hooks` / `file-undo` 门控，使其恒常启用；
   - 清理 `TUI App::cancel_token` / `set_cancel_token` 废弃字段，以及自定义网关 `[provider] supports_vision: Option<bool>` 显式视觉覆盖开关。
5. **供应链安全治理（Supply-Chain Policy）**：
   - `McpServerConfig` 支持可选 `sha256` 二进制完整性校验与 `version` 锁定，启动 stdio MCP server 前校验可执行文件哈希；
   - 内置 `PostToolUse` 预设 Hook：`ScanMcpInjection`（扫描 `mcp__*` 工具输出中的间接提示注入模式并标记告警）。
6. **跨会话工作进度协议（Long-Running Progress Artifact）**：
   - 引入持久化会话进度工件（`.minicoding/progress.md` / `progress.update` 工具 + `ProgressContributor`），在长任务压缩与跨重启恢复后自动保留目标、已完成项与下一步。
7. **存储与记忆深度减负**：
   - 精简 `AutoMemory` 旧文件写回退与测试用 `query_slot`，测试统一迁至内存 `SqliteStore` 与 `PromptContext::with_user_query`；
   - 收口历史 JSONL 多文件写入栈为单一紧凑只读迁移读取器 + 导出器；
   - 拆分 `runtime/rt.rs`、`sqlite/mod.rs` 等超长文件，压降非测试 `.unwrap()`/`.expect()` 与 Emoji 噪声。
8. **Web SPA 与 Tauri Desktop 旗舰级 UX 升级**：
   - 对标 Claude Code Desktop / Cursor / OpenCode Web：新增 `Cmd/Ctrl+K` 命令面板（快速新建会话/切权限模式/压缩/回溯/主题/设置）、左侧会话搜索过滤与一键删除、右侧可停靠可切换的**文件树 + Shadow Git 实时红绿 Diff 侧栏**（替代藏在折叠区里的小弹窗）、`PermissionMode::Auto`（智能自动）前端一等接入、输入框 `@file` 模糊补全与快捷提示词卡片、以及桌面端原生窗口标题栏/文件拖拽与侧栏体验优化。

---

## 2. 实施波次

| Wave | 范围 | 状态 |
| :---: | :--- | :---: |
| **Wave 1** | Auto Mode 安全分类器、`HookDecision::Defer` + 教学式报错、MCP 统一收口至 `tool.search`（退役 `McpSearchToolsTool`/`McpCallTool`）、取消 `memory`/`hooks`/`file-undo` 空壳门控、清理 TUI `cancel_token` & `sdk/store.rs`、`[provider] supports_vision` 显式开关 | **Implemented** |
| **Wave 2** | MCP 二进制 SHA-256/版本锁定 + `PostToolUse` `ScanMcpInjection` 间接注入扫描 Hook、跨会话工作进度协议（`ProgressContributor` + `progress.update`）、`AutoMemory` 单源精简（移除旧文件写回退与 `query_slot`）与只读无副作用 JSONL 打开 | **Implemented** |
| **Wave 3** | Web SPA & Tauri Desktop 旗舰级 UX 升级（`Cmd/Ctrl+K` 命令面板、全局非阻塞 `Toaster`、会话搜索/删除、Auto Mode UI、权限弹窗 `Y/A/N/Esc` 键盘流审批、代码块语言标签+一键复制、空态快捷提示词卡片、Tauri 原生目录切换/改动角标/细粒度加载屏与托盘日志入口） | **Implemented** |
