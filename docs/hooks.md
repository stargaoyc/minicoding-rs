# Hooks 协议与扩展指南

Hooks 允许在不修改内核代码的前提下，通过外部脚本（JSON over stdio）或 Rust `Hook` trait 在 Agent 生命周期的关键节点执行校验、参数改写、自动格式化、上下文注入与告警。

---

## 1. 生命周期事件（10 类）

| 事件 | 触发时机 | 可阻断 | 可改写 | 支持 `inject_context` | 支持 `async_rewake` |
| :--- | :--- | :---: | :---: | :---: | :---: |
| `SessionStart` | 会话启动或恢复前 | 否 | 否 | 是 | 否 |
| `UserPromptSubmit` | 用户提交输入、调用 LLM 前 | 是 | 否 | 是 | 否 |
| `PreToolUse` | `PermissionPolicy::check` 之后、工具执行前 | 是 | 是（`input`） | 是 | 否 |
| `PermissionRequest` | `Verdict::Ask` 即将询问用户前 | 是 | 否 | 否 | 否 |
| `PostToolUse` | 工具成功执行后、结果回灌前 | 否 | 是（`result`） | 是 | 是 |
| `PostToolUseFailure` | 工具失败后、错误回灌前 | 否 | 是（`error`） | 是 | 是 |
| `PreCompact` | 上下文压缩管道启动前 | 否 | 否 | 是 | 否 |
| `PostCompact` | 上下文压缩完成后 | 否 | 否 | 是 | 否 |
| `Stop` | 主 Agent 一轮即将结束时 | 是（要求继续） | 否 | 否 | 是 |
| `SubagentStop` | 子 Agent 执行完成时 | 否 | 否 | 否 | 否 |

> **安全边界（C-21 / C-26 / C-32）**：
> - `PreToolUse` / `PermissionRequest` 不可翻案 L0 内置黑名单的 `Deny`；改写后的工具入参仍需通过路径沙箱复验。
> - `inject_context` 内容由运行时包裹 `<hook_context>` 并置于瞬态系统段（`EPHEMERAL_SYSTEM_DELIMITER` 之后），不击穿 Prompt Cache，也不破坏 `tool_use`/`tool_result` 配对。
> - 仅事后事件（`PostToolUse` / `PostToolUseFailure` / `Stop`）允许返回 `async_rewake`；Hook 子进程严格继承 `SAFE_ENV_WHITELIST` 凭证隔离与超时进程组清理。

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
  "modified_input": null,
  "inject_context": null,
  "async_rewake": null
}
```

- `decision`：`continue`（放行默认流）、`allow`（批准 `Ask`）、`deny`（阻断并附 `reason`）。
- 退出码非 0、超时或返回非法 JSON 时，按 `config.toml` 中 `[hooks] on_hook_error`（`continue` | `deny` | `abort`）处理并记录 `audit.log`。

---

## 3. 配置方式

在 `~/.minicoding/config.toml` 中配置全局错误处理与超时：

```toml
[hooks]
on_hook_error = "continue"   # continue | deny | abort
default_timeout_sec = 30
```

在 `~/.minicoding/hooks.json` 或 `<workdir>/.minicoding/hooks.json` 中注册脚本 Hook（注：`<workdir>/.minicoding/` 受 C-23 写保护，Agent 无法静默修改）：

```json
{
  "hooks": [
    {
      "name": "rustfmt-after-write",
      "event": "PostToolUse",
      "tool_matcher": "^fs\\.(write|edit|multiedit)$",
      "command": ["cargo", "fmt", "--all"],
      "timeout_sec": 15
    }
  ]
}
```
