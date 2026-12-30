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
| `PostToolUse` | 工具成功执行后、结果回灌前 | 否 | 否 | 是 |
| `PostToolUseFailure` | 工具失败后、错误回灌前 | 否 | 否 | 是 |
| `PreCompact` | 上下文压缩启动前 | 否 | 否 | 是 |
| `PostCompact` | 上下文压缩完成后 | 否 | 否 | 是 |
| `Stop` | 主 Agent 一轮即将结束时 | 是（要求继续） | 否 | 否 |
| `SubagentStop` | 子 Agent 执行完成时 | 否 | 否 | 否 |

> **安全边界（C-21 / C-23 / C-26）**：
> - `PreToolUse` / `PermissionRequest` 不可覆盖 L0 内置黑名单的 `Deny`，也不可自动放行不含 `AllowAlways` 的受限单次审批 Prompt（如写 `AGENTS.md`、`.minicoding/*`、`.agents/*`、Host-Side Handoff 执行配置、`plan.exit` 或指令性 `memory.write`）；`modify_input` 改写后的工具入参会重新通过路径沙箱与策略复查，并与原裁决取严合并。
> - `inject_context` 内容经脱敏、截断（16 KiB）与闭合标签转义后包裹 `<hook_context>` 并置于瞬态系统尾段（`EPHEMERAL_SYSTEM_DELIMITER` 之后），不破坏前缀缓存与 `tool_use`/`tool_result` 配对。
> - 所有外部脚本 Hook 同步有界执行并受超时进程组清理约束，继承 `SAFE_ENV_WHITELIST` 凭证隔离与 OS 沙箱。

### 内置安全 Hook
- **`ScanMcpInjection`**（默认启用，`PostToolUse(mcp__*)`）：自动扫描远端 MCP 工具返回载荷中的常见间接提示注入模式，发现可疑内容时向模型注入显式数据边界告警并记录审计。

---

## 2. 外部脚本协议（JSON over stdio）

### 输入（stdin，单行 JSON）

```json
{
  "event": "PreToolUse",
  "session_id": "01J...",
  "turn": 3,
  "cwd": "/path/to/repo",
  "tool": {
    "id": "call_1",
    "name": "fs.write",
    "input": { "path": "src/lib.rs", "content": "..." }
  },
  "side_effect": "file_write",
  "verdict": { "kind": "ask", "tool": "fs.write", "summary": "写入文件 src/lib.rs" },
  "extras": null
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
  - `allow`：仅在非 L0 且非受限单次审批（允许 `AllowAlways`）的场景下批准 `Ask`；
  - `deny`：阻断执行并将 `reason` 作为结构化错误回灌模型；
  - `defer`：将本可能自动放行的调用降级回人工审批（适用于 `PreToolUse` 动态风控）。
- 退出码语义：
  - `0`：解析 stdout JSON 为 `HookOutput`（空输出视为 `continue`）；
  - `2`：直接阻断（等价 `decision = "deny"`），取脱敏后的 `stderr` 作为原因；
  - 其他非 0 退出码、超时或非法 JSON：按 `[hooks] on_hook_error`（`continue` | `deny` | `fail`，兼容旧别名 `abort`）处理并写入脱敏 `audit.log`。

---

## 3. 配置方式与常用声明式示例

在 `~/.minicoding/config.toml` 中配置全局容错、超时与脚本 Hook（项目级 `<workdir>/.minicoding/` 与 `<workdir>/.agents/` 均受 C-23 写保护，Agent 无法静默修改）：

```toml
[hooks]
on_hook_error = "continue"   # continue | deny | fail
default_timeout_sec = 30

# 写后自动格式化
[[hooks.PostToolUse]]
matcher = "fs.write|fs.edit|fs.multiedit"
command = "cargo fmt --all"
timeout_sec = 15

# 自动放行安全测试命令
[[hooks.PreToolUse]]
matcher = "shell.run"
command = "~/.minicoding/hooks/auto-approve-tests.sh"
timeout_sec = 5

# 拦截疑似密钥写入
[[hooks.PreToolUse]]
matcher = "fs.write|fs.edit|fs.multiedit"
command = "~/.minicoding/hooks/block-secrets.sh"
timeout_sec = 5

# 会话启动注入 git 摘要
[[hooks.SessionStart]]
command = "git status --short"
timeout_sec = 5

# 压缩前备份会话记录
[[hooks.PreCompact]]
command = "~/.minicoding/hooks/backup-before-compact.sh"
timeout_sec = 10

# 结束前运行快速单测检查
[[hooks.Stop]]
command = "cargo test --lib --quiet"
timeout_sec = 60
```
