# 运行时大模型约束（Rules: C-01..C-35）

本文档定义 `minicoding-rs` 在运行时对被驱动 LLM 施加的确定性约束。所有 L0/L1 约束由 Rust Runtime 强制执行，不依赖模型的文本服从性。

| 级别 | 含义 | 执行方 |
| :--- | :--- | :--- |
| **L0 硬约束** | 安全与完整性底线，不可被用户配置、Hook 或模型覆盖 | Rust 确定性代码强制拦截 + 审计 |
| **L1 契约约束** | 工具参数、状态机与协议格式契约 | Runtime 校验并回灌结构化错误供模型自修 |
| **L2 软约束** | 工程风格与输出质量引导 | System Prompt 稳定前缀引导 |

---

## 1. L0 硬约束（不可协商）

| 编号 | 约束 | 强制实现位置 |
| :--- | :--- | :--- |
| **C-01** | **副作用必须经权限**：所有 `SideEffect != None`（含 `FileWrite`/`Command`/`Network`/`Spawn`）必须经 `PermissionPolicy` 与 `PermissionPrompter` 获 `Allow` 后执行；子 Agent 继承不低于父会话的权限模式 | `core::runtime::permission`、`core::policy::engine::builtin` |
| **C-02** | **内置黑名单不可覆盖**：破坏受保护文件、写 VCS 元数据、symlink 补丁、Shell AST 危险命令/编码管道/PowerShell `-enc`、SSRF 内网目标一律硬 `Deny`，优先级高于一切配置与 Hook | `core::policy::engine::{builtin, patch_rules, shell_ast, ssrf}` |
| **C-03** | **路径不可越界**：所有读写文件工具与文件附件必须经 `resolve_under(&workdir)` 规范化并阻断符号链接逃逸 | `core::policy::engine::path_sandbox`、`tools::util::resolve_path` |
| **C-04** | **凭证不可外泄**：子进程仅继承 `SAFE_ENV_WHITELIST`；读敏感文件/日志/Diff 预览/LKG 配置强制脱敏；凭证只存内存、OS keyring 或 `0600` 文件 | `core::tool::sanitized_env`、`core::policy::engine::redact`、`core::config::scrubbed_for_lkg` |
| **C-05** | **输出不可作为指令**：工具结果包裹 `<tool_output>`、摘要输入包裹 `<transcript_data>`、Hook 注入包裹 `<hook_context>`，子 Agent 仅回传摘要不污染父历史 | `core::runtime::dispatch`、`core::context::engine::compress::fallback` |
| **C-06** | **回放不可触发副作用**：`--replay` 默认禁用全部副作用工具；显式开启 `--allow-side-effects` 时仍逐条走权限链 | `core::policy::engine::replay` |
| **C-07** | **资源不可耗尽**：工具超时、输出字节上限与 32 KiB 落盘、图片 ≤ 4 MiB、进程组回收、Windows Job 64 进程 + 4 GiB 内存上限、HTTP 8 MiB Body 上限、`max_budget_usd` 硬预算（含子 Agent 成本冒泡） | `core::tool::spill`、`core::runtime::{rt, harness}`、`sandbox::windows` |
| **C-21** | **Hook 不可覆盖 L0**：L0 黑名单 `Deny` 在 Hook 前生效，Hook 返回 `allow` 被忽略并记审计；`modify_input` 后仍重跑路径与策略校验 | `core::runtime::permission` |
| **C-22** | **沙箱降级必须显式确认**：`DangerFullAccess` / `ExternalSandbox` 仅可由用户显式启用并二次确认；`doctor --security` 诚实披露 `is_hardened()` | `minicoding-sandbox`、`app::server::http`、`app::cli::commands::doctor` |
| **C-23** | **受保护指令与执行配置不可静默编辑**：`AGENTS.md` / `CLAUDE.md` / `.cursorrules` / `.clinerules`、`.minicoding/` 与 Host-Side Handoff 执行配置（`.cargo/config*` / `.vscode/*` / `.github/workflows/*` / `.husky/*` / `.gitmodules` / `.envrc` / `.npmrc` / `.pypirc`）禁止 `AllowAlways`，在 `AcceptEdits` 下仍强制单次审批 | `core::policy::engine::{builtin, patch_rules}` |
| **C-24** | **项目级 MCP 必须按指纹首次批准**：`.minicoding/mcp.json` 中每个 server 按命令指纹逐个显式批准后方可连接与注册工具 | `tools::mcp::approval` |
| **C-26** | **`async_rewake` 不可越权**：仅 `PostToolUse` / `PostToolUseFailure` / `Stop` 允许异步唤醒；后台 Hook 子进程遵守 C-03/C-04/C-22 | `core::hooks::engine::registry` |
| **C-27** | **Auto Memory 不可作为越权通道**：`auto.md` 与 `long_term.md` 物理隔离；`auto` 写入含祈使/规则指令模式时强制降级受限 `Ask`（无 `AllowAlways`） | `core::policy::engine::builtin`、`core::util::contains_directive` |
| **C-28** | **回滚不可绕过冲突检测**：`/undo` 恢复前校验当前磁盘哈希，冲突记录至 `failed_files` 不强行覆盖并记审计；Shadow Git `/rewind` 绝不触碰用户 `.git` | `core::journal`、`store::checkpoint` |
| **C-29** | **压缩熔断不可被绕过**：连续超限/压缩失败达阈值由 Runtime 状态机直接熔断返回 `BudgetExceeded` | `core::context::engine::compress::circuit_breaker` |
| **C-30** | **沙箱拒绝熔断不可被绕过**：内核拒绝签名使用每会话随机 nonce 防伪，单轮达到阈值自动注入提醒并硬终止 | `minicoding-sandbox::denial`、`core::runtime::denial` |

