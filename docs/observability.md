# 可观测性与审计

`minicoding-rs` 内置 Tracing（OpenTelemetry）、Metrics（Prometheus / OTel）与安全审计日志（`audit.log`）。业务 crate 仅依赖 `tracing`，不直接绑定 OTLP exporter；未配置 OTLP 端点时自动输出本地结构化日志。

---

## 1. Span 层级（`minicoding_core::otel`）

```text
session
└── turn
    ├── llm_call (model / input_tokens / output_tokens / cache_read_tokens / elapsed_ms / stop_reason)
    │   └── provider.retry (attempt / delay / reason → 实时广播 Event::LlmRetrying)
    ├── compress (phase / tokens_before / tokens_after / masked / summarized / truncated)
    ├── tool_call (tool.name / side_effect / parallel / call_id)
    │   ├── permission.check -> audit.record
    │   ├── hook.run
    │   ├── mcp.call / lsp.* / shell.bg_spawn
    │   └── subagent (ty / max_iters)
    ├── storage.append / storage.load
    ├── memory.load / memory.save
    └── checkpoint.capture / checkpoint.rewind
```

---

## 2. 指标、成本核算与运行日志

- **核心指标**：LLM Token 计数（`input` / `output` / `cached`）、Prompt Cache 命中率、LLM 调用延迟、工具调用次数与耗时、权限决策分布、压缩与熔断器状态（`sandbox` / `compress`）、活跃会话数、后台 Shell 计数与分类错误计数。
- **跨 Provider 统一输入口径**：`Usage.input_tokens` 统一表示本轮总输入（含 `cache_read` 与 `cache_write`），保证 OpenAI、OpenAI Responses 与 Anthropic 间的上下文校准、缓存命中率与费用口径一致。
- **子 Agent 成本冒泡**：`task.spawn` 将子 Agent 的 `SessionCostStats` 自动合并回父会话，实时反映在 `/cost`、`GET /sessions/{id}/cost` 与 `max_budget_usd` 护栏中。
- **HTTP 与 Web 暴露**：`minicoding-server` 在 `GET /metrics` 暴露 Prometheus 文本指标；Web 端侧滑「运行日志」面板按时间线回放 SSE 事件（关联 `call_id -> tool` 名称并展示 `llm_retrying` 退避记录）。

---

## 3. 安全审计日志（`~/.minicoding/audit.log`）

- **格式**：JSONL 追加写，文件权限 `0600`。
- **覆盖事件**：全部权限决策（含规则来源：L0 黑名单 / Hook / Auto 分类器 / `.minicoding/permissions.toml` / 持久化规则 / 交互审批）、上下文压缩、`/undo` / `/rewind` 与 Hook 协议异常。
- **脱敏**：所有审计记录与 Span 属性均经 C-04 脱敏，不含明文 API Key。

---

## 4. 本地接入 OTel + Jaeger + Prometheus + Grafana

仓库内置 Docker Compose 观测栈，详见 [`deploy/observability/README.md`](../deploy/observability/README.md)：

```bash
cd deploy/observability && docker compose up -d

# 通过标准 OTel 环境变量接入（无需改 config.toml）
OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318 minicoding --session
OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318 minicoding-server --bind 127.0.0.1:8080
```
