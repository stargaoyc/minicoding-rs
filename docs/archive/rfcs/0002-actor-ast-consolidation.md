# RFC-0002: Shell AST 安全分析器、Per-Session Actor 模型与 18→7+1 Crate 物理收敛

- **状态**: Implemented（Stage 1 Shell AST + Stage 2 Per-Session Actor + Stage 3 18→7+1 Crate 物理收敛 + v2.1 旗舰演进已全部落盘，68 项自动化架构与安全不变量 100% 通过）
- **前置基线**: RFC-001 Phase 0–3 已完成（52 项架构与安全不变量 100% 通过，全仓 AI 补丁注释归零）
- **目标版本**: `v2.0.0`
- **关联文档**: `docs/rfcs/0001-v2-architecture.md`

---

## 1. 背景与目标

在完成 RFC-001 的安全闭合、单一装配根、SQLite WAL+FTS5、`ToolPipeline` 与大文件拆解后，距离真正的旗舰开源 Rust Coding Agent 还剩三项底层结构性债务：

1. **Shell 策略仍基于字符串切分与词法启发式**（`crates/minicoding-policy/src/shell_rules.rs`）：无法准确识别引号内分号、反斜杠转义命令名（`\r\m -rf /`）、ANSI-C 字符串（`$'...'`）、嵌套命令替换（`$(...)`）、复杂重定向（`1>AGENTS.md`、`exec > .git/config`）及复合语句结构，既存在漏报绕过面，也存在对合法命令的误杀风险。
2. **`Runtime` 仍是共享可变锁拼盘而非独占状态 Actor**（`crates/minicoding-core/src/runtime/rt.rs`）：单个结构体内部混用 **15 个同步原语**（`std::sync::{Mutex, RwLock}`、`tokio::sync::{Mutex, RwLock}`、`Atomic{Bool, U8, U32, U64}`），控制面操作（取消、查询状态、切换工作区、切换权限模式）仍与执行期状态耦合；TUI 因历史非 `Send` 约束仍保留 `current_thread + LocalSet` 线程桥接。
3. **Workspace 仍保留 18 个细碎 Crate**：虽然逻辑漂移已收敛，但 18 个 crate 造成大量跨 crate trait 胶水、`Cargo.toml` 维护成本与更长的增量链接路径；且 `minicoding-protocol` 反向依赖 `minicoding-core`，未能成为纯粹的 Level-0 契约层。

本 RFC 为上述三项改造给出可直接落地的模块设计、类型签名、风险矩阵、执行顺序与量化验收门禁。

---

## 2. 执行总策略（严格分阶段，禁止交织）

为避免“算法/并发逻辑变更”与“大规模跨 crate 搬迁”同时发生导致编译排错失控，本 RFC 强制按以下 **三阶段串联顺序** 推进，每阶段完成后必须编译与全量测试全绿并保存本地 git 存档点：

```text
Stage 1: Track A — Shell AST 解析与安全分析器（在现有 minicoding-policy 内落地，零接口破坏）
    │   [Gate: cargo test -p minicoding-policy + proptest 模糊测试全绿]
    ▼
Stage 2: Track B — 独立 Per-Session Actor 模型（SessionActor / SessionHandle / WorkspaceSnapshot）
    │   [Gate: cargo test --workspace + Server/TUI/SDK 并发取消压测全绿]
    ▼
Stage 3: Track C — 18 -> 7+1 Crate 物理收敛（仅做物理合并、路径迁移与 CI/ts-rs 同步，不混入业务逻辑改动）
        [Gate: cargo fmt / clippy -D warnings / test --all-features / cargo deny / gen-types / pytest 全绿]
```

---

## 3. Track A：Shell AST 安全分析器设计

### 3.1 方案选型与权衡

