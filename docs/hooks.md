# Hooks 协议与扩展指南

Hooks 允许在不修改内核的前提下，通过外部脚本（JSON over stdio）或 Rust `Hook` trait 在 Agent 生命周期节点执行拦截、参数改写、暂挂人工审批、上下文注入与后置检查。

---

## 1. 生命周期事件（10 类）

| 事件 | 触发时机 | 可阻断 / 暂挂 | 可改写 | 支持 `inject_context` |
| :--- | :--- | :---: | :---: | :---: |
| `SessionStart` | 会话启动或恢复前 | 否 | 否 | 是 |
| `UserPromptSubmit` | 用户提交输入、调用 LLM 前 | 是 | 否 | 是 |
| `PreToolUse` | `PermissionPolicy::check` 之后、工具执行前 | 是（含 `defer`） | 是（`input`） | 是 |
| `PermissionRequest` | `Verdict::Ask` 即将询问用户前 | 是 | 否 | 否 |
| `PostToolUse` | 工具成功执行后、结果回灌前 | 否 | 是（`result`） | 是 |
| `PostToolUseFailure` | 工具失败后、错误回灌前 | 否 | 是（`error`） | 是 |
| `PreCompact` | 上下文压缩启动前 | 否 | 否 | 是 |
| `PostCompact` | 上下文压缩完成后 | 否 | 否 | 是 |
| `Stop` | 主 Agent 一轮即将结束时 | 是（要求继续） | 否 | 否 |
| `SubagentStop` | 子 Agent 执行完成时 | 否 | 否 | 否 |

> **安全边界（C-21 / C-23 / C-26）**：
> - `PreToolUse` / `PermissionRequest` 不可覆盖 L0 内置黑名单的 `Deny`；改写后的工具入参仍需通过路径沙箱与策略复验。
> - `inject_context` 内容由运行时包裹 `<hook_context>` 并置于瞬态系统尾段（`EPHEMERAL_SYSTEM_DELIMITER` 之后），不破坏 Prompt Cache 与 `tool_use`/`tool_result` 配对。
> - 所有外部脚本 Hook 同步执行并受超时进程组清理约束，继承 `SAFE_ENV_WHITELIST` 凭证隔离与 OS 沙箱。

### 内置安全 Hook
- **`ScanMcpInjection`**（默认启用，`PostToolUse(mcp__*)`）：自动扫描所有远端 MCP 工具返回载荷中的常见间接提示注入模式，发现可疑内容时向模型注入显式数据边界告警并记录审计。

---

## 2. 外部脚本协议（JSON over stdio）

### 输入（stdin，单行 JSON）

```json
{
  "event": "PreToolUse",
  "session_id": "01J...",
  "turn": 3,
  "workdir": "/path/to/repo",
  "tool": "fs.write",
  "input": { "path": "src/lib.rs", "content": "..." },
  "verdict": "Ask"
}
```

### 输出（stdout，单行 JSON）

```json
{
  "decision": "continue",
  "reason": null,
  "modify_input": null,
  "inject_context": null,
  "exit_message": null
}
```

- `decision`：
  - `continue`：放行默认流程；
  - `allow`：在非 L0 场景下批准 `Ask`；
  - `deny`：阻断执行并将 `reason` 作为结构化错误回灌模型；
  - `defer`：将本可能自动放行的调用降级回人工审批（适用于 `PreToolUse` 动态风控）。
- 退出码非 0、超时或输出非法 JSON 时，按 `[hooks] on_hook_error`（`continue` | `deny` | `fail`，兼容旧别名 `abort`）处理并写入 `audit.log`。

---

## 3. 配置方式与常用声明式模板

在 `~/.minicoding/config.toml` 配置全局容错、超时与脚本 Hook（项目级 `<workdir>/.minicoding/` 与 `<workdir>/.agents/` 均受 C-23 写保护，Agent 无法静默修改）：

```toml
[hooks]
on_hook_error = "continue"   # continue | deny | fail
default_timeout_sec = 30

# 1. 写后自动格式化（替代原 FmtOnWrite）
[[hooks.PostToolUse]]
matcher = "fs.write|fs.edit|fs.multiedit"
command = "cargo fmt --all"
timeout_sec = 15

# 2. 自动放行安全测试命令（替代原 AutoApproveTests）
[[hooks.PreToolUse]]
matcher = "shell.run"
command = "~/.minicoding/hooks/auto-approve-tests.sh"
timeout_sec = 5

# 3. 拦截疑似密钥写入（替代原 BlockSecrets）
[[hooks.PreToolUse]]
matcher = "fs.write|fs.edit|fs.multiedit"
command = "~/.minicoding/hooks/block-secrets.sh"
timeout_sec = 5

# 4. 会话启动注入 git 摘要（替代原 GitStatusInject）
[[hooks.SessionStart]]
command = "git status --short"
timeout_sec = 5

# 5. 压缩前备份会话记录（替代原 BackupBeforeCompact）
[[hooks.PreCompact]]
command = "~/.minicoding/hooks/backup-before-compact.sh"
timeout_sec = 10

# 6. 结束前运行快速单测检查（替代原 TestOnStop）
[[hooks.Stop]]
command = "cargo test --lib --quiet"
timeout_sec = 60
```
