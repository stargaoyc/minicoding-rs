# API 与接口参考

本文汇总 `minicoding-rs` 的核心 Trait、关键数据结构、Rust 嵌入 SDK、HTTP/SSE 控制面端点与多协议入口。完整配置项约束见 [`config.schema.json`](config.schema.json)。

---

## 1. 核心数据模型（`minicoding-core::model`）

```rust
pub enum Role { System, User, Assistant, Tool }

pub enum ContentBlock {
    Text { text: String },
    Thinking { thinking: String, signature: Option<String> }, // Anthropic / 推理链持久化
    Image { mime: String, data: String },                    // 传输态 Base64（单图 <= 4 MiB）
    ToolUse(ToolCall),
    ToolResult {
        call_id: ToolCallId,
        content: ToolContent,
        is_error: bool,
        metadata: ToolResultMeta, // 含 elapsed / bytes / truncated / sandbox_denied
    },
}

pub enum Attachment {
    File(Utf8PathBuf),                        // 经 resolve_under + redact 保护，<= 128 KiB
    Image { data: Vec<u8>, mime: String },    // png/jpeg/webp/gif，<= 4 MiB
}

pub struct UserInput {
    pub text: String,
    pub attachments: Vec<Attachment>,
    pub context_hint: ContextHint,            // Question | Edit | Explore
}
```

### 用量与成本口径（`minicoding-core::provider`）
- `Usage { input_tokens, output_tokens, cache_read, cache_write }`：跨 Provider 统一使用**总输入口径**（`input_tokens` 已包含 `cache_read` 与 `cache_write`；Anthropic 适配器在解析时自动折算）。
- `SessionCostStats`：累计 `llm_calls`、各 token 维度与 `total_cost_usd`，提供 `cache_hit_ratio_pct()` 与 `merge(&other)`（用于将子 Agent 成本冒泡汇总至父会话）。
- `SubagentResult`：携带 `summary`、`artifacts`、`token_used`、`completed` 与 `cost_stats`。

---

## 2. 核心 Trait 契约（`minicoding-core`）

所有能力 Trait 定义在 `minicoding-core` 中，满足 `Send + Sync` 与 `dyn` 对象安全：

| Trait | 路径 | 关键方法 |
| :--- | :--- | :--- |
| `LlmProvider` | `core::provider` | `id()`, `capabilities()`, `tokenizer()`, `chat_stream(ChatRequest) -> BoxStream<Result<Delta, LlmError>>`, `count_tokens(&[Message])`, `supports_remote_compaction()` |
| `Tool` | `core::tool` | `name()`, `schema()`, `side_effect()`, `is_read_only()`, `execute(Value, &ToolContext)`, `output_schema()`, `render_output(&ToolResult)` |
| `ToolMiddleware` | `core::tool` | `handle(ToolCallRequest, ToolNext)`（用于溢出落盘、Silent-Success 折叠、LSP 写后诊断） |
| `ContextManager` | `core::context` | `append`, `build_chat_request`, `snapshot`, `restore`, `calibrate`, `force_compress`, `compact_with_focus`, `compact_phase`, `context_breakdown_for_profile`, `set_context_window` |
| `PermissionPolicy` | `core::policy` | `check(tool, input, &PermissionContext) -> Verdict` (`Allow` / `Deny` / `Ask`) |
| `PermissionPrompter` | `core::policy` | `prompt(&PermissionPrompt) -> Decision` |
| `SandboxDriver` | `core::sandbox` | `name()`, `is_hardened()`, `apply(&mut Command, &SandboxPolicy)` |
| `Storage` / `AtomicSessionOutbox` | `core::storage` | 会话 CRUD、消息追加、`append_message_and_event_atomic`（SQLite 单事务原子写入） |
| `CheckpointStore` | `core::journal` | `capture_turn`, `rewind`, `redo_rewind`, `list`（独立 Shadow Git 检查点） |
| `Hook` / `HookRegistry` | `core::hooks` | `dispatch(HookInput, DispatchConfig) -> DispatchResult` |

---

## 3. Rust 嵌入 SDK（`minicoding-app::sdk`）

默认 fail-closed（仅注册只读工具 + `NonInteractivePrompter` 恒拒副作用）；如需写入或命令执行，显式启用副作用并注入审批回调：

```rust
use minicoding_app::Client;
use minicoding_core::policy::Decision;
use minicoding_providers::OpenAiProvider;
use std::sync::Arc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let provider = Arc::new(OpenAiProvider::new(
        "https://api.openai.com/v1",
        std::env::var("OPENAI_API_KEY")?,
        "gpt-4o-mini",
    )?);

    let client = Client::builder()
        .provider(provider)
        .workdir(".")
        .enable_side_effects()
        .permission_callback(|prompt| {
            eprintln!("[approve?] {} — {}", prompt.tool, prompt.summary);
            Decision::Allow
        })
        .build()?;

    let answer = client.ask("总结该仓库的核心模块结构").await?;
    println!("{answer}");
    Ok(())
}
```

