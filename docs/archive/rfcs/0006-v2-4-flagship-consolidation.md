# RFC-0006: v2.4 Flagship Consolidation, SQLite FTS5 Memory & Win10/11 Native AppContainer Sandbox

- **状态**: Implemented
- **目标版本**: `v2.4.0`
- **日期**: 2026-12-19
- **前置 RFC**: [RFC-0005](0005-v2-3-harness-excellence.md)

---

## 1. 背景与目标

经过 RFC-0001 至 RFC-0005 的演进，`minicoding-rs` 已具备 7+1 物理 Crate 单向 DAG、纯 Rust Shell AST、Per-Session Actor、SQLite WAL 单事务 Outbox、Shadow Git 检查点与 97 项自动化架构安全不变量。但在全量深度审计后，项目仍存在 7 类影响“旗舰开源项目”口碑与长期可维护性的“半迁移”双轨与平台短板：

1. **Windows 10/11 强隔离缺口（无 Docker/WSL）**：当前 `WindowsJobDriver` 仅停留在 Tier 3（Job Object + 令牌降权 + `ReadOnly` Low MIC），且全量 `DisableAllPrivileges` 会连带剥离 `SeChangeNotifyPrivilege` 导致正常命令/测试异常；`WorkspaceWrite` 尚无 AppContainer 文件与网络硬隔离。
2. **双记忆检索并存**：`sqlite/mod.rs` 的 `memory_fts` 虚拟表零生产调用，线上仍使用手写内存 BM25（`memory/vector.rs`）。
3. **空壳扩展宿主**：`minicoding-core/src/extension/` 中 `ExtensionHost` / `BundledExtensionHost` / `BundleRegistrar` / `ExtensionManifest` 在生产环境零外部加载，仅用于包裹 9 个内置 `PromptContributor`。
4. **终端双前端共享不足**：保留 CLI REPL 与 TUI 两套前端，但输入历史持久化、权限选项标签与风险摘要、状态/Token 渲染仍存在重复实现。
5. **双文件撤销与 Diff 源**：Web `GET /sessions/{id}/workspace/diff` 仍只读纯内存 `FileChangeJournal`（重启即失、无法看见 `shell.run` 变更），而 `ShadowGitCheckpointStore` 已具备持久化全工作区快照能力。
6. **子 Agent 工具裁剪占位**：`ToolGroup` 仅挂在 `SubagentSpec` 未执行真实裁剪，与已全链路接通的 `ToolProfile` 重叠。
7. **声明式配方双格式**：`.minicoding/recipes/*.toml` 与参数化 `SKILL.md` 并存，增加用户心智负担；同时缺少 CI 级外环评估门禁与剩余超大文件拆分。

### 明确不改动的边界（Non-Goals）

- 保持默认 `ToolProfile::Full` 不变，`ui.ask` 继续保留在 `ToolProfile::Full` 按需启用。
- 保留 CLI REPL 与 TUI 两套终端前端，仅抽取共享抽象消除重复维护。
- 保留 Tauri 2.x 桌面壳（`minicoding-desktop`）一等公民维护。

---

## 2. 八大工程 Track 设计

### Track 1: Windows 10/11 原生阶梯强隔离（无 Docker / 无 WSL）

- **Tier 3 修复（即时）**：令牌特权剥离改为枚举禁用除 `SeChangeNotifyPrivilege` 外的全部特权（对齐 Win32 `CreateRestrictedToken(DISABLE_MAX_PRIVILEGE)` 规范），保留 NTFS 目录遍历语义；测试通过内核 `GetTokenInformation(TokenIntegrityLevel)` 直接校验 `S-1-16-4096` 与写阻断。
- **Tier 2 实现（Win10/11 标准用户通用 AppContainer）**：
  - 在 `SandboxDriver` trait 增加可选的 `spawn_std(&self, policy, cmd) -> Option<Result<Child, SandboxError>>` 扩展点（Linux/macOS 默认 `None` 零改动）；
  - 为 `WindowsJobDriver` 实现 AppContainer 执行引擎：按 `workdir` 哈希创建/复用 `CreateAppContainerProfile` SID，仅在缺失时向 `workdir` 授予读写 ACE、向探测到的工具链目录授予只读 ACE，通过 `STARTUPINFOEXW` (`PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`，零网络 Capability = 内核级断网) 以 `CREATE_SUSPENDED` 启动子进程并绑定现有 Job Object；
  - 当 AppContainer 激活时 `is_hardened()` 可真实报告增强状态；不可用时 fail-safe 回退 Tier 3 并由 `doctor --security` 如实报告。
- **Tier 1 探测**：保留 `LoadLibraryExW(LOAD_LIBRARY_SEARCH_SYSTEM32)` 对 `processmodel.dll!CreateProcessInSandbox`（Win11 MXC）的零版本硬编码探测。

### Track 2: 记忆检索统一收口至 SQLite FTS5，删除手写 BM25

