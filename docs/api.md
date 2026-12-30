# API 与接口参考

本文汇总 `minicoding-rs` 的核心数据模型、Trait 契约、嵌入式 Rust SDK、HTTP/SSE 控制面端点与编辑器协议入口。完整配置约束见 [`config.schema.json`](config.schema.json)。

---

## 1. 核心数据模型（`minicoding-core::model`）

```rust
pub enum Role { System, User, Assistant, Tool }

pub enum ContentBlock {
    Text { text: String },
    Thinking { thinking: String, signature: Option<String> }, // 推理链持久化
    Image { mime: String, data: String },                    // Base64 编码图片（单图 <= 4 MiB）
    ToolUse(ToolCall),
    ToolResult {
        call_id: ToolCallId,
        content: ToolContent,
        is_error: bool,
        metadata: ToolResultMeta, // elapsed / bytes / truncated / sandbox_denied
    },
}

pub enum Attachment {
    File(Utf8PathBuf),                        // 经 resolve_under + redact 保护，<= 128 KiB
    Image { data: Vec<u8>, mime: String },    // png/jpeg/webp/gif，<= 4 MiB（支持 Base64 序列化）
}

pub struct UserInput {
    pub text: String,
    pub attachments: Vec<Attachment>,
    pub context_hint: ContextHint,            // Question | Edit | Explore
}
```

### 用量与成本口径（`minicoding-core::provider`）
- `Usage { input_tokens, output_tokens, cache_read, cache_write }`：统一使用**总输入口径**（`input_tokens` 已包含 `cache_read` 与 `cache_write`）。
- `SessionCostStats`：累计 `llm_calls`、各 token 维度与 `total_cost_usd`，提供 `cache_hit_ratio_pct()` 与 `merge(&other)`（用于子 Agent 成本冒泡汇总至父会话）。
- `SubagentResult`：携带 `summary`、`artifacts`、`token_used`、`completed` 与 `cost_stats`。

---

## 2. 核心 Trait 契约（`minicoding-core`）

所有能力 Trait 定义在 `minicoding-core` 中，满足 `Send + Sync` 与 `dyn` 对象安全：

| Trait | 路径 | 关键方法 |
| :--- | :--- | :--- |
| `LlmProvider` | `core::provider` | `id()`, `capabilities()`, `tokenizer()`, `chat_stream(ChatRequest) -> BoxStream<Result<Delta, LlmError>>`, `count_tokens(&[Message])`, `supports_remote_compaction()` |
| `Tool` | `core::tool` | `name()`, `schema()`, `side_effect()`, `is_read_only()`, `execute(Value, &ToolContext)`, `output_schema()`, `render_output(&ToolResult)` |
| `ToolMiddleware` | `core::tool` | `handle(ToolCallRequest, ToolNext)`（溢出落盘、通过测试折叠、LSP 写后诊断） |
| `ContextManager` | `core::context` | `append`, `build_chat_request`, `snapshot`, `restore`, `calibrate`, `force_compress`, `compact_with_focus`, `compact_phase`, `context_breakdown_for_request`, `set_context_window` |
| `PermissionPolicy` | `core::policy` | `check(tool, input, &PermissionContext) -> Verdict`（`Allow` / `Deny` / `Ask`） |
| `PermissionPrompter` | `core::policy` | `prompt(PermissionPrompt) -> Decision` |
| `SandboxDriver` | `core::sandbox` | `id()`, `is_hardened()`, `apply(&SandboxPolicy, &mut Command)`, `post_spawn`, `spawn_sandboxed` |
| `Storage` / `AtomicSessionOutbox` | `core::storage` | 会话 CRUD、消息追加、`append_message_and_event`（SQLite 单事务原子写入） |
| `CheckpointStore` | `core::journal` | `capture`, `rewind`, `redo_rewind`, `diff_session`, `list`（独立 Shadow Git 检查点） |
| `Hook` / `HookRegistry` | `core::hooks` | `dispatch(HookInput, DispatchConfig) -> DispatchResult`（含 `Continue` / `Allow` / `Deny` / `Defer`） |

---

## 3. 嵌入式 Rust SDK（`minicoding-app::sdk`）

默认 fail-closed（仅注册只读工具 + `NonInteractivePrompter` 恒拒副作用）；需要写入或命令执行时显式启用副作用并注入审批回调：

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

并发多会话请创建多个 `Client` 实例；单会话内部可通过 `client.session_handle()` 获取 `SessionHandle` 执行取消、轮中纠偏或状态查询。

---

## 4. HTTP / SSE 服务接口（`minicoding serve`）