| 方案 | 协议与 `deny.toml` 兼容性 | 跨平台构建影响 | 语法覆盖度 | 综合评估 |
| :--- | :--- | :--- | :--- | :--- |
| **方案 1：零依赖纯 Rust 递归下降 POSIX/Bash AST 解析器（推荐默认）** | 项目自有代码（AGPL-3.0-only），0 外部依赖 | **零影响**（无 C 编译器、无新 crate、离线可编译、完全兼容 `cargo-dist` / `cargo-xwin`） | 覆盖安全分析所需的全部核心 POSIX/Bash 语法（引号/转义/ANSI-C/嵌套 `$(...)`/反引号/`<(...)`/管道/逻辑链/重定向/子 shell/花括号组/函数定义/控制流/前缀赋值） | **最佳默认**：可控、确定、极快、可直接用 `proptest` 模糊验证且无供应链膨胀 |
| **方案 2：`brush-parser` (v0.5.0)** | MIT（符合 `deny.toml` 白名单） | 纯 Rust 无 C 依赖，但会引入新的上游版本与传递依赖 | 接近完整 GNU Bash 5.2 语法 | **优秀可选增强**：适合作为 optional `bash-ast-brush` feature 或后续无缝替换前端 |
| **方案 3：`tree-sitter-bash` (v0.25.1)** | MIT（符合白名单） | **高摩擦**：引入 C 编译器（`cc`）与 C runtime，显著增加 Windows MSVC / `cargo-xwin` / 5-target `cargo-dist` 失败风险 | 完整容错语法树 | **不推荐**：为安全策略校验引入 C 构建链得不偿失 |
| **方案 4：`yash-syntax` (v0.25.0)** | GPL-3.0-or-later（**违反 `deny.toml` 白名单**） | 纯 Rust | POSIX 完整 | **淘汰**：许可证与当前白名单冲突 |

**选型结论**：采用 **分层 AST 架构** —— 定义稳定的内部 AST 模型与安全遍历器 `shell_ast::analyzer`，前端默认使用**零依赖纯 Rust 递归下降 POSIX/Bash 解析器**（`shell_ast::parser`），并在无法确定解析或遇到超深度嵌套时严格执行 **Fail-Closed 语义**。

### 3.2 模块结构与核心 AST 定义

在 `crates/minicoding-policy/src/` 下新建 `shell_ast/` 目录，替换现有 `shell_rules.rs` 中的字符串切分与 `tokenize_command`：

```text
crates/minicoding-policy/src/shell_ast/
├── mod.rs        # 公共入口：analyze_command() / is_harmless_ast() / matches_pre_approved_ast()
├── ast.rs        # 强类型 AST 节点定义
├── lexer.rs      # 状态机词法器（精确区分单引号/双引号/反斜杠/ANSI-C $'...' / 运算符 / fd 重定向）
├── parser.rs     # 递归下降解析器（带最大递归深度 MAX_DEPTH = 32 防栈溢出）
└── analyzer.rs   # AST 遍历器：黑名单、只读白名单、预批准匹配、wrapper 递归展开
```

核心 AST 数据结构：

```rust
pub struct Program {
    pub statements: Vec<ListItem>,
}

pub enum ListItem {
    AndOr(AndOrList),
    Background(AndOrList), // 末尾带 `&`
}

pub struct AndOrList {
    pub first: Pipeline,
    pub rest: Vec<(AndOrOp, Pipeline)>, // && / ||
}

pub struct Pipeline {
    pub negated: bool,
    pub commands: Vec<CommandNode>, // 由 `|` 或 `|&` 连接
}

pub enum CommandNode {
    Simple(SimpleCommand),
    Subshell(Program),                         // ( ... )
    BraceGroup(Program),                       // { ...; }
    FunctionDef { name: String, body: Box<CommandNode> }, // f() { ...; }
    Compound { kind: CompoundKind, body: Vec<Program>, redirects: Vec<Redirect> }, // if/for/while/until/case
}

pub struct SimpleCommand {
    pub assignments: Vec<(String, Word)>, // FOO=1 BAR=2
    pub words: Vec<Word>,                 // argv[0..]
    pub redirects: Vec<Redirect>,         // > / >> / >| / &> / >& / < / <> / 2>&1
}

pub struct Word {
    pub raw: String,
    pub unquoted: String,                 // 剥离引号与反斜杠转义后的真实字面值（用于识别 `\r\m`、`'rm'`、`$"..."`）
    pub has_dynamic_expansion: bool,      // 含 `$VAR` / `${...}` / `$(...)` / `` `...` `` / `<(...)`
    pub substitutions: Vec<Program>,      // 递归解析出的命令替换 `$(...)` / 反引号子树
    pub process_subs: Vec<(ProcSubDir, Program)>, // `<(...)` / `>(...)` 子树
}

pub struct Redirect {
    pub fd: Option<u32>,
    pub op: RedirectOp, // Out, Append, Clobber, OutErr, DupOut, In, InOut, HereDoc, HereStr
    pub target: Word,
}
```

