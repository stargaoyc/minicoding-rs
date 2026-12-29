# 常见问题排查

---

## 1. 构建与依赖

### Linux 启用 `--all-features` 报 `libseccomp` 缺失
`--all-features` 会激活 `minicoding-sandbox/seccomp`。安装开发包或使用默认特性构建：
```bash
sudo apt-get install -y libseccomp-dev   # Debian/Ubuntu
# 或仅使用默认 Landlock + Bubblewrap 沙箱（零 C 依赖）：
cargo build --release -p minicoding-app
```

### Linux 编译 `minicoding-desktop` 报 `glib-sys` / `webkit2gtk` 缺失
桌面端依赖 Tauri 2.x 系统库，常规后端编译请加 `--exclude minicoding-desktop`；构建桌面端见 [`build-guide.md`](build-guide.md) §4。

### Windows 下 `tsc -b` 报找不到 `node` / `vite/client` 或 `vitest` 无法执行
常见原因是 `crates/minicoding-web/node_modules` 未安装或由 WSL 安装导致 Windows `.bin/*.cmd` 垫片失效。在原生 PowerShell 中重建依赖：
```powershell
Remove-Item -Recurse -Force crates\minicoding-web\node_modules -ErrorAction SilentlyContinue
pnpm --dir crates/minicoding-web install --frozen-lockfile
pnpm --dir crates/minicoding-web run typecheck
pnpm --dir crates/minicoding-web run test
```

---

## 2. Provider、限流与上下文

### 401 / 未配置凭证
- 运行 `minicoding init --yes` 生成 `env:VAR` 引用，或运行 `minicoding cred store` 存入系统钥匙串。
- 连接第三方 OpenAI 兼容网关时，配置 `provider.api_base`、`provider.model` 与可选 `provider.name`（自定义视觉模型可设 `provider.supports_vision = true`）；连接本机环回 OpenAI 兼容端点时自动免 API Key。

### 长多步任务遇到上游 HTTP 429 限流
- `RetryProvider` 支持解析 `retry-after-ms`、`Retry-After`（秒/浮点/HTTP-Date）与 `x-ratelimit-reset-*`；无头 429 自动指数退避重试，并在 CLI / TUI / Web 实时显示倒计时；
- 若单会话因连续短工具调用导致消息数暴涨，可调低 `[context] soft_compact_messages`（默认 `80`，每新增 24 条触发一次零 LLM 开销的 L1 旧工具结果折叠），或配置 `[[provider.fallbacks]]` 自动故障转移至备用模型。

### 模型上下文窗口识别不准或触发 400 超长
- 内置目录未收录的模型可在 `~/.minicoding/models.json` 覆盖 `context_window` 与 `max_output`（或执行 `minicoding models sync`），也可设置环境变量 `MINICODING_CONTEXT_WINDOW=65536`。
- 收到上游 `ContextLength` 报错时，Runtime 会自动触发 `MidTurn` 增量压缩并重试；也可手动运行 `/compact <保留重点>` 或 `/context` 排查占用。

### 成本超预算提前中止
- 若设置了 `context.max_budget_usd` 或 `--max-budget-usd`，累计开销（含子 Agent 冒泡成本）超限时 Runtime 会 fail-closed 终止新推理步。运行 `/cost` 查看明细与 Prompt Cache 命中率。

---

## 3. 权限、沙箱与 HTTP Server

### `Auto` 模式下修改某些文件仍弹出单次确认
对 `AGENTS.md` / `CLAUDE.md` / `.minicoding/*` / `.agents/*` 及宿主机隐式执行配置（`.cargo/config*`、`.vscode/*`、`.github/workflows/*`、`.husky/*`、`.gitmodules`、`.envrc`、`.npmrc`、`.mcp.json`、`.claude/*`、`.cursor/*`、`.idea/*`、`.venv/bin/*`、`node_modules/.bin/*` 等）的写保护属于 Host-Side Handoff 安全红线，不会自动放行，也不提供 `AllowAlways`。

### 日常运行 `cargo test` / `pytest` 频繁弹窗
启用 `Auto`（智能自动）模式，或在仓库创建 `<workdir>/.minicoding/permissions.toml`（`minicoding init` 会自动生成）：
```toml
allow = ["shell.run:cargo test", "shell.run:cargo clippy"]
```
白名单经纯 Rust Shell AST 校验，不会放行任何拼接或重定向变体。

### HTTP Server 返回 `401 Unauthorized` 或 `403`
- **401**：`minicoding serve` 默认生成随机 Bearer Token（启动日志打印 `SERVER_TOKEN=...`），请求需带 `Authorization: Bearer <token>`（仅 SSE `/events` 支持 `?token=`）；纯本机隔离调试可加 `--no-auth`。
- **403 (`forbidden_host`)**：触发了本机 `Host` 头 DNS Rebinding 守卫。仅本机环回主机（`localhost` / `127.0.0.1` / `::1`）默认放行；经反向代理或自定义域名访问时显式传入 `--cors-origin https://your-host`。
- **403（跨源 `api_base` 覆盖）**：`POST /sessions` 禁止按请求将 `api_base` 指向异源外部主机以防服务端密钥外泄；切换远端网关请重启 `minicoding serve --api-base <url>`。

### Windows 下 `doctor --security` 报告 `is_hardened() = false`
Windows 默认 Tier 3 沙箱（Job Object + 特权剥离 + `ReadOnly` Low MIC）不提供内核级网络隔离，因此如实报告 `false`。如需原生强隔离：
- 启用 Windows 10/11 原生 Tier 2 AppContainer / LPAC：设置 `MINICODING_WINDOWS_APPCONTAINER=1`（可选 `MINICODING_WINDOWS_LPAC=1`）；
- 或在 WSL2 / Docker 容器内配合 `--sandbox external-sandbox` 运行。