- 并发多会话请创建多个 `Client` 实例；单会话内部可通过 `client.session_handle()` 获取 `SessionHandle` 执行取消、轮中纠偏或状态查询。

---

## 4. HTTP / SSE Server API（`minicoding-server`）

所有 API 路由默认受 **Bearer Token**（`Authorization: Bearer <token>`）与 **`Host` 头 DNS Rebinding 守卫**保护；仅 `/health` 免鉴权，仅 SSE 端点 `/sessions/{id}/events` 允许 `?token=` 查询参数。

### 4.1 会话与消息
| 方法与路径 | 说明 |
| :--- | :--- |
| `POST /sessions` | 创建会话（支持 `workdir`、`model`、`preset`、`confirm_danger` 等） |
| `GET /sessions` | 列出全部会话元数据 |
| `GET /sessions/{id}` | 获取会话详情与消息列表 |
| `DELETE /sessions/{id}` | 关闭 Actor 并删除会话 |
| `POST /sessions/{id}/messages` | 提交用户消息：`{ text, attachments?, context_hint? }`（最多 4 附件，单图 ≤ 4 MiB） |
| `GET /sessions/{id}/events` | SSE 事件流（支持 `Last-Event-ID` / `?after_seq=` 断线游标恢复；游标落后时下发 `RehydrateRequired`） |
| `POST /sessions/{id}/cancel` | 即时取消当前运行中的 turn |

### 4.2 高级控制面（Control API）
| 方法与路径 | 说明 |
| :--- | :--- |
| `POST /sessions/{id}/steer` | 轮中实时纠偏：`{ text }` |
| `POST /sessions/{id}/compact` | 主动触发 V2 结构化压缩：`{ focus? }` |
| `GET /sessions/{id}/context` | 返回 `context_window`、`high_watermark`、`low_watermark`、`system_tokens`、`tools_tokens`、`history_tokens`（与 `tools.profile` 对齐） |
| `POST /sessions/{id}/rewind` | Shadow Git 检查点回溯：`{ steps?, mode?: "code_only" \| "conversation_only" \| "both" }` |
| `POST /sessions/{id}/redo-rewind` | 撤销最近一次 `/rewind` |
| `GET /sessions/{id}/cost` | 返回累计 token、Prompt Cache 命中率与实时估算美元花费 |
| `POST /sessions/{id}/undo` | 撤销内存 `FileChangeJournal` 文件修改 |
| `POST /sessions/{id}/permission-mode` | 切换 `default` / `accept_edits` / `plan` / `bypass_permissions` |
| `GET /sessions/{id}/permissions/pending` | 查询待决权限请求（含红绿 Diff 预览） |
| `POST /sessions/{id}/permissions/{pid}` | 提交审批决策（`allow_once` / `allow_always` / `deny_once` / `deny_always`） |

### 4.3 工作区浏览与观测
| 方法与路径 | 说明 |
| :--- | :--- |
| `GET / POST /sessions/{id}/workspace` | 获取或原子切换会话工作目录（同步刷新沙箱与权限锚点） |
| `GET /sessions/{id}/workspace/list` | 列出工作区目录 |
| `GET /sessions/{id}/workspace/read` | 只读查看工作区文件（受路径沙箱与脱敏保护） |
| `GET /sessions/{id}/workspace/diff` | 获取工作区 git diff |
| `GET /config` | 返回当前非敏感服务端配置（不含密钥） |
| `GET /metrics` | Prometheus 文本格式指标 |
| `GET /health` | 健康检查 |

---

## 5. 其他协议入口

| 入口 | 启动方式 | 用途 |
| :--- | :--- | :--- |
| **NDJSON** | `minicoding serve --mode ndjson` | 面向外部编排器/脚本的 stdio 换行分隔 JSON-RPC 流 |
| **ACP** | `minicoding serve --mode acp` | 面向编辑器与 IDE 扩展的 Agent Client Protocol 适配 |
| **LSP Server** | `minicoding serve --mode lsp`（`lsp` feature） | 编辑器内嵌代码操作与诊断交互 |
| **MCP Server** | `minicoding serve --as-mcp-server`（`mcp` feature） | 将 `minicoding` 工具集通过 stdio 暴露给其他 MCP Client（强制经 `BuiltinPolicy` 与审计） |