### 3.3 AST 安全判定不变量（闭合现有 8 类词法绕过）

1. **解析失败 Fail-Closed**：
   - 未闭合引号、语法错乱或嵌套深度超过 `MAX_DEPTH (32)` 时返回 `ParseError`。
   - `is_harmless_ast` / `matches_pre_approved_ast` 遇到 `ParseError` 一律返回 `false`（强制走 `Ask` 人工审批）。
   - `shell_hits_blacklist` 遇到 `ParseError` 时回退到保守字面特征检测，确保异常畸形命令无法绕过 L0 黑名单。
2. **反斜杠与引号拼接逃逸闭合**：
   - `Word::unquoted` 对 `r\m`、`""rm`、`'r'"m"`、`$'\x72\x6d'` 统一归一化为 `"rm"`，彻底封堵引号/转义拆分命令名绕过。
3. **任意嵌套深度递归遍历**：
   - 遍历 `Program` 时，同时递归检查每个 `Word.substitutions`（`$(...)`、反引号）、`Word.process_subs`（`<(...)`、`>(...)`）、`Subshell`、`BraceGroup`、`FunctionDef.body` 与 `Compound.body`。
   - `echo "hello; rm -rf /"` 中分号位于单/双引号字面量内，**不会被误拆为两条命令**；而 `echo "$(rm -rf /)"` 中 `rm -rf /` 位于 `Word.substitutions` 子树内，**必然被精确拦截**。
4. **参数化 Wrapper 与内联 Shell 精确剥离**：
   - 对 `SimpleCommand` 先剥离前缀 `assignments`（`FOO=1 BAR=2`），再按 wrapper 规范（`sudo`/`doas`/`env`/`timeout`/`nice`/`nohup`/`command`/`busybox`/`xargs`/`ionice`）跳过各自带参选项；
   - 命中 `sh`/`bash`/`zsh`/`dash`/`ksh`/`ash` + `-c <payload>` 或 `eval <payload>` 时，对 `<payload>` 递归调用 `parse_and_analyze`（带递归深度上限）。
5. **重定向与 `exec` 精确识别**：
   - 所有 `RedirectOp::{Out, Append, Clobber, OutErr, InOut}` 的 `target.unquoted` 均统一检查 `targets_project_doc` 与 `in_vcs_metadata`，覆盖 `1>AGENTS.md`、`>> .git/hooks/pre-commit`、`exec > AGENTS.md` 等写法。
6. **函数定义 Fork Bomb 结构识别**：
   - 直接在 `CommandNode::FunctionDef { name, body }` 上检查 `body` 内是否存在对自身 `name` 的递归管道 + 后台调用（`Pipeline` 包含 `name` 且位于 `ListItem::Background`），不依赖空白折叠的字符串启发式。
7. **只读白名单与预批准零误放行**：
   - `is_harmless_ast` 要求 AST 严格为**单一 `SimpleCommand`**（无管道、无逻辑链、无后台、无写重定向、无任何 `substitutions` / `process_subs` / `has_dynamic_expansion`），且仅当动词在只读白名单（或安全只读 `git` 子命令且无 `--output`/`-c`/`--ext-diff`/`--textconv`/远端 URL）时返回 `true`。
   - `matches_pre_approved_ast` 同样要求 AST 为**单一 `SimpleCommand`**（无复合操作、无重定向、无替换展开），按解析后的 `words` 词边界前缀比对。
8. **模糊与回归测试**：
   - 保留现有 `builtin.rs` 全部单测 + 新增 30+ 针对 AST 绕过（引号拆分、反斜杠、`$'\x72\x6d'`、多层 `$(...)`、`exec > AGENTS.md`、前缀环境变量、`for` 循环体、命名函数 fork bomb）的专项测试与 `proptest` 不 panic 模糊测试。

---

## 4. Track B：独立 Per-Session Actor 模型设计

### 4.1 现状诊断：`Runtime` 的 15 个同步原语盘点

当前 `crates/minicoding-core/src/runtime/rt.rs` 中 `Runtime` 通过 `&self`（`Arc<Runtime>`）向多任务暴露可变操作，被迫塞入 15 个内部可变字段：

