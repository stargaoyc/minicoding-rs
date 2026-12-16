# RFC-0005: Flagship v2.3 Harness Excellence — 推理持久化、Responses API、角色路由、上下文保鲜与工程卫生升级方案

- **状态**: Implemented (`v2.3.0`)
- **许可证策略**: **保持 `AGPL-3.0-only` 不变**
- **范围约束**: **不缩减或移除多端形态矩阵**（保留 CLI / TUI / HTTP+SSE / Web / Desktop / NDJSON / ACP / LSP / Rust SDK 全部入口）
- **前置基线**: RFC-0004 v2.2（83 项架构与安全不变量 100%、`clippy::pedantic -D warnings` 0 告警、全量 Rust 测试 100% 通过）
- **目标版本**: `v2.3.0`

---

## 1. 目标与核心护栏

本方案系统性解决 v2.2 深度审计中识别出的 **全部遗留工程债、5 项 2026 前沿 Harness 设计与产品体验短板**，同时严守以下工程红线：

1. **`minicoding-core` 依赖白名单零扩张**：继续严格通过 `crates/minicoding-core/tests/architecture.rs`；
2. **向后兼容零破坏**：所有新增配置字段（`provider.roles`、`tools.profile`）、消息块（`ContentBlock::Thinking`）、HTTP 请求字段（`SendMessageBody.attachments` / `context_hint`）均带 `#[serde(default)]`，旧会话日志、旧 `config.toml` 与旧客户端零破坏兼容；
3. **安全基线零放松**：
   - `ProviderConfig.roles` 明文 `api_key` 必须经 `scrubbed_for_lkg` 剥离并支持 `env:VAR` 解析；
   - HTTP 多模态图片附件复用核心 4 MiB 上限与 MIME 白名单，文件附件严守 C-03 `resolve_under` 与 C-04 脱敏；
   - Windows Job Object 诚实维持 `is_hardened() = false`，新增作业级内存硬限额与 WSL2/Docker 探测引导，不虚标安全边界；
4. **全量门禁锁死**：新增 5 项自动化架构/安全/卫生不变量（`#84`–`#88`），每轨落盘后执行 `cargo fmt`、`cargo clippy --workspace --exclude minicoding-desktop --all-targets --all-features -- -D warnings`、`cargo test` 与 `pytest`。

---

## 2. 六大交付轨道详细设计

### Track A：Anthropic Thinking+Tools 解除互斥 & OpenAI Responses API 原生通道
1. **持久化 `ThinkingBlock`（解除 Anthropic Extended Thinking + Tools 互斥）**：
   - `crates/minicoding-core/src/model/message.rs`：`ContentBlock` 新增 `Thinking { thinking: String, #[serde(default, skip_serializing_if = "Option::is_none")] signature: Option<String> }`；
   - `crates/minicoding-core/src/provider/trait.rs`：`Delta` 新增 `ThinkingSignature(String)`；
   - `crates/minicoding-core/src/runtime/accumulator.rs`：`DeltaAccumulator` 同时收集 `Delta::Reasoning` 与 `Delta::ThinkingSignature`，在 `finalize()` 时若非空则将 `ContentBlock::Thinking { thinking, signature }` 置于 assistant `content` 首部（`Message::text()` 仍仅返回可见文本，不影响既有单测与展示）；
   - `crates/minicoding-providers/src/anthropic.rs`：
     - `parse_event` 解析 `signature_delta` 产出 `Delta::ThinkingSignature`；
     - `content_to_blocks` 对带 `signature` 的 `ContentBlock::Thinking` 输出 `{"type": "thinking", "thinking": ..., "signature": ...}`，确保 `thinking` 块始终位于 `text`/`tool_use` 之前；
     - 正式移除 `thinking_budget_tokens.is_some() && !req.tools.is_empty()` 的硬拒绝门控；
   - `crates/minicoding-providers/src/common/transform.rs`：`TransformConfig` 新增 `strip_thinking_blocks: bool`（对非 Anthropic 通道自动剥离 `ContentBlock::Thinking`，防止跨厂商切换时报错或泄露）。
