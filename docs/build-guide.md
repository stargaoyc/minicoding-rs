# 构建与发布指南

---

## 1. 工具链与前提

- **Rust**：`stable`（MSRV `1.99+`，edition `2024`，见根目录 `rust-toolchain.toml`）。
- **Node.js / pnpm**（仅构建 Web 前端或刷新 `ts-rs` 类型时需要）：Node 22+、`pnpm` 9+。
- **Python 3.12+**（仅运行 `eval/` 架构门禁与消融套件时需要）：`pytest`、`ruff`。

---

## 2. Rust Workspace 构建与 Feature 矩阵

Workspace 包含 7 个核心/能力/应用 crate 与 1 个独立桌面壳 crate（`minicoding-desktop` 默认在全量 CI 中排除，由独立桌面任务编译）：

```bash
# 构建全部核心二进制（minicoding / minicoding-tui / minicoding-server）
cargo build --release -p minicoding-app

# 最小化纯 CLI 构建（无 TUI / HTTP Server / 沙箱）
cargo check -p minicoding-app --no-default-features

# 仅构建 HTTP/SSE Server 能力
cargo check -p minicoding-app --no-default-features --features serve

# 全特征严格静态检查与测试（排除 Tauri 桌面壳）
cargo fmt --all -- --check
cargo clippy --workspace --exclude minicoding-desktop --all-targets --all-features -- -D warnings
cargo test --workspace --exclude minicoding-desktop --all-features
cargo deny check licenses
```

### `minicoding-app` 主要 Feature

| Feature | 默认开启 | 说明 |
| :--- | :---: | :--- |
| `memory` / `hooks` / `file-undo` / `extensions` | 是 | 长期/Auto 记忆、Hooks 引擎、`/undo`、扩展宿主 |
| `sandbox` / `web` / `mcp` / `lsp-client` / `sqlite` | 是 | OS 沙箱、Web 工具、MCP Client/Server、Agent LSP Client、SQLite WAL |
| `serve` / `tui` / `cred-keyring` | 是 | `minicoding-server`、`minicoding-tui`、OS Keyring |
| `lsp` / `otel` / `ts` | 否 | LSP Server 适配、OTLP 导出、`ts-rs` TypeScript 绑定导出 |
| `full` | 否 | 启用除 `desktop` 外的全部特性 |

> Linux 若需启用 `minicoding-sandbox` 的可选 `seccomp` 过滤器（`--all-features` 会激活），请先安装 `libseccomp-dev`（Debian/Ubuntu）或 `libseccomp-devel`（Fedora）。

---

## 3. Web 前端构建与类型同步（`crates/minicoding-web/`）

```bash
# 安装锁定依赖（Windows 请在原生 PowerShell 中执行，避免与 WSL 混用 node_modules）
pnpm --dir crates/minicoding-web install --frozen-lockfile

# 当 Rust 协议/DTO 变更时，从 Rust 自动重新导出 TypeScript 类型与 Zod 守卫
pnpm --dir crates/minicoding-web run gen-types

# 静态检查、类型校验、单测与生产打包
pnpm --dir crates/minicoding-web run lint
pnpm --dir crates/minicoding-web run typecheck
pnpm --dir crates/minicoding-web run test
pnpm --dir crates/minicoding-web run build
```

构建产物位于 `crates/minicoding-web/dist/`，可直接通过 `minicoding-server --web ./crates/minicoding-web/dist` 托管。

---

## 4. Tauri 桌面端构建（`crates/minicoding-desktop/`）

Linux 需先安装 WebKitGTK 系统库：

```bash
sudo apt-get update && sudo apt-get install -y \
  libwebkit2gtk-4.1-dev libgtk-3-dev libglib2.0-dev libsoup-3.0-dev libjavascriptcoregtk-4.1-dev
```

先构建 Web 静态资源与 `minicoding-server` sidecar，再构建桌面端：

```bash
pnpm --dir crates/minicoding-web run build
cargo build --release -p minicoding-app --bin minicoding-server --features serve
cargo check -p minicoding-desktop --features desktop
```

---

## 5. 架构门禁与质量检验

```bash
# 刷新代码卫生与 90 项架构/安全不变量快照，并运行 94 项 pytest 门禁
python eval/arch_metrics.py --output eval/arch_metrics_report.json
python -m pytest -v eval/test_arch_invariants.py
ruff check eval/
```