| 字段 | 当前同步原语 | 归属改造后去向 |
| :--- | :--- | :--- |
| `config` / `last_non_whitelist_sig` / `explicit_overrides` | `StdRwLock` + 2×`StdMutex` | **Actor 独占 `&mut SessionState`**（零锁） |
| `workdir` / `sandbox_policy` | `TokioRwLock` + `StdRwLock` | 合并为不可变 **`WorkspaceSnapshot`**，Actor 独占修改 + `watch` 广播 |
| `session_allows` / `pending_hook_contexts` | 2×`StdMutex` | **Actor 独占 `&mut SessionState`**（零锁） |
| `session_start_done` / `current_turn` / `message_since_snapshot` | 3×`Atomic*` | **Actor 独占 `&mut SessionState`**（普通字段，零原子争用） |
| `turn_gate` | `TokioMutex<()>` | **彻底删除**（Actor 单任务状态机天然串行化 turn） |
| `plan_state` / `event_seq` / `durable_seq` | 3×`Arc<Tokio*>` | 通过 Actor 内部状态驱动，只读视图经 `watch` 暴露；`PlanControllerHandle` 改发 `SessionCommand` 或共享精简控制通道 |
| `turn_phase` / `root_cancel_token` / `cancel_token` | `AtomicU8` + `StdMutex` | `turn_phase` 由 Actor 维护并通过 `watch::Sender<SessionStatus>` 发布；`active_cancel: Option<CancellationToken>` 由 Actor 独占管理，外部取消通过 `CancelTurn` 命令或直接 `root_cancel.child_token()` 即时触发 |

### 4.2 目标架构：`SessionActor` + `SessionHandle` + `WorkspaceSnapshot`

```text
                       (Clone + Send + Sync)
                  ┌─────────────────────────────┐
                  │        SessionHandle        │
                  │  - cmd_tx: mpsc::Sender     │
                  │  - cancel_tx: watch/Token   │
                  │  - status_rx: watch::Rx     │
                  │  - events: EventBus         │
                  └──────────────┬──────────────┘
                                 │ SessionCommand (Submit / Cancel / SwitchWorkspace /
                                 │ SetModel / SetPermissionMode / Undo / Summarize /
                                 │ RestoreHistory / InitEventStream / Shutdown)
                                 ▼
                  ┌─────────────────────────────┐
                  │   SessionActor (1 tokio::   │
                  │   spawn task per session)   │
                  │                             │
                  │  Owns &mut SessionState:    │
                  │   - workspace: WorkspaceSnap│
                  │   - config / overrides      │
                  │   - turn_phase: TurnPhase   │
                  │   - active_turn: Option<...>│
                  │   - event_seq / durable_seq │
                  │   - session_allows / hooks  │
                  │                             │
                  │  Loop: tokio::select! {     │
                  │    cmd = cmd_rx.recv()      │
                  │    res = active_turn        │
                  │  }                          │
                  └─────────────────────────────┘
```

### 4.3 核心类型签名（新增 `runtime/actor.rs`）

```rust
/// 不可变工作区快照：切换工作区时整包构造并原子替换。
#[derive(Debug, Clone)]
pub struct WorkspaceSnapshot {
    pub workdir: Utf8PathBuf,
    pub sandbox_policy: SandboxPolicy,
}

/// 面向前端/Server/TUI 的零锁只读状态快照（经 `tokio::sync::watch` 实时发布）。
#[derive(Debug, Clone)]
pub struct SessionStatus {
    pub session_id: SessionId,
    pub phase: TurnPhase,
    pub model: String,
    pub workdir: Utf8PathBuf,
    pub permission_mode: PermissionMode,
    pub durable_seq: u64,
    pub next_event_seq: u64,
}

/// 投递给 SessionActor 的类型化控制命令。
pub enum SessionCommand {
    InitEventStream {
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    RestoreHistory {
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    SubmitTurn {
        input: UserInput,
        reply: oneshot::Sender<Result<TurnOutcome, RuntimeError>>,
    },
    /// 即时中断当前运行中的 turn（不阻塞于 turn 完成，永远立即处理）。
    CancelTurn,
    SwitchWorkspace {
        target: Utf8PathBuf,
        reply: oneshot::Sender<Result<bool, RuntimeError>>,
    },
    SetModel {
        model: String,
        reply: oneshot::Sender<()>,
    },
    SetPermissionMode {
        mode: PermissionMode,
        reply: oneshot::Sender<()>,
    },
    Undo {
        steps: usize,
        reply: oneshot::Sender<Result<UndoReport, RuntimeError>>,
    },
    Summarize {
        reply: oneshot::Sender<Result<Option<String>, RuntimeError>>,
    },
    Shutdown,
}

/// 轻量、可 Clone、完全 `Send + Sync` 的会话句柄。
#[derive(Clone)]
pub struct SessionHandle {
    session_id: SessionId,
    cmd_tx: mpsc::Sender<SessionCommand>,
    status_rx: watch::Receiver<SessionStatus>,
    events: EventBus,
    cancel_root: CancellationToken,
}
```

