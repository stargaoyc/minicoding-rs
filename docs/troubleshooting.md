# 常见问题排查

---

## 1. 构建与依赖

### Linux 启用 `--all-features` 报 `libseccomp` 缺失
`--all-features` 会激活 `minicoding-sandbox/seccomp`。安装系统开发包或改用默认特性构建：
```bash
sudo apt-get install -y libseccomp-dev   # Debian/Ubuntu
# 或仅使用默认 Landlock + Bubblewrap 沙箱（零 C 依赖）：
cargo build --release -p minicoding-app
```

### Linux 编译 `minicoding-desktop` 报 `glib-sys` / `webkit2gtk` 缺失
桌面端依赖 Tauri 2.x 系统库，常规后端编译请排除桌面壳（`--exclude minicoding-desktop`）；需要构建桌面端时按 [`build-guide.md`](build-guide.md) §4 安装 WebKitGTK 开发包。

### Windows 下 `tsc -b` 报找不到 `node` / `vite/client` 或 `vitest` 不是内部命令
通常是 `crates/minicoding-web/node_modules` 未安装或曾由 WSL/Linux 安装导致 `.bin/*.cmd` 垫片与符号链接在原生 Windows 失效。在 PowerShell 中重建依赖即可：
```powershell
Remove-Item -Recurse -Force crates\minicoding-web\node_modules -ErrorAction SilentlyContinue
pnpm --dir crates/minicoding-web install --frozen-lockfile
pnpm --dir crates/minicoding-web run typecheck
pnpm --dir crates/minicoding-web run test
```

---

## 2. Provider、认证与上下文

### 401 / 未配置凭证
- 推荐运行 `minicoding init --yes` 生成 `env:VAR` 引用，或运行 `minicoding cred store` 写入系统钥匙串。
- 连接 OpenAI 兼容第三方网关时，同时配置 `provider.api_base`、`provider.model` 与可选 `provider.name`。

### 模型上下文窗口识别不准或触发超长 400
- 内置目录未收录的新模型/私有网关模型，可在 `~/.minicoding/models.json` 覆写 `context_window` 与 `max_output`，或临时设置 `MINICODING_CONTEXT_WINDOW=65536`。
- 收到上游 `ContextLength` 报错时，Runtime 会自动触发 `MidTurn` 强制压缩并重试；也可手动运行 `/compact <保留重点>` 或 `/context` 排查占用来源。

### 成本超预算提前中止
- 若配置了 `context.max_budget_usd` 或 `--max-budget-usd`，累计开销（含子 Agent 冒泡成本）超限时 Runtime 会 fail-closed 终止新推理步。运行 `/cost` 查看明细与 Prompt Cache 命中率。

---

## 3. 权限、沙箱与 HTTP Server

### `AcceptEdits` 模式下写入某些文件仍要求单次确认
对 `AGENTS.md` / `CLAUDE.md` / `.minicoding/*` 以及宿主机隐式执行配置（`.cargo/config*`、`.vscode/tasks.json`、`.github/workflows/*`、`.husky/*`、`.gitmodules`、`.envrc`、`.npmrc` 等）的写保护属于 Host-Side Handoff 安全红线，不会因 `AcceptEdits` 自动放行，也不提供 `AllowAlways`。

### 日常运行 `cargo test` / `pytest` 频繁弹窗
在仓库根目录创建 `<workdir>/.minicoding/permissions.toml`（或运行 `minicoding init` 自动生成）声明可信测试命令前缀白名单：
```toml
allow = ["shell.run:cargo test", "shell.run:cargo clippy"]
```
白名单经纯 Rust Shell AST 校验，不会放行任何拼接/重定向变体。

### HTTP Server 返回 `401 Unauthorized` 或 `403 forbidden_host`
- **401**：`minicoding-server` 默认生成随机 Bearer Token（启动日志打印 `SERVER_TOKEN=...`），请求需带 `Authorization: Bearer <token>`（SSE `/events` 支持 `?token=`）。
- **403 (`forbidden_host`)**：触发了本机 `Host` 头 DNS Rebinding 守卫。仅本机环回主机（`localhost` / `127.0.0.1` / `::1`）默认放行；如需通过自定义域名或反向代理访问，请显式传入 `--cors-origin https://your-host`。

### Windows 下 `doctor --security` 提示 `is_hardened() = false`
Win32 Job Object 强制限制 64 进程数与 4 GiB 作业内存上限，但不提供内核级文件系统与网络隔离，因此诚实报告 `false`。强隔离场景请依据 `minicoding doctor --security` 输出在 WSL2 或 Docker 内使用 `--sandbox external-sandbox` 运行。
