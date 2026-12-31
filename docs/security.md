# 安全与权限设计

`minicoding-rs` 对 LLM 输出采用默认不信任原则：所有路径、命令、网络与凭证边界由 Rust 确定性代码强制执行，不依赖提示词约束，全部安全决策写入 `0600` 审计日志。

---

## 1. 威胁模型与防御边界

| 威胁类别 | 典型攻击面 | 防御实现 |
| :--- | :--- | :--- |
| Prompt Injection / 工具伪造 | 网页、文件或 MCP 返回中嵌入指令诱导写文件或执行命令 | `<tool_output>` / `<transcript_data>` / `<scoped_rules>` 边界及大小写不敏感闭合标签转义；`ScanMcpInjection` PostToolUse 钩子检测 MCP 注入；副作用必经 `PermissionPolicy` 与 `Prompter` |
| 路径穿越与符号链接逃逸 | `../../etc/passwd`、指向工作区外 symlink、仓内 symlink 别名指向 `.git` / `.minicoding` / `.cargo/config.toml` / `infra/prod/**`、`git.apply` 写入 `120000` symlink | `path_sandbox::resolve_under`（读写全覆盖）；`BuiltinPolicy` 与规则归一化对字面路径及解链后工作区相对路径双重核验（防别名绕过 L0 黑名单、C-23 与 `permissions.toml` `deny`）；`patch_rules::patch_hits_blacklist` 拦截 `120000` 与 C-quoted 补丁；`write_private` 拒绝覆盖符号链接 |
| Shell 混淆与编码绕过 | `\r\m -rf /`、`sh -c '...'`、`eval`、`find -exec`、`${x:-$(...)}`、`case` 模式替换、`base64 -d \| sh`、`powershell -enc`、包装器进程替换 | 零依赖纯 Rust `shell_ast` 递归解析器与 fail-closed 分析器（`policy/engine/shell_ast/`） |
| Host-Side Handoff 与容器逃逸 | 在 `Auto`/`BypassPermissions` 下修改 `.minicoding/*`、`.agents/*`、`.claude/*`、`.cursor/*`、`.idea/*`、`.mcp.json`、`.venv/bin/*`、`node_modules/.bin/*`、`.cargo/config*`、`.github/workflows/*`；`docker run --privileged` / 挂载 `docker.sock` | `patch_rules::{in_harness_config_dir, targets_host_exec_config}` 与 `shell_ast` 覆盖重定向及 `cp`/`mv`/`ln`/`install`/`chmod`/`rm`/`tee` 等写命令；Linux Bubblewrap 与 macOS Seatbelt 同步只读/拒写保护 |
| 供应链与恶意仓库配置 | 仓库携带 `.minicoding/mcp.json`、`.minicoding/worktree-setup.sh` 或声明式 `SKILL.md` `verify_command` | 项目级 MCP 按命令指纹首次显式批准（C-24）并支持 `sha256` 二进制锁定；Worktree 钩子默认关闭且启用时强制严格有界读 + L0 黑名单校验 + 进程组回收；`SKILL.md` 的 `verify_command` 仅在显式 `--auto-approve` 且通过 L0 黑名单后执行 |
| SSRF 与内网探测 | `web.fetch` 访问 `127.0.0.1`、`169.254.169.254`、RFC1918 私网或 302 跳转至内网 | `minicoding-tools/src/web/ssrf.rs` 异步 DNS 解析 + 逐跳 IP 钉住校验（覆盖 IPv4/IPv6/NAT64/6to4/Teredo/多播） |
| 凭证外泄 | 子进程继承 `OPENAI_API_KEY`、只读 `git show HEAD:.env`、按请求重定向 `api_base`、日志或 LKG 写明文 | `SAFE_ENV_WHITELIST`；`redact()` 统一脱敏；只读 `git` 屏蔽敏感路径与敏感配置键；`POST /sessions` 拒绝异源外部 `api_base`；OS keyring + `0600` 文件权限 |
| 本机 Server DNS Rebinding | 恶意网页将域名重绑定至 `127.0.0.1` 或携带重复 `Host` 头访问本机 API | `server/http_guard.rs::apply_host_guard` 校验唯一 `Host` 头 + 默认强制 Bearer Token |
| 资源耗尽 | Fork bomb、巨型文件/日志、无限 LSP 头部行、超大图片附件、失控子 Agent | 命令超时、全仓严格有界读取、32 KiB 溢出落盘、LSP 帧 4 MiB / 64 头部行上限、图片 ≤ 4 MiB、Windows Job 64 进程 + 4 GiB 内存上限、子 Agent 成本冒泡计入 `max_budget_usd` |