### 4.4 非阻塞并发与生命周期保证

1. **控制面永不被 turn 阻塞**：
   - 当 Actor 收到 `SubmitTurn` 时：若当前 `active_turn.is_some()`，立即通过 `reply` 返回 `Err(RuntimeError::TurnInProgress)`（消除外部竞争）；否则派生子 `CancellationToken`，把 `turn` 执行体放入 `active_turn`（独立 `JoinHandle` 或 boxed future），Actor 立即回到 `tokio::select!` 主循环。
   - 在 `active_turn` 运行期间：
     - 收到 `CancelTurn` → 立即调用 `active_cancel.cancel()` 并更新 `status_tx` 为 `TurnPhase::Cancelling`（延迟 **< 1 ms**）；
     - 收到 `SwitchWorkspace` / `Undo` → 明确校验 `active_turn.is_none()`，若忙则返回 `RuntimeError::TurnInProgress`（杜绝 turn 与 undo/switch_workdir 交错）；
     - 收到 `Shutdown` → 取消 `active_cancel`、等待清理回填并退出 Actor 循环。
2. **全端统一受益**：
   - **`minicoding-server` (`SessionManager`)**：`ServerSession` 直接持有 `SessionHandle`；`delete()` 发送 `SessionCommand::Shutdown` + 触发 `shutdown` token，彻底消除手动 `turn_lock` 与双重状态维护；
   - **`minicoding-tui` (`runtime_bridge.rs`)**：由于 `SessionHandle` 本身 `Send + Sync` 且异步方法全部 `'static`，TUI 不再需要 `LocalSet` 与 `spawn_local` 变通方案，直接复用 `SessionHandle` 发送 `SubmitTurn` / `CancelTurn` / `Undo` / `SetModel`；
   - **`minicoding-sdk` (`Client`)**：内部封装 `SessionHandle`，同步保持 `ask()` / `ask_stream()` / `cancel()` 全部公共 API 100% 兼容。
3. **渐进迁移兼容策略**：
   - `SessionActor::spawn(runtime: Runtime) -> SessionHandle` 先在 `minicoding-core` 落地并同步实现 `SessionState` 状态收敛；
   - 保留 `Runtime` 既有测试入口供存量集成测试平滑过渡，生产入口（`ServerSession`、`TUI`、`SDK Client`）统一切换至 `SessionHandle`。

---

## 5. Track C：18 → 7+1 Crate 物理收敛方案

### 5.1 为什么是「7 个核心 Crate + 1 个独立 Desktop 壳」

经核查 `Cargo.toml`、`deny.toml`、`dist-workspace.toml`、`.github/workflows/ci.yml`、`.github/workflows/desktop-release.yml` 与 `crates/minicoding-desktop/Cargo.toml`：
- `minicoding-desktop` 依赖 Tauri 2.x + `webkit2gtk` / `WebView2` 系统库，并被 `deny.toml` 与 `cargo-dist` (`dist = false`) 显式排除；强行并入会导致无 GUI 环境的 CI/Linux Server 编译与依赖许可检查失败。
- 因此将 **17 个核心库与二进制 crate 物理收敛为 7 个高内聚 crate**，外加独立的 `minicoding-desktop`（共 8 个 workspace member，核心架构拓扑严格为 7 crate）。

### 5.2 目标拓扑与映射表（严格 4 层无环 DAG）

