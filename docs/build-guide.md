# 构建与发布指南

---

## 1. 工具链要求

- **Rust**：`stable`（MSRV `1.99+`，edition `2024`，见 `rust-toolchain.toml`）。
- **Node.js / pnpm**（构建 Web 前端或刷新 `ts-rs` 绑定时需要）：Node 22+、`pnpm` 9+。
- **Python 3.12+**（运行 `eval/` 门禁与消融脚本时需要）：`pytest`、`ruff`。

---

## 2. Rust Workspace 构建与 Feature 矩阵

Workspace 包含 7 个核心/能力/应用 crate 与 1 个独立桌面壳 crate（`minicoding-desktop` 默认在全量工作区命令中排除，由独立桌面步骤构建）：

```bash
# 构建全部核心二进制（minicoding / minicoding-tui / minicoding-server）
cargo build --release -p minicoding-app

# 最小化纯 CLI 构建（无 TUI / HTTP Server / OS 沙箱）
cargo check -p minicoding-app --no-default-features

# 仅构建 HTTP/SSE Server 能力
cargo check -p minicoding-app --no-default-features --features serve

# 全特征严格静态检查、文档与测试（排除 Tauri 桌面壳）
cargo fmt --all -- --check
cargo clippy --workspace --exclude minicoding-desktop --all-targets --all-features -- -D warnings
cargo doc --workspace --exclude minicoding-desktop --no-deps
cargo test --workspace --exclude minicoding-desktop --all-features
cargo deny check licenses
```

### `minicoding-app` Feature 清单

| Feature | 默认开启 | 说明 |
| :--- | :---: | :--- |
| `sandbox` | 是 | OS 沙箱（Linux Landlock/bwrap、macOS Seatbelt、Windows Job/AppContainer） |
| `mcp` | 是 | MCP Client（含 SHA-256 校验）与 `serve --as-mcp-server` |
| `web` | 是 | `web.fetch` / `web.search`（含 SSRF 校验） |
| `lsp-client` | 是 | Agent 侧 LSP Client 与写后诊断中间件 |
| `serve` | 是 | `minicoding-server` 与 `minicoding serve` HTTP/SSE/ACP 服务 |
| `tui` | 是 | `minicoding-tui` 全屏终端 UI |
| `cred-keyring` | 是 | OS 系统钥匙串凭证存储 |
| `sqlite` | 是 | 兼容别名（SQLite WAL 与 FTS5 已为必选核心依赖，始终启用） |
| `otel` | 否 | OTLP Tracing 导出 |
| `ts` | 否 | `ts-rs` TypeScript Wire DTO 导出（开发/CI 用） |
| `full` | 否 | 启用除 `desktop` 外的全部特性 |

> Linux 下若传入 `--all-features`，会激活 `minicoding-sandbox/seccomp`，需安装 `libseccomp-dev`（Debian/Ubuntu）或 `libseccomp-devel`（Fedora）。

---

## 3. Web 前端构建与类型同步（`crates/minicoding-web/`）

```bash
# 安装锁定依赖（Windows 请在原生 PowerShell 中执行，避免与 WSL 混用 node_modules）
pnpm --dir crates/minicoding-web install --frozen-lockfile

# 当 Rust Wire DTO 变更时，重新导出 TypeScript 类型与 Zod 守卫
pnpm --dir crates/minicoding-web run gen-types

# 静态检查、类型校验、单测与生产打包
pnpm --dir crates/minicoding-web run lint
pnpm --dir crates/minicoding-web run typecheck
pnpm --dir crates/minicoding-web run test
pnpm --dir crates/minicoding-web run build
```

构建产物位于 `crates/minicoding-web/dist/`，可直接由 `minicoding-server --web ./crates/minicoding-web/dist` 托管。

---

## 4. Tauri 桌面端构建（`crates/minicoding-desktop/`）

Linux 需安装 WebKitGTK 系统库：

```bash
sudo apt-get update && sudo apt-get install -y \
  libwebkit2gtk-4.1-dev libgtk-3-dev libglib2.0-dev libsoup-3-0-dev libjavascriptcoregtk-4.1-dev
```

先构建 Web 静态资源与 `minicoding-server` sidecar，再构建桌面端：

```bash
pnpm --dir crates/minicoding-web run build
cargo build --release -p minicoding-app --bin minicoding-server --features serve
cargo clippy -p minicoding-desktop --all-targets -- -D warnings
cargo test -p minicoding-desktop --lib
cargo check -p minicoding-desktop --features desktop
```

---

## 5. 架构不变量与 Eval 门禁

```bash
# 刷新代码卫生与 106 项架构/安全不变量快照，并运行 110 项 pytest 门禁
python eval/arch_metrics.py --output eval/arch_metrics_report.json
python -m pytest -v eval/test_arch_invariants.py
ruff check eval/
```