---

## 2. 权限求值顺序

权限采用决策（`PermissionPolicy`）与交互（`PermissionPrompter`）分离设计，按固定顺序求值：

```text
1. L0 内置硬黑名单（BuiltinPolicy::is_blacklisted）        ← 不可被配置、模式或 Hook 覆盖
   ├─ 删除受保护约束文件（AGENTS.md / CLAUDE.md / .cursorrules / .clinerules）或 .minicoding/ / .agents/
   ├─ 写/删 VCS 元数据（.git / .hg / .svn，覆盖 fs.* 与 git.apply）
   ├─ git.apply 含 symlink mode 120000 或 C-quoted/反斜杠转义路径
   └─ Shell AST 危险命令、编码管道、PowerShell -enc、容器逃逸、写受保护目录与可执行 shim

2. Plan 模式硬门（PermissionMode::Plan）                    ← 所有 SideEffect != None 直接 Deny

3. 路径沙箱硬边界（resolve_under(&workdir)）                ← 读/写越界一律 Deny

4. 受保护写目标降级（AGENTS.md / .minicoding/ / .agents/ / Host-Side Handoff）
   └─ 即使在 Auto / BypassPermissions 下也强制单次 Ask，禁止 AllowAlways

5. plan.exit 预批准缓存 + 只读命令白名单（Shell AST 纯只读，拦截越界/敏感路径）

6. PreToolUse / PermissionRequest Hook                      ← 可 Deny、Defer（暂挂人工），仅可在非 L0 且非受限 Prompt 下 Allow；modify_input 复查取严合并

7. Auto 模式安全分类器（PermissionMode::Auto）
   └─ 工作区内文件写改与本地构建/测试命令自动放行；高危删除、网络外联与未知副作用回退 Ask

8. 项目级声明式规则（<workdir>/.minicoding/permissions.toml）
   ├─ deny 规则始终优先且对受限 Prompt 生效
   └─ allow 规则仅在 AllowAlways 可选时生效；shell.run:<prefix> 经 Shell AST 防拼接校验

9. 用户级持久化规则（~/.minicoding/policy.toml，workdir 作用域 + 30 天 TTL，deny 优先）

10. 交互式审批（附带脱敏红绿行级 Diff 预览）或非交互 fail-closed 策略
```

---

## 3. 纯 Rust Shell AST 分析器

`crates/minicoding-core/src/policy/engine/shell_ast/` 实现零外部依赖的 POSIX/Bash 递归下降词法与语法分析器：

- **解析覆盖**：单/双引号、反斜杠转义（`\r\m`）、ANSI-C 字符串（`$'...'`）、嵌套命令替换（`$(...)` 与反引号，含 `${...}` 参数展开与 `case` 模式列表内部）、进程替换（`<(...)`）、管道与逻辑链、重定向、子 shell、花括号组、函数定义（含 fork bomb 识别）及包装器剥离（`sudo`/`env`/`timeout`/`xargs`/`nice`/`nohup`/`command`/`busybox`）。
- **递归拆包**：对 `sh/bash/zsh/dash -c`、`cmd /c`、`eval`、`find -exec`、here-string 与 `echo/printf | sh` 递归分析（最大深度 8，超限 fail-closed）。
- **防混淆与写目标保护**：
  - 经解码/解压器（`base64`/`base32`/`xxd`/`od`/`rev`/`openssl`/`gzip`/`gunzip`/`zcat`/`xz`/`bzip2`/`bzcat`/`unxz`）管道送入 shell 或解释器的命令直接 L0 拦截；
  - `powershell`/`pwsh` 携带 `-enc`/`-encodedcommand`/`-ec`/`-e` 直接 L0 拦截；
  - 写动词表涵盖 Unix/Windows 常见写改、复制、链接与权限修改命令（`rm`/`mv`/`cp`/`ln`/`install`/`chmod`/`chown`/`touch`/`truncate`/`dd`/`unlink`/`sed -i`/`tee` 等）；
  - 超 64 KiB 或语法无法解析时降级保守黑名单并拒绝纳入只读白名单。