```text
Level 0 (纯契约，0 workspace 依赖，唯一 ts-rs 导出源)
  └── minicoding-protocol
            │
Level 1 (核心编排与策略引擎，仅依赖 L0)
  └── minicoding-engine  [合并: core + context + policy + hooks + journal + extension-sdk]
            │
Level 2 (4 个并行能力实现 crate，互相 0 依赖，仅依赖 L0 + L1)
  ├── minicoding-sandbox    [保留: Landlock/seccomp + Seatbelt + Windows Job Object]
  ├── minicoding-providers  [保留: OpenAI + Anthropic + Ollama + Retry + Tiktoken]
  ├── minicoding-store      [合并: storage + memory]
  └── minicoding-tools      [合并: tools + mcp (mcp 经 optional feature 门控)]
            │
Level 3 (统一应用宿主与多前端二进制，依赖 L0 + L1 + L2)
  └── minicoding-app        [合并: sdk + server + cli + tui]
        ├── lib: minicoding_app (导出 sdk / server / cli / tui 模块)
        ├── bin: minicoding         (default, CLI)
        ├── bin: minicoding-server  (feature = "server", HTTP/SSE/NDJSON/ACP/LSP + Tauri sidecar)
        └── bin: minicoding-tui     (feature = "tui", ratatui 终端 UI)
            │
Level 4 (独立 GUI 壳，不入 cargo-dist / deny.toml)
  └── minicoding-desktop    [保留: Tauri 2.x，仅依赖 protocol + engine(default-features=false)]
```

### 5.3 详细合并清单与边界校验

| 目标 Crate | 合并来源（旧 Crate） | 移除的冗余/胶水 | 特性门控（Features） |
| :--- | :--- | :--- | :--- |
| **`minicoding-protocol`** | `minicoding-protocol` + `core::model` / `core::policy` 值类型 + `server` HTTP DTO | 消除 `protocol -> core` 反向依赖；`pnpm gen-types` 从 3 次 `cargo test` 缩减为 **1 次** (`-p minicoding-protocol --features ts`) | `ts` |
| **`minicoding-engine`** | `core` + `context` + `policy` + `hooks` + `journal` + `extension-sdk` | 删除 `minicoding-context` 无效依赖 `tiktoken-rs`；消除 6 份重复 `architecture.rs` 与跨 crate trait 包装；直接内建 `SessionActor` + `ShellAstAnalyzer` + `ToolPipeline` | `default = []`, `test-util`, `ts` |
| **`minicoding-sandbox`** | `minicoding-sandbox` | 保持独立，确保平台 FFI（`landlock`/`windows-sys`）不污染 engine | `seccomp` |
| **`minicoding-providers`** | `minicoding-providers` | 保持独立，隔离 `reqwest` + `tiktoken-rs` BPE 词表 | `default = []` |
| **`minicoding-store`** | `storage` + `memory` | SQLite WAL+FTS5 直接为 `AutoMemory` / `LongTermMemory` 提供原生全文检索能力，消除两套独立索引 | `sqlite` |
| **`minicoding-tools`** | `tools` + `mcp` | 合并工具执行与 MCP 工具包装/暴露，`ToolExposer` 直接复用 `engine::policy` | `web`, `mcp` |
| **`minicoding-app`** | `sdk` + `server` + `cli` + `tui` | 物理消除双轨 Builder 与 4 层依赖转发；统一通过一个 crate 发布全部 CLI/Server/TUI 二进制 | `default = ["cli", "server", "mcp", "web", "sqlite"]`, `cli`, `tui`, `server`, `lsp`, `otel`, `mcp`, `web`, `sqlite`, `full` |
| **`minicoding-desktop`** | `minicoding-desktop` | 仅依赖 `protocol` + `engine` 的配置/路径/token 子集 | `desktop` |

### 5.4 必须同步更新的外部构建与脚本清单（防遗漏）

在执行 Track C 物理合并时，以下 7 处非 Rust 配置必须同步更新：

1. **根目录 `Cargo.toml`**：`members` 从 18 个收敛为 8 个；`[workspace.dependencies]` 内部 path 引用同步更新为新 crate 名。
2. **`crates/minicoding-web/package.json`**：`gen-types` 脚本更新为 `cargo test -p minicoding-protocol --features ts`（若 HTTP DTO 同步迁入 `protocol`，一次导出覆盖全量 TS 类型）。
3. **`crates/minicoding-web/scripts/gen-types-post.mjs`**：第 60 行绑定路径正则从 `minicoding-(?:core|protocol|server)?` 更新为匹配 `minicoding-(?:protocol|engine|app)?`。
4. **`.github/workflows/ci.yml`**：
   - `coverage` job 中排除前端二进制的包名更新（排除 `minicoding-desktop`，库覆盖率针对 `protocol`/`engine`/`sandbox`/`providers`/`store`/`tools` 强制 ≥ 80%）；
   - 保留 `arch-invariants`、`fmt`、`clippy`、`test`、`cross-platform`、`web`、`desktop` 全量门禁。
