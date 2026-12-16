# AGENTS.md

本文件规定 `minicoding-rs` 仓库的开发时工程约束（面向人类贡献者与 AI 编程助手）。运行时对被驱动 LLM 施加的确定性约束（`C-01`..`C-35`）见 [`docs/rules.md`](docs/rules.md)。

---

## 1. 仓库结构与依赖边界（7+1 Crate 严格单向 DAG）

Cargo workspace 包含 7 个核心/能力/应用 Crate 与 1 个独立桌面壳，另附独立 pnpm 前端项目 `crates/minicoding-web/`：

```text
L1 协议与核心
├── minicoding-core        # 数据模型、Trait、Runtime、Per-Session Actor、V2 压缩、Shell AST、Hooks、模型目录、Harness
└── minicoding-protocol    # 线协议（JSON-RPC 2.0 DTO、SSE EventCursor、ts-rs 导出）

L2 能力实现（仅依赖 minicoding-core，彼此互不依赖）
├── minicoding-sandbox     # OS 沙箱：Linux Landlock ABI4 / Bubblewrap / seccomp(opt-in)、macOS Seatbelt、Windows Job Object
├── minicoding-providers   # OpenAI Chat / OpenAI Responses / Anthropic / Ollama、Transform、Retry、Fallback、RoleRouter
├── minicoding-store       # JSONL、SQLite WAL/FTS5/AtomicOutbox、Shadow Git 检查点、Memory、Skills、Audit
└── minicoding-tools       # fs(Hashline)、shell、web、git、repo.map、LSP Client、task/plan、worktree、MCP Client/Server

L3 应用宿主与前端
├── minicoding-app         # 唯一装配根与二进制宿主（minicoding / minicoding-server / minicoding-tui / SDK / NDJSON / ACP / LSP）
├── minicoding-desktop     # Tauri 2.x 桌面壳（feature gate `desktop`，默认不随 `--all-features` 编译）
└── minicoding-web/        # React 19 + TypeScript 7 + Vite 8 + Tailwind v4（独立 pnpm 项目）
```

### 硬性边界
- `minicoding-core` 零网络/零平台重依赖，外部依赖严格受 `crates/minicoding-core/tests/architecture.rs` 白名单守卫；新增依赖前必须先评审必要性。
- L2 能力 Crate 仅依赖 `minicoding-core`，禁止横向互依或反向依赖 `minicoding-app`。
- `minicoding-app` 是唯一装配根：CLI / TUI / HTTP Server / SDK / Review / Exec 共用 `sdk::provider_setup` 与核心装配路径，禁止双轨漂移。

---

## 2. Rust 编码与质量门禁

- **工具链**：Rust `edition = "2024"`，`rust-version = "1.99"`，`channel = "stable"`（见 `rust-toolchain.toml`）。
- **Lint 门禁**：workspace 全局 `#![deny(clippy::all, clippy::pedantic)]`；局部豁免必须精确到具体 lint 并紧跟简短理由，禁止全局放宽。
- **异步与 Trait**：统一使用 `tokio`；需 `dyn` 分发时使用 `BoxFuture` / `BoxStream`，不引入 `async-trait`。
- **错误处理**：库 Crate 用 `thiserror` 定义领域错误并收敛至 `RuntimeError`；应用边界（CLI/Server/SDK）用 `anyhow::Result`。生产代码禁止裸 `.unwrap()` / `.expect()`。
- **路径与时间**：统一使用 `camino::Utf8PathBuf`、`time::OffsetDateTime`、`ulid::Ulid` / `uuid::Uuid`。
- **注释卫生**：只解释 **why** 与不变量；禁止写入“此前……现改为…… / Phase X / 审计修复”等补丁日记注释（`eval/arch_metrics.py` 自动拦截，要求为 0）。
- **许可证合规**：仓库许可证为 `AGPL-3.0-only`；所有第三方依赖必须通过 `cargo deny check licenses`。

---

## 3. 安全红线（不可在实现层妥协）

1. **L0 硬约束优先于一切配置与 Hook**：
   - `BuiltinPolicy` 黑名单不可被用户策略、`.minicoding/permissions.toml` 或 `PreToolUse` / `PermissionRequest` Hook 覆盖；
   - 受保护目标包括：`.git` / `.hg` / `.svn`、项目约束文件（`AGENTS.md` / `CLAUDE.md` / `.cursorrules` / `.clinerules`）、`.minicoding/` 目录，以及 Host-Side Handoff 执行配置（`.cargo/config*` / `.vscode/*` / `.github/workflows/*` / `.husky/*` / `.gitmodules` / `.envrc` / `.npmrc` / `.pypirc` / `.pre-commit-config.*`）；
   - Shell 安全分析统一走纯 Rust `shell_ast`（递归解析 `-c`/`eval`/`find -exec`，fail-closed 拦截编码管道 `base64/xxd/... | sh` 与 PowerShell `-enc`）。
2. **路径与凭证隔离**：所有读写路径必须经 `resolve_under(&workdir)`；凭证只从环境变量或 OS keyring 读取，绝不下传子进程、不落盘明文、不进日志与 trace，`.last-known-good.toml` 写入前必须经 `scrubbed_for_lkg` 脱敏。
3. **本机 Server 零信任**：HTTP API 默认强制 Bearer 鉴权、`Host` 头 DNS Rebinding 守卫、严格 CORS 来源白名单与 8 MiB 请求体上限。
4. **测试隔离**：所有测试必须离线可运行（使用 `wiremock` / mock stdio / `tempfile`），禁止连接外部 LLM 或网络服务。

---

## 4. 前端规范（`crates/minicoding-web/`）

- 前端仅负责视图与交互，不含 Agent 编排或权限短路逻辑；与后端的唯一契约是 `minicoding-protocol` / `minicoding-core` / `minicoding-app` 通过 `ts-rs` 导出的类型。
- 后端 Wire DTO 变更后必须运行 `pnpm --dir crates/minicoding-web run gen-types`，禁止手改 `src/api/generated/`。
- 工具链统一使用 `oxlint`、`oxfmt`、`tsc -b`、`vitest`（不引入 ESLint/Prettier）。
- 服务端状态用 TanStack Query，纯 UI 状态用 Zustand，禁止混放。

---

## 5. 提交前必跑检查

```bash
# Rust 格式、严格 Clippy、特征矩阵与测试
cargo fmt --all -- --check
cargo clippy --workspace --exclude minicoding-desktop --all-targets --all-features -- -D warnings
cargo check -p minicoding-app --no-default-features
cargo check -p minicoding-app --no-default-features --features serve
cargo test --workspace --exclude minicoding-desktop --all-features
cargo deny check licenses

# 架构/安全不变量门禁与 eval 静态检查
python -m pytest eval/test_arch_invariants.py
ruff check eval/

# Web 前端校验（变更前端或 Wire DTO 时）
pnpm --dir crates/minicoding-web run typecheck
pnpm --dir crates/minicoding-web run test
```

提交信息遵循 Conventional Commits（`<type>(<scope>): <简述>`），单次提交保持单一逻辑主题；代码与文档（`docs/`、`docs/config.schema.json`）同步更新。
