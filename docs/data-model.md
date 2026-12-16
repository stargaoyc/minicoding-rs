# 数据模型与存储设计

`minicoding-rs` 采用单根目录集中存储（默认 `~/.minicoding/`，可通过 `MINICODING_HOME` 覆盖），支持 **SQLite WAL（推荐）** 与 **JSONL（兼容默认）** 双后端，并提供一次性幂等迁移命令。

---

## 1. 目录布局

```text
$MINICODING_HOME/                    # 默认 ~/.minicoding/（Unix 0700）
├── config.toml                      # 用户配置（0600，凭证据 env:VAR 或 OS keyring）
├── .last-known-good.toml            # 最近一次合法配置快照（已剥离明文 api_key）
├── models.json                      # 可选：自定义模型窗口与定价覆盖表
├── policy.toml                      # 用户级 AllowAlways / DenyAlways 规则（workdir 作用域 + 30 天 TTL，0600）
├── audit.log                        # 权限与安全决策 JSONL 审计日志（0600，追加写）
├── state.db                         # SQLite WAL 主存储（sessions / messages / events / FTS5 / checkpoints）
├── sessions/                        # JSONL 后端会话文件（<id>.jsonl / <id>.events.jsonl / index.json）
├── checkpoints/<session_hash>/      # 独立 Shadow Git 裸仓库（不触碰用户 .git）
├── memory/                          # long_term.md / auto.md / sessions/
├── skills/                          # 用户级 SKILL.md 技能包
├── recipes/                         # 用户级 TOML 工作流配方
├── mcp.json / mcp_choices.toml      # MCP 配置与项目级 server 审批指纹记录（0600）
├── tmp/<session>/<call_id>.log      # 大工具输出溢出日志（0600，仅 spill.read 可按会话读取）
└── backups/                         # `minicoding backup create` 归档包
```

项目工作区内的配置文件位于 `<workdir>/.minicoding/`（受 L0/C-23 保护，Agent 不可静默篡改）：
- `.minicoding/permissions.toml`：项目级声明式白/黑名单规则；
- `.minicoding/mcp.json`：项目级 MCP server 声明（按命令指纹首次批准）；
- `.minicoding/recipes/*.toml`：项目级工作流配方；
- `.minicoding/hooks.json`：项目级生命周期 Hook 配置；
- `.minicoding/worktree-setup.{sh,ps1}`：受控 Worktree 初始化脚本（需显式开启 `tools.allow_worktree_setup_hook = true`）。

---

## 2. SQLite WAL 后端与原子 Outbox（推荐）

`minicoding init` 默认写入 `[storage] backend = "sqlite"`，底层位于 `crates/minicoding-store/src/sqlite/`：

- **并发模式**：`PRAGMA journal_mode = WAL;`、`PRAGMA synchronous = NORMAL;`、`busy_timeout = 5000`。
- **核心表结构**：
  - `sessions`：会话元数据，含 `parent_id` 支持 Session Tree（fork / 分支回溯）；
  - `messages`：按自增序号有序存储序列化 `Message` JSON；
  - `events`：单调递增 `seq` 的会话事件流，支持 SSE 断线游标恢复与快照重建；
  - `messages_fts`（FTS5）：全文检索虚拟表，支持跨会话历史检索。
- **原子 Outbox（`AtomicSessionOutbox`）**：`Runtime::persist_message_and_event` 在单个 SQLite 事务内原子写入 `messages` 与对应 `MessageAppended` 事件，**严格在事务提交成功后**才调用 `EventBus::emit`，消除崩溃撕裂与序号错位。

---

## 3. JSONL 后端与无损迁移

- 为保证既有测试与旧工作区兼容，`StorageBackend::default()` 保持 `Jsonl`。
- 每份会话文件首行为版本头 `{"_header":{"format_version":1,"app":"minicoding","app_version":"..."}}`，后续每行为裸 `Message` JSON；高于支持版本的 `format_version` 会显式报 `FormatUnsupported`，单行损坏跳过并告警。
- 执行 `minicoding migrate-storage` 可将历史 `sessions/*.jsonl` 与事件流幂等迁入 `state.db`，已存在的会话自动跳过不重复导入。

---

## 4. Shadow Git 检查点存储

- 每次 turn 写入工作区前，`ShadowGitCheckpointStore` 使用 `GIT_DIR=~/.minicoding/checkpoints/<session_hash>` 与 `GIT_WORK_TREE=<workdir>` 创建独立树快照并写入索引元数据，**零修改用户 `.git` 目录**。
- 回溯时校验当前分支与记录快照，精准恢复历史树并清理检查点之后产生的新增未跟踪文件；同时保留回溯前快照栈以支持 `/redo-rewind`。

---

## 5. 记忆、技能与模型覆盖表

- **项目指令层**：按全局 `~/.minicoding/AGENTS.md` → 仓库祖先目录 → 当前目录分层加载（自动兼容 `AGENTS.override.md`、`CLAUDE.md`、`.cursorrules`、`.clinerules`）。
- **记忆隔离**：手写 `long_term.md` 与自动学习 `auto.md` 物理分文件；`auto.md` 支持 BM25 按需检索注入，且写入含祈使/规则模式时触发 `C-27` 受限审批。
- **模型覆盖表（`~/.minicoding/models.json`）**：JSON 映射 `model_name -> ModelSpec`（`context_window`、`max_output`、`supports_vision` 与每百万 token 定价），优先级高于内置目录，低于 `MINICODING_CONTEXT_WINDOW` 环境变量。