- 删除 `crates/minicoding-store/src/memory/vector.rs`（手写 BM25）。
- 升级 `SqliteStore`：新增 `memory_docs` 原文表与 CJK 逐字预分词索引函数 `space_cjk_for_fts`，使 `memory_fts` 原生支持中英文混合 `bm25()` 检索且返回无损原文。
- `MemoryRetrieval` 改以 `SqliteStore`（`state.db` 或内存 SQLite FTS5）为唯一检索引擎；`StorageBundle` 暴露 `sqlite_store()`，由 SDK/Server 注入 `AutoMemoryContributor`，彻底消除双索引与死表。

### Track 3: 保留内置 `PromptContributor`，移除空壳 ExtensionHost 体系

- 将 9 个内置 `PromptContributor` 从 `core/src/extension/sdk/contributors/` 迁入 `core/src/prompt/contributors/`，提供 `minicoding_core::prompt::builtin_contributors(&identity)` 单一入口。
- 删除 `ExtensionHost`、`BundledExtensionHost`、`NoopExtensionHost`、`BundleRegistrar`、`ExtensionManifest`、`Extension`、`Registrar` 等零生产调用的空壳抽象及 `RuntimeBuilder::extension_host`，扩展能力聚焦于 **MCP + Hooks + 参数化 `SKILL.md`**。

### Track 4: CLI REPL 与 TUI 终端共享抽象收口

- 保留两套终端前端，抽取共享模块统一：
  - 权限选项标签与风险级别/Diff 预览格式化；
  - 会话状态与 Token 计量格式化；
  - 有界 0600 输入历史文件读写。

### Track 5: Web `/workspace/diff` 切换至 Shadow Git，缩薄 `FileChangeJournal`

- 为 `CheckpointStore` trait 与 `ShadowGitCheckpointStore` 增加 `diff_session(session_id, workdir)`，通过 Shadow Git `diff-tree` / `diff` 返回当前会话的完整文件改动列表（同时覆盖 `fs.*` 与 `shell.run` 改动，跨重启持久，敏感文件经 C-04 脱敏）。
- `Runtime::workspace_diff()` 优先读取 Shadow Git 检查点 Diff（空时回退 `FileChangeJournal`），Web `GET /sessions/{id}/workspace/diff` 切换走单一出口；进一步缩薄纯内存 `FileChangeJournal` 冗余实现。

### Track 6: 子 Agent 工具裁剪统一至 `ToolProfile`，删除占位 `ToolGroup`

- 经对比，`ToolProfile`（`Minimal` / `Standard` / `Full`）已贯通 `ToolRegistry`、`ContextManager`、`Runtime` 与 `Review Sensor`，而 `ToolGroup` 为未消费占位枚举。
- 将 `SubagentSpec` 统一为 `tool_profile: ToolProfile` + `read_only: bool`，在 `InProcessSubagentRunner` 中真实按 `spec.tool_profile` 与 `spec.read_only`（`Explore`/`Plan` 物理不注册任何写/命令工具）裁剪子 `ToolRegistry`，并删除死枚举 `ToolGroup`。

### Track 7: 配方全面收口至参数化 `SKILL.md`

- 移除 legacy `.minicoding/recipes/*.toml` 加载器（`load_recipes_from_dir`），`minicoding recipe list|run` 统一由参数化 `SKILL.md`（`DiskSkillStore` + `minicoding_core::skill::render_template`）驱动。
- `ui.ask` 保持位于 `ToolProfile::Full` 按需启用。

### Track 8: 外环 Harness CI 门禁与大文件瘦身

- 拆分剩余超长文件（`runtime/rt.rs` / `tui/app.rs` 等）的测试与辅助模块，持续压低 `god_files_gt_1000_loc`。
- 在 `.github/workflows/ci.yml` 增加架构不变量门禁（`pytest eval/test_arch_invariants.py`）与 8 任务 Mock 评估冒烟作业，同时完善真实 LLM 公开基线采集流程。
- 在 `eval/arch_metrics.py` 新增 RFC-0006 自动化不变量并刷新 `eval/arch_metrics_report.json`。

---

## 3. 验收标准

1. `cargo fmt --all -- --check` 0 差异；
2. `cargo clippy --workspace --exclude minicoding-desktop --all-targets --all-features -- -D warnings` 0 错 0 告警；
3. `cargo check -p minicoding-app --no-default-features` 与 `--features serve` 均 0 告警；
4. `cargo test -p minicoding-sandbox --lib`（含 Windows Low MIC 内核检验与写阻断测试、AppContainer 测试）全绿；
5. `cargo test --workspace --exclude minicoding-desktop --all-features` 与 `cargo test -p minicoding-desktop --lib` 全绿；
6. `pnpm --dir crates/minicoding-web run lint/typecheck/test/build` 全绿；
7. `python -m pytest -v eval/test_arch_invariants.py` 100% 通过，`ai_diary_comment_lines == 0`。