所有 API 路由默认受 Bearer Token（`Authorization: Bearer <token>`）与 `Host` 头 DNS Rebinding 守卫保护；仅 `/health` 免鉴权，仅 SSE 端点 `/sessions/{id}/events` 允许 `?token=` 查询参数。

### 4.1 会话与消息
| 方法与路径 | 说明 |
| :--- | :--- |
| `POST /sessions` | 创建会话（支持 `workdir`、`model`、`permission_mode`、`preset`、`confirm_danger` 等；拒绝非目录 `workdir`、跨源外部 `api_base`、含控制字符或超长模型名与 0 秒超时） |
| `GET /sessions` | 列出全部会话元数据（内存活跃会话 + SQLite 主库） |
| `GET /sessions/{id}` | 获取会话详情、消息快照、任务列表、`turn_running` 状态与压缩分割线锚点 |
| `DELETE /sessions/{id}` | 取消在跑 turn、关闭 Actor 并从 SQLite 主库原子删除会话 |
| `POST /sessions/{id}/messages` | 异步提交用户消息（返回 `202 Accepted`）：`{ text, attachments?, context_hint? }`（最多 4 附件，仅允许 png/jpeg/webp/gif 且单图 ≤ 4 MiB） |
| `GET /sessions/{id}/events` | SSE 事件流（支持 `Last-Event-ID` 游标恢复；含持久化恢复与实时重试倒计时事件） |
| `POST /sessions/{id}/cancel` | 即时取消当前运行中的 turn |

### 4.2 控制面接口（Control API）
| 方法与路径 | 说明 |
| :--- | :--- |
| `POST /sessions/{id}/steer` | 轮中实时纠偏：`{ text, attachments?, context_hint? }`（同 `/messages` 附件数量、MIME 与 4 MiB 校验） |
| `POST /sessions/{id}/compact` | 主动触发增量结构化压缩：`{ focus? }` |
| `GET /sessions/{id}/context` | 返回 `context_window`、`high_watermark`、`low_watermark`、`system_tokens`、`tools_tokens`、`history_tokens` |
| `POST /sessions/{id}/rewind` | 检查点回溯：`{ steps?, mode?: "code_only" \| "conversation_only" \| "both" }` |
| `POST /sessions/{id}/redo-rewind` | 撤销最近一次 `/rewind` |
| `GET /sessions/{id}/cost` | 返回累计 token、Prompt Cache 命中率与实时估算美元花费 |
| `POST /sessions/{id}/model` | 动态切换会话模型：`{ model }` |
| `POST /sessions/{id}/title` | 重命名并锁定会话标题：`{ title }`（冷会话免懒加载） |
| `POST /sessions/{id}/undo` | 撤销工作区文件改动（由 Shadow Git 独立检查点执行，覆盖 `fs.*` 与 `shell.run` 改动并跨重启持久） |
| `POST /sessions/{id}/permission-mode` | 切换 `plan` / `auto` / `default` / `bypass_permissions`（兼容旧别名 `accept_edits` 映射为 `auto`） |
| `GET /sessions/{id}/permissions/pending` | 查询待决权限请求（含脱敏红绿行级 Diff 预览与可用选项） |
| `POST /sessions/{id}/permissions/{pid}` | 提交审批决策（`allow` / `allow_always` / `{ deny }` / `{ deny_always }`） |

### 4.3 工作区浏览、配置探测与观测
| 方法与路径 | 说明 |
| :--- | :--- |
| `GET / POST /sessions/{id}/workspace` | 获取或原子切换会话工作目录（同步刷新沙箱与权限锚点） |
| `GET /sessions/{id}/workspace/list` | 列出工作区目录（单层，忽略构建目录与符号链接） |
| `GET /sessions/{id}/workspace/read` | 只读查看工作区文件（受路径沙箱、64 KiB 上限与 C-04 脱敏保护） |
| `GET /sessions/{id}/workspace/diff` | 获取会话工作区持久化差异（Shadow Git 检查点） |
| `GET /config` | 返回当前非敏感服务端配置与 `config_revision`（不含密钥） |
| `POST /config/probe-models` | 短超时（3s）探测同源或本机环回 OpenAI 兼容网关可用模型列表 |
| `GET /metrics` | Prometheus 文本格式指标 |
| `GET /health` | 健康检查 |

---

## 5. 编辑器协议入口

| 入口 | 启动方式 | 用途 |
| :--- | :--- | :--- |
| **ACP v1** | `minicoding serve --acp`（或 `minicoding acp`） | 面向编辑器（Zed / JetBrains）的标准 ACP v1 JSON-RPC over stdio 适配，支持 `initialize`、`session/new\|load\|list\|close\|delete\|set_title\|prompt\|cancel\|set_mode`、重载历史回放、工具 `locations` 跳转、`session/request_permission` 双向审批与 `elicitation/create` |