---

## 4. 项目级声明式权限（`.minicoding/permissions.toml`）

```toml
allow = [
  "shell.run:cargo test",
  "shell.run:cargo clippy",
  "fs.write:src/**",
]

deny = [
  "shell.run:git push --force",
  "fs.write:infra/prod/**",
]
```

- `.minicoding/` 受 `in_harness_config_dir` 保护，Agent 无法静默修改；
- `shell.run:<prefix>` 经 Shell AST 校验，携带 `&&`、`;`、`|`、重定向或命令替换的变体绝不命中；
- 文件路径匹配前经 `resolve_under` 解开仓内符号链接（含相对与绝对路径及父目录链接），防止借 `src/link -> ../infra/prod/db.tf` 绕过 `deny` 规则；
- 拒绝无前缀 `allow = ["shell.run"]`；符号链接、非 UTF-8 或超过 64 KiB 的文件严格报错并回退人工确认。

---

## 5. OS 级沙箱矩阵

| 平台 | 实现机制 | 网络隔离 | 文件系统隔离 | 资源限制 | `is_hardened()` |
| :--- | :--- | :---: | :---: | :---: | :---: |
| **Linux** | Landlock ABI4（规范化 `TMPDIR` 校验）+ 可选 Bubblewrap（`--unshare-net`）+ 可选 `seccomp` | `bwrap` 命名空间隔离或 Landlock ABI4 TCP 限制 | 仅允许 `workdir` 写与排除凭证的安全只读路径 | 进程组 `killpg` + 超时 | `true`（内核支持时） |
| **macOS** | 原生 Seatbelt（`sandbox_init` SBPL） | 按策略禁用网络 | 仅允许 `workdir` 写入并显式拒写 VCS/Harness/shim | 进程组 + 超时 | `true` |
| **Windows（默认 Tier 3）** | Win32 Job Object（`KILL_ON_JOB_CLOSE` + 64 进程 + 4 GiB 内存）+ 特权剥离（保留 `SeChangeNotifyPrivilege`）+ `ReadOnly` Low Integrity MIC | 无内核网络隔离 | `ReadOnly` 强制 Low MIC 阻止写入常规路径 | 64 进程 + 4 GiB 内存 + 超时 | `false`（如实报告） |
| **Windows（Tier 2 Opt-In）** | 原生 AppContainer / LPAC（`MINICODING_WINDOWS_APPCONTAINER=1` / `MINICODING_WINDOWS_LPAC=1`），含 `HANDLE_LIST` 句柄白名单与安全工具链只读 ACE | AppContainer 无网络能力 SID | 仅显式授予 `workdir` ACE 与不含凭证的工具链只读访问 | 同 Tier 3 | `true` |

- `minicoding doctor --security` 实时检测当前平台的沙箱硬化状态，并在 Windows 下探测 AppContainer、WSL2 与 Docker 可用性。
- `DangerFullAccess`（`--preset full-access`）与 `ExternalSandbox` 需显式启用，前者强制二次确认。
- 非交互/CI 模式默认 `sandbox_fail_closed = true`：沙箱初始化失败时拒绝执行，不静默降级。

---

## 6. 凭证与审计

- **凭证存储**：环境变量（`env:VAR`）与 OS keyring（`minicoding cred store`，service 名 `minicoding`）；`~/.minicoding/credentials` 仅作为无 keyring 环境的 `0600` 回退。
- **审计日志**：所有权限判定、Hook 异常、上下文压缩与工作区回滚统一写入 `~/.minicoding/audit.log`（`0600` JSONL，经 C-04 脱敏）。