5. **`.github/workflows/desktop-release.yml` & `scripts/build-desktop.sh`**：
   - sidecar 构建命令由 `cargo build --release -p minicoding-server` 更新为 `cargo build --release -p minicoding-app --bin minicoding-server --features server,otel,sqlite`。
6. **`eval/arch_metrics.py` & `eval/test_arch_invariants.py`**：
   - 所有文件路径断言同步迁移至新 7+1 目录结构；
   - 新增 Crate 数量硬门禁（`workspace_crate_count <= 8`）、Shell AST 门禁、Per-Session Actor 门禁。
7. **架构守卫测试（`tests/architecture.rs`）**：
   - 每个保留 crate 仅需 1 份简洁白名单测试，强制锁定 4 层单向 DAG（L0 零内部依赖，L1 仅依赖 L0，L2 仅依赖 L0+L1 且互不依赖，L3 依赖 L0–L2）。

---

## 6. 量化验收门禁（V2.0.0 达成标准）

| 维度 | 验收项 | 当前状态（Phase 3 基线） | RFC-0002 目标门禁 |
| :--- | :--- | :---: | :---: |
| **Shell 安全** | AST 解析器替代正则/字符串切分 | 词法启发式（`shell_rules.rs`） | **100% AST 驱动 + 解析失败 Fail-Closed + 30+ 绕过回归用例全绿** |
| **并发模型** | `Runtime` 内部锁/原子原语数量 | 15 个分散同步原语 | **核心状态收口为 `SessionActor` 独占 `&mut SessionState`；`SessionHandle` 零锁状态读取** |
| **取消响应** | `CancelTurn` 与运行中 turn 并发延迟 | TUI 用 `LocalSet` 变通 | **Actor `select!` 原生即时取消（< 5ms），TUI 移除 `LocalSet` 依赖** |
| **Crate 拓扑** | Workspace 成员 Crate 数量 | 18 个 | **7 个核心 Crate + 1 个 Desktop 壳（共 8 个），`protocol` 为 0 内部依赖叶子层** |
| **TS 生成** | `pnpm gen-types` 依赖的 crate 数量 | 3 个 crate 串联 | **1 个 crate (`minicoding-protocol`) 单次导出** |
| **代码健康** | AI 补丁日记注释行数 | 0 | **保持 0（CI 硬门禁）** |
| **构建验证** | 全量 Rust 编译 / Clippy / 测试 | 待本机执行 | **`cargo fmt --check` + `clippy --all-targets --all-features -D warnings` + `cargo test --all-features` + `pytest` 全部 0 错通过** |

---

## 7. 风险与回滚策略

1. **物理合并风险（最大变更面）**：Track C 会移动约 280+ 个 `.rs` 文件并改写全部 `use minicoding_*::` 导入。
   - **规避**：在 Stage 1（Shell AST）与 Stage 2（Per-Session Actor）完成后先做一次本地 `git commit` 存档点；Stage 3 按 **L0 (`protocol`) → L1 (`engine`) → L2 (`store`/`tools`) → L3 (`app`)** 逐层合并，每合并一层确保工作区路径与导入一致。
2. **外部公开 API 兼容**：若外部 Rust 项目仍习惯 `minicoding_sdk::Client` 等名称，`minicoding-app` 的库模块保持 `pub mod sdk` / `pub mod server` 对等导出，并在 `CHANGELOG.md` 明确标注 `v2.0.0` 迁移对照表。
3. **本机 Rust 编译器校验**：由于当前 MCP 沙箱仅内置 `pytest` 而不开放 `cargo`，在每个 Stage 完成后需由开发者在本地终端执行 `cargo check` / `cargo test` 反馈编译结果，确认绿灯后再进入下一 Stage（特别是 Stage 3 物理合并前必须确保 Stage 1+2 编译器零报错）。