2. **原生 OpenAI Responses API (`/v1/responses`) 与远端 Compaction**：
   - 新增 `crates/minicoding-providers/src/openai_responses.rs` 实现 `OpenAiResponsesProvider`（`PROVIDER_ID = "openai-responses"`）：
     - `supports_remote_compaction() -> true`；
     - 完整映射 `ChatRequest` 至 `/v1/responses` 请求体（`instructions`、`input` 数组含 `message`/`function_call`/`function_call_output`/`input_image`、扁平化 `tools`、`reasoning` 参数、`prompt_cache_key`、`truncation: "auto"`）；
     - 完整解析 Responses SSE 事件流（`response.output_text.delta`、`response.reasoning_summary_text.delta`、`response.output_item.added`、`response.function_call_arguments.delta`、`response.completed` 含 `usage.input_tokens_details.cached_tokens`）；
   - 在 `config.rs` / `docs/config.schema.json` / `sdk/provider_setup.rs` 注册 `"openai-responses"` 通道并补齐单元测试。

### Track B：模型-任务自动路由（`[provider.roles]`）& 工具集反膨胀（`ToolProfile`）
1. **角色化多模型路由全链路实接**：
   - `crates/minicoding-core/src/config.rs` & `docs/config.schema.json`：`ProviderConfig` 新增 `#[serde(default)] pub roles: HashMap<ModelRole, RoleProviderConfig>`（`kind`/`name`/`api_base`/`api_key`/`model`），`resolve_env_vars` 与 `scrubbed_for_lkg` 同步覆盖；
   - `crates/minicoding-app/src/sdk/provider_setup.rs`：新增 `build_role_router(kind, cfg, main_provider)`，将配置的各 `ModelRole` 装配进 `minicoding_providers::RoleRouter`；
   - 全链路消费：
     - `sdk/builder.rs` & `server/runtime_builder.rs`：`ModelRole::Summarizer` 优先作为 L2 压缩与会话摘要 provider（高于旧 `[provider.small]`）；
     - `sdk/subagent.rs`：`InProcessSubagentRunner` 支持可选 `RoleRouter`——`SubagentType::Explore` 自动路由至 `ModelRole::FastSearch`，`SubagentType::Plan` 自动路由至 `ModelRole::Planner`；
     - `cli/commands/review.rs`：`run_review_sensor` 在 CLI 未显式覆写模型时自动优先采用 `[provider.roles.reviewer]`。
2. **工具集“反膨胀”动态裁剪（`ToolProfile`）**：
   - `crates/minicoding-core/src/config.rs` & `tool/registry.rs`：定义 `ToolProfile::{Minimal, Standard, Full}`（默认 `Full` 零破坏兼容）：
     - `Minimal`：仅暴露最高信噪比 6 个核心工具（`fs.read`/`fs.edit`/`fs.multiedit`/`fs.write`/`fs.grep`/`shell.run`）；
     - `Standard`：在 `Minimal` 基础上增加 `fs.list`/`fs.glob`/`fs.delete`/`git.diff`/`git.apply`/`repo.map`/`spill.read`/`task.*`/`plan.exit`；
     - `Full`：全部已注册工具（含 `web.*`/`lsp.*`/`mcp__*`）；
   - `ToolRegistry::schemas_for_profile(profile)` 供 `ContextManagerImpl::build_chat_request` 按 `config.tools.profile` 裁剪每次下发给 LLM 的 `tools` 列表，减少 Schema 噪声与 Token 开销。

### Track C：检索新鲜度追踪（Stale Context Detection）与 L1 优先遮罩
- `crates/minicoding-core/src/context/engine/compress/mask.rs`：
  - 新增 `detect_stale_read_call_ids(messages)` 与两阶段 L1 遮罩：
    1. 沿时间线正向扫描，建立 `call_id -> (tool_name, normalized_path)` 映射；
    2. 识别所有修改/删除工作区文件的工具调用（`fs.write`/`fs.edit`/`fs.multiedit`/`fs.delete`/`git.apply`），记录每个路径最后一次被修改的消息下标；
    3. 对所有早于该修改下标的同路径 `fs.read` `ToolResult`（只要早于写操作，不受尾部保护窗口限制），优先折叠为 `[observation masked (stale: path modified in later turn): ...]`；
    4. 随后再按前缀时间顺序执行常规 L1 遮罩直至回落低水位；
  - 同步补充单元测试验证“读 → 改 → 压缩”场景下旧读结果被最先精准清理，最新修改与最新读取完整保留。

