# Hooks 协议与扩展指南

Hooks 允许在不修改内核的前提下，通过外部脚本（JSON over stdio）或 Rust `Hook` trait 在 Agent 生命周期节点执行拦截、参数改写、暂挂人工审批、上下文注入与后置检查。

---

## 1. 生命周期事件（10 类）

| 事件 | 触发时机 | 可阻断 / 暂挂 | 可改写 | 支持 `inject_context` | 支持 `async_rewake` |
| :--- | :--- | :---: | :---: | :---: | :---: |
| `SessionStart` | 会话启动或恢复前 | 否 | 否 | 是 | 否 |
| `UserPromptSubmit` | 用户提交输入、调用 LLM 前 | 是 | 否 | 是 | 否 |
| `PreToolUse` | `PermissionPolicy::check` 之后、工具执行前 | 是（含 `defer`） | 是（`input`） | 是 | 否 |
| `PermissionRequest` | `Verdict::Ask` 即将询问用户前 | 是 | 否 | 否 | 否 |
| `PostToolUse` | 工具成功执行后、结果回灌前 | 否 | 是（`result`） | 是 | 是 |
| `PostToolUseFailure` | 工具失败后、错误回灌前 | 否 | 是（`error`） | 是 | 是 |
| `PreCompact` | 上下文压缩启动前 | 否 | 否 | 是 | 否 |
| `PostCompact` | 上下文压缩完成后 | 否 | 否 | 是 | 否 |
| `Stop` | 主 Agent 一轮即将结束时 | 是（要求继续） | 否 | 否 | 是 |
| `SubagentStop` | 子 Agent 执行完成时 | 否 | 否 | 否 | 否 |

> **安全边界（C-21 / C-26 / C-32）**：
> - `PreToolUse` / `PermissionRequest` 不可覆盖 L0 内置黑名单的 `Deny`；改写后的工具入参仍需通过路径沙箱与策略复验。
> - `inject_context` 内容由运行时包裹 `<hook_context>` 并置于瞬态系统尾段（`EPHEMERAL_SYSTEM_DELIMITER` 之后），不破坏 Prompt Cache 与 `tool_use`/`tool_result` 配对。
> - 仅事后事件（`PostToolUse` / `PostToolUseFailure` / `Stop`）允许返回 `async_rewake`；子进程继承 `SAFE_ENV_WHITELIST` 凭证隔离并受超时进程组清理约束。

### 内置安全 Hook
- **`ScanMcpInjection`**（默认启用，`PostToolUse`）：自动扫描所有 `mcp__*` 工具返回载荷中的常见 Prompt Injection 模式，发现可疑内容时向模型注入显式数据边界告警并记录审计。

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

- `decision`：
  - `continue`：放行默认流程；
  - `allow`：在非 L0 场景下批准 `Ask`；
  - `deny`：阻断执行并将 `reason` 作为结构化错误回灌模型；
  - `defer`：将本可能自动放行的调用降级回人工审批（适用于 `PreToolUse` 动态风控）。
- 退出码非 0、超时或输出非法 JSON 时，按 `[hooks] on_hook_error`（`continue` | `deny` | `abort`）处理并写入 `audit.log`。

---

## 3. 配置方式

在 `~/.minicoding/config.toml` 配置全局容错与超时：

```toml
[hooks]
on_hook_error = "continue"   # continue | deny | abort
default_timeout_sec = 30
```

在 `~/.minicoding/hooks.json` 或 `<workdir>/.minicoding/hooks.json` 中注册脚本 Hook（`<workdir>/.minicoding/` 受 C-23 写保护，Agent 无法静默修改）：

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
