# 数据模型与存储设计

`minicoding-rs` 采用单根目录集中存储（默认 `~/.minicoding/`，可通过 `MINICODING_HOME` 覆盖），以 **SQLite WAL（`state.db`）** 作为必选单一主存储，历史 JSONL 文件仅保留只读迁移与导出兼容。

---

## 1. 目录布局

```text
$MINICODING_HOME/                    # 默认 ~/.minicoding/（Unix 0700）
├── config.toml                      # 用户配置（0600，凭证经 env:VAR 或 OS keyring）
├── .last-known-good.toml            # 最近合法配置快照（已剥离明文 api_key）
├── models.json                      # 可选：自定义模型窗口与定价覆盖表
├── policy.toml                      # 用户级 AllowAlways / DenyAlways 规则（workdir 作用域 + 30 天 TTL，0600）
├── audit.log                        # 权限与安全决策 JSONL 审计日志（0600，追加写）
├── state.db                         # SQLite WAL 主存储（sessions / messages / events / snapshots / session_tasks / auto_memories / FTS5）
├── sessions/                        # 历史只读 JSONL 目录（仅显式执行 session migrate 时读取，不主动创建）
├── checkpoints/                     # 独立 Shadow Git 裸仓库（<workdir_hash>/）与会话索引（sessions/<id>.json）
├── memory/                          # 历史遗留目录（旧 long_term.md / auto.index.json 首次空表自动迁入 state.db，不再写 auto.md）
├── skills/                          # 用户级 SKILL.md 技能包
├── mcp.json / mcp_choices.toml      # MCP 配置与项目级 server 审批指纹记录（0600）
└── tmp/<session>/<call_id>.log      # 大工具输出溢出日志（0600，仅 spill.read 可按会话读取）
```

项目工作区内的配置文件位于 `<workdir>/.minicoding/` 与 `<workdir>/.agents/`（均受 L0/C-23 写保护，Agent 不可静默修改）：
- `.minicoding/permissions.toml`：项目级声明式白/黑名单规则；
- `.minicoding/rules/*.md` 与 `.agents/rules/*.md`：路径作用域规则（YAML Frontmatter 支持 `paths:` / `globs:` / `priority:`）；
- `.minicoding/handoff/*.md`：CLI `/handoff` 生成的会话交接文档；
- `.minicoding/team/<key>.json`：子 Agent 轻量协作共享状态（64 KiB 上限、0600 原子写盘、C-04 脱敏、拒符号链接）；
- `.minicoding/mcp.json`：项目级 MCP server 声明（支持可选 `sha256` 二进制锁定与首次审批）；
- `.minicoding/skills/*/SKILL.md`：项目级声明式技能；
- `.minicoding/worktree-setup.{sh,ps1,cmd}`：受控 Worktree 初始化脚本（需显式开启 `tools.allow_worktree_setup_hook = true`）。

---

## 2. SQLite WAL 主存储与原子 Outbox

底层实现位于 `crates/minicoding-store/src/sqlite/`（`StorageBackend::default()` 为 `Sqlite`）：

- **并发模型**：`PRAGMA journal_mode = WAL;`、`PRAGMA synchronous = NORMAL;`、`busy_timeout = 5000`，采用单写连接 + 只读连接池（`PRAGMA query_only = ON`）分离读写竞争。
- **核心表结构**：
  - `sessions`：会话元数据、标题锁定标记与计数，支持 `delete_session_returning_deleted_sync` O(1) 主键原子删除；
  - `messages`：有序消息体，携带 `parent_id`（Session Tree 分支）与 `checkpoint_tree_sha`；
  - `events` / `snapshots`：单调递增 `seq` 的持久化事件流与快照（含 `permission_mode` 与 `compacted_through_message_id`），用于 SSE 断线持久化恢复与跨重启还原；
  - `session_tasks`：按会话持久化的结构化任务列表（唯一任务真相源，供 `ProgressContributor` 实时注入、Web/ACP 任务面板恢复，并支持 `minicoding session export <id> --format tasks` 按需导出 Markdown，不自动写盘污染工作区）；
  - `auto_memories` / `memory_docs` / `memory_fts`（FTS5）：自动记忆单一真相源与带语料 SHA-256 指纹缓存的 BM25 全文检索索引。
- **原子 Outbox（`AtomicSessionOutbox`）**：单 SQLite 事务内原子写入 `messages`、`sessions` 计数与 `events`，仅在 `commit()` 成功后更新内存上下文并发射 `EventBus::emit`。
- **无痕模式（`exec --ephemeral`）**：使用 `StorageBundle::in_memory()` 内存 SQLite 且跳过 Shadow Git 写入，对磁盘零落盘。

---

## 3. 历史 JSONL 只读兼容与导出

- `crates/minicoding-store/src/legacy_jsonl.rs` 仅提供严格有界的同步只读迁移读取器（绝不创建 `sessions/` 目录、不参与热路径会话读取/列表）。
- 运行 `minicoding session migrate` 可将旧 `sessions/*.jsonl`、事件流、快照与 `audit.log` 幂等导入 `state.db`；运行 `minicoding session export <id> --format jsonl|markdown` 可将任意会话导出为便携文件。

---

## 4. Shadow Git 检查点存储

- 每次 turn 首次执行写变更工具前（纯问答、只读回合与 `ReadOnly` 沙箱自动跳过），`ShadowGitCheckpointStore` 通过 `GIT_DIR=~/.minicoding/checkpoints/<workdir_hash>` 与 `GIT_WORK_TREE=<workdir>` 创建独立树快照（递归排除 `**/node_modules`、`target` 等构建目录），会话历史索引保存于 `~/.minicoding/checkpoints/sessions/<session_id>.json`，不修改用户 `.git`。
- `/undo`、`/rewind`、`/redo-rewind` 与 Web `/workspace/diff` 统一由 Shadow Git 单一引擎承载，支持跨重启恢复并覆盖 `fs.*` 与 `shell.run` 改动。

---

## 5. 规则、记忆与模型目录

- **项目规范**：按全局 `$MINICODING_HOME/AGENTS.md` → 仓库祖先目录 → 当前目录分层加载（每级按 `AGENTS.md` > `CLAUDE.md` > `.cursorrules` 优先级取首个命中文件；所有顶层文档与 `@import` 展开目标均经边界校验、拒绝逃逸符号链接与敏感路径并做 C-04 脱敏），置顶于可缓存系统前缀；专题约束通过 `.minicoding/rules/*.md` 与 `.agents/rules/*.md` 按活跃路径按需加载。
- **单一源记忆**：SQLite `state.db::auto_memories` 是唯一记忆真相源（首次空表时自动幂等迁入历史 `long_term.md` / `auto.index.json`，不再产生 `auto.md` 磁盘双写），由 `AutoMemoryContributor` 实时注入并支持 `@memory` FTS5 BM25 检索；含祈使指令的写入触发 C-27 受限审批。
- **模型覆盖表（`~/.minicoding/models.json`）**：JSON 映射 `model_name -> ModelSpec`（`context_window`、`max_output`、`supports_vision` 与每百万 token 定价，可通过 `minicoding models sync` 同步并按 `(path, mtime, len)` 自动热更新），优先级高于内置目录，低于 `MINICODING_CONTEXT_WINDOW` 环境变量。