### Track D：HTTP/Web 多模态附件端到端打通 & 专业工程视觉升级
1. **HTTP 协议层支持多模态输入**：
   - `crates/minicoding-app/src/server/http.rs`：`SendMessageBody` 扩展 `#[serde(default)] attachments: Vec<Attachment>` 与 `#[serde(default)] context_hint: ContextHint`（严格校验附件数量 ≤ 4、图片总大小 ≤ 4 MiB 防 DoS）；
   - `crates/minicoding-app/src/server/session_mgr.rs`：新增 `send_user_input_boxed(mgr, sid, UserInput)` 并由 `send_message` 调用（保留旧 `send_message_boxed` 兼容签名）。
2. **Web 前端图片粘贴/上传 & 专业品牌视觉升级**：
   - `crates/minicoding-web/src/api/client.ts` & `hooks/useChat.ts`：`sendMessage` 支持可选 `attachments`；
   - `crates/minicoding-web/src/components/chat/ChatInput.tsx`：支持剪贴板粘贴图片或点击附件按钮选择图片（客户端限制 ≤ 4 MiB 并预览缩略标签，随消息以 `Attachment::Image` 字节数组提交）；
   - 将 `AnimeBackground.tsx` 替换为克制专业的 `GridBackground.tsx`（极简微网格暗色工程背景），清理 `.anime-glow` 命名与二次元文案，强化“Security-First & Embeddable Rust Agent Harness”专业心智。

### Track E：Windows 沙箱加固、智能 `init`、可复现消融 Benchmark 与 God File / Hygiene 治理
1. **Windows 沙箱内存限额 + 容器沙箱探测**：
   - `crates/minicoding-sandbox/src/windows.rs`：在 `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` 中开启 `JOB_OBJECT_LIMIT_JOB_MEMORY`（4 GiB 硬上限，防止失控编译/恶意脚本耗尽宿主机内存）；
   - `crates/minicoding-app/src/cli/commands/doctor.rs`：在 Windows 下自动探测 `wsl` / `docker` 可用性并输出可执行的容器化 `--sandbox external-sandbox` 建议。
2. **无感安全开箱体验（`minicoding init` 智能探测 + 精简核心配置）**：
   - `crates/minicoding-app/src/cli/commands/init.rs`：自动探测工作区项目栈（`Cargo.toml` / `package.json` / `pyproject.toml` / `go.mod`），自动预填 `[verify] command` 与对应技术栈的 `AGENTS.md`；将 `config.toml` 重组为“3 项核心配置（Provider / Model / Verify）”在前、高级参数注释折叠在后的极简结构。
3. **可复现消融 Benchmark 脚本（`eval/ablation.py`）**：
   - 新增 `eval/ablation.py`（支持 `--dry-run` / `--real` 对比 `baseline` vs. `v2-full`），汇总各组通过率、平均步数、Cache 命中率与美元成本并输出 Markdown 消融表；更新 `eval/README.md` 与 `README.md`。
4. **God Files 测试拆分与非测试 `unwrap()`/`expect()` 压降**：
   - 将 Top God Files（`policy/engine/builtin.rs`、`providers/anthropic.rs`、`providers/openai.rs`、`context/engine/manager.rs`、`server/http.rs`）中超长内联 `#[cfg(test)] mod tests` 拆分至独立 `*_tests.rs` 子文件（生产代码路径与全部门禁零破坏），大幅压降 `god_files_gt_1000_loc` 与最大文件行数；
   - 清理非测试代码中的冗余 `.unwrap()` / `.expect()`，显著降低 `non_test_unwrap_expect_calls`。

### Track F：新增自动化架构门禁（`#84`–`#88`）与全仓终验
- `#84`：`anthropic_thinking_block_and_openai_responses_api`
- `#85`：`role_router_config_and_tool_profile_wired`
- `#86`：`stale_context_read_detection_and_priority_mask`
- `#87`：`http_web_multimodal_and_professional_branding`
- `#88`：`windows_job_memory_limit_smart_init_ablation_and_hygiene`
