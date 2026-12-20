# RFC-0007: v2.5 LPAC Hardening, Native File Locking, Single-Source AutoMemory & Storage Consolidation

- **状态**: Implemented (Wave 1 + Wave 2)
- **目标版本**: `v2.5.0`
- **日期**: 2026-12-20
- **前置 RFC**: [RFC-0006](0006-v2-4-flagship-consolidation.md)

---

## 1. 背景与目标

在 RFC-0006 完成 SQLite FTS5 记忆检索、Win10/11 原生 AppContainer 与空壳扩展清理后，本提案进一步消除残余双轨架构、陈旧依赖与新用户首次上手摩擦：

1. **Win10/11 AppContainer 进阶（LPAC + 安全工具链策略）**：借鉴 Chromium / Codex，在 `windows_appcontainer.rs` 补齐 `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` 句柄白名单、可选 **LPAC** (`PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY`，`MINICODING_WINDOWS_LPAC=1`) 与不含凭证的安全工具链只读 ACE 目录探测（`.cargo/{bin,registry,git}`、`.rustup/toolchains`），避免授权 `.cargo` 根目录或 `%USERPROFILE%`。
2. **零 `fs2` 依赖与 `toml 1.x`**：用 Rust 1.89+ 标准库 `std::fs::File::try_lock` / `unlock` 彻底替代长期停更的 `fs2 0.4`；升级 `toml` 至 `1.0`（支持 TOML 1.1）。
3. **Time-to-First-Success 首次交互零摩擦**：交互式首次启动若未检测到 `config.toml` 与任何 API Key 环境变量，自动引导进入 30 秒 `minicoding init` 向导，并在构建错误中附带可执行指引。
4. **`AutoMemory` 单一真相源（`state.db::auto_memories` + `auto.md` 只读导出视图）**：将 `AutoMemory` 条目主存储直接落入 `state.db` 的 `auto_memories` 表（首次自动导入历史 `auto.index.json`），`auto.md` 降级为只读人类可读导出视图，彻底消除 `auto.md` + `auto.index.json` 双源。
5. **JSONL 降级为纯只读迁移导入器 + 导出器**：逐步移除 JSONL 生产写路径，收口为单一 SQLite WAL 持久化引擎。
6. **纯内存 `FileChangeJournal` 全面由 `ShadowGitCheckpointStore` 取代**：在全端 `undo_workspace` 与 `workspace_diff` 均走 Shadow Git 的前提下，缩薄并退役 1,200+ 行纯内存 `FileChangeJournal` 实现。
7. **外环评测公开可信度**：完善真实 LLM `baseline` vs `v2-full` 公开消融报告发布规范与自检，严禁 Mock 数据冒充真实基线。

---

## 2. 实施波次

| Wave | 覆盖范围 | 状态 |
| :---: | :--- | :---: |
| **Wave 1** | Track 1 (AppContainer Error 203 修复 + `HANDLE_LIST` + LPAC + 安全工具链只读 ACE)、Track 2 (移除 `fs2` 改 `std::fs::File` 原生锁 + `toml 1.0`)、Track 3 (首次启动自动 `init` 引导)、Track 4 (`AutoMemory` 主存储迁入 `state.db::auto_memories` + `auto.md` 只读导出视图) | **Implemented** |
| **Wave 2** | Track 5 (JSONL 降级为只读迁移导入 + `minicoding session export` 导出，SQLite WAL 为唯一主写后端)、Track 6 (`ShadowGitCheckpointStore` 成为生产唯一主 `/undo` 与 `/workspace/diff` 引擎，纯内存 `FileChangeJournal` 退位为兜底)、Track 7 (`eval/ablation.py` 三态模式标注与已发布真实基线防覆盖守卫) | **Implemented** |