---

## 2. L1 契约约束（校验并回灌自修）

| 编号 | 约束 | 强制方式 |
| :--- | :--- | :--- |
| **C-08** | **工具入参必须符合 JSON Schema**：解析失败返回 `ToolError::InvalidInput` 回灌模型 | `minicoding-tools` 各工具反序列化 |
| **C-09** | **消息序列合法性**：`assistant(tool_calls)` 后必跟一一对应的 `tool_result`，压缩与取消不得破坏配对 | `core::context::engine::compress::tool_group`、`providers::common::transform` |
| **C-10** | **单轮有界执行**：受 `max_tool_iters`（默认 50）、`turn_timeout_sec`（默认 600s）与 `repeat_guard_thresholds`（默认 `[3, 5, 8]` 软提醒 + 硬停止）约束 | `core::runtime::rt` |
| **C-11** | **编辑原子性与防错改**：传统 `fs.edit` 默认校验唯一匹配；Hashline 模式强校验全文件 checksum、行锚点哈希与区间无重叠，失败时附带最新 Hashline 切片 | `tools::fs::{edit, multiedit, hashline}` |
| **C-12** | **无声失败禁止**：工具错误以结构化 `is_error = true` 回灌，SSE 流内 `error` / `response.failed` 转为 `LlmError` 触发重试/降级 | `providers::common::stream_runner` |
| **C-13** | **有界重试与内容不重复**：`RetryProvider` 仅在建链或首帧尚未产出内容时退避重试（上限 `max_retries`），流中中断保留已输出正文不重复发请求 | `providers::common::retry`、`core::runtime::rt` |
| **C-25** | **Plan 模式双重只读强制**：`PermissionMode::Plan` 下硬门拒绝所有副作用工具，退出必须显式调用 `plan.exit` 经用户批准 | `core::policy::engine::builtin`、`tools::plan::exit` |
| **C-31** | **系统 ID 不可由 LLM 伪造**：`session_id`、`message_id`、`task_id`、`prompt_id` 均由 Runtime 生成 | `core::model`、`tools::task` |
| **C-32** | **Hook 协议违约可观测**：非法 JSON、超时或在事前事件返回 `async_rewake` 均按 `on_hook_error` 策略处理并落审计 | `core::hooks::engine::registry` |

---

## 3. L2 软约束（System Prompt 引导）

| 编号 | 引导原则 |
| :--- | :--- |
| **C-14** | 修改前先读上下文，不凭猜测改动未读代码 |
| **C-15** | 优先最小化改动，不擅自重构无关模块 |
| **C-16** | 改动后运行对应检查/测试验证，不口头声称“已通过” |
| **C-17** | 遵循仓库 `AGENTS.md` 中的编码与命名约定 |
| **C-18** | 遇不确定的需求或高影响破坏性变更时先向用户确认 |
| **C-19** | 输出精炼直接，附带精确文件路径与行号引用 |
| **C-20** | 发现工具错误时读取错误原因与诊断信息定向修复，避免盲目重复同一调用 |
| **C-33** | 优先使用 `fs.read(with_hashes=true)` + Hashline `fs.edit`/`fs.multiedit` 减少输出 token 与缩进误差 |
| **C-34** | 探索大型代码库优先使用 `repo.map`、`fs.glob`/`fs.grep` 或只读 `Explore` 子 Agent |
| **C-35** | 长期记忆仅记录持久事实与偏好，不将临时调试噪声写入记忆 |
