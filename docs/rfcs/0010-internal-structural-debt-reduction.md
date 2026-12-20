# RFC-0010: Internal Structural Debt Reduction (Single Read-Only Legacy JSONL, God-File Decomposition & Zero-Panic Hygiene)

- **状态**: Implemented (Wave 0 + Wave 1 + Wave 2 + Wave 3)
- **目标版本**: `v3.1.0`
- **日期**: 2026-12-20
- **前置 RFC**: [RFC-0009](0009-v3-0-flagship-ux-and-governance.md)

---

## 1. 背景与目标

在 RFC-0009 完成 v3.0 旗舰能力与 Web/Desktop UX 升级后，仓库内部仍残留三类结构性工程债务：

1. **历史 JSONL 写路径冗余（~3,000 LOC）**：SQLite WAL + FTS5 已是唯一必选主写后端，但 `minicoding-store` 仍维护 5 个完整的 JSONL 写入/索引文件（`jsonl.rs`、`jsonl_tests.rs`、`event_store.rs`、`snapshot_store.rs`、`index.rs`）与写入契约测试；
2. **超千行 God Files 集中度偏高**：`crates/minicoding-core/src/runtime/rt.rs`（1,689 LOC）与 `crates/minicoding-store/src/sqlite/mod.rs`（~1,470 LOC）承载了过多职责，影响代码导航与局部增量编译；
3. **非测试 `.unwrap()`/`.expect()` 残留（33 处）与 SSE 同步订阅竞态**：生产代码中仍残留 33 处 `.unwrap()`/`.expect()` 调用；同时 `sse.rs` 在 `tokio::spawn` 内部延迟订阅广播通道存在快速请求丢首包竞态。

本提案以纯内部结构收敛为目标，不破坏对外 CLI/HTTP/SDK/Web 契约：

- **Wave 0**：修复 `minicoding-desktop` 测试初始化缺失字段、`server/sse.rs` 同步提前订阅实时广播通道与 `tests/e2e.rs` 先建连后发消息 + `MINICODING_HOME` 隔离。
- **Wave 1**：将 `jsonl.rs`、`jsonl_tests.rs`、`event_store.rs`、`snapshot_store.rs`、`index.rs` 五个文件及 JSONL 写契约测试收口为单一纯只读模块 `crates/minicoding-store/src/legacy_jsonl.rs`（~260 LOC，零写路径、零目录创建副作用，完整保留 `migrate_jsonl_to_sqlite`、历史列表/回退与 `export.rs` 导出能力）。
- **Wave 2**：按职责拆分 `crates/minicoding-core/src/runtime/rt.rs`（拆出 `rt_checkpoint.rs` 与 `rt_stream.rs`）和 `crates/minicoding-store/src/sqlite/mod.rs`（拆出 `sqlite/memory.rs` 与 `sqlite/traits.rs`），将两处核心大文件均压降至 `<900 LOC`。
- **Wave 3**：全面审计并消除全仓非测试代码中的 `.unwrap()`/`.expect()` 调用，同步更新 `eval/arch_metrics.py` 不变量 **#104** 与 `eval/arch_metrics_report.json`。

---

## 2. 实施波次

| Wave | 范围 | 状态 |
| :---: | :--- | :---: |
| **Wave 0** | `minicoding-desktop` 编译修复、`server/sse.rs` 同步订阅防丢首包、`tests/e2e.rs` 确定性时序与隔离 | **Implemented** |
| **Wave 1** | 历史 JSONL 五合一收口为单一纯只读 `legacy_jsonl.rs`（退役 JSONL 写路径，净减 ~2,500+ LOC） | **Implemented** |
| **Wave 2** | 拆分 `runtime/rt.rs`（`rt_checkpoint.rs`/`rt_stream.rs`/`rt_turn.rs`，642 LOC）与 `sqlite/mod.rs`（`sqlite/memory.rs`/`sqlite/traits.rs`，663 LOC） | **Implemented** |
| **Wave 3** | 清除生产代码动态 `.unwrap()`/`.expect()`（全仓仅余 9 处编译期常量 `LazyLock<Regex>` 静态正则），固化不变量 #104 并全仓门禁终验 | **Implemented** |
