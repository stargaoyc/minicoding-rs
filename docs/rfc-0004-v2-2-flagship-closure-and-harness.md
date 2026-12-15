# RFC-0004: Flagship v2.2 全链路收口、Outer Harness 演进与产品级体验升级方案

- **状态**: Approved & In Progress
- **许可证策略**: **保持 `AGPL-3.0-only` 不变**（遵循项目既定开源许可声明，不作变更）
- **前置基线**: RFC-0002（7+1 Crate 物理收敛 + 纯 Rust Shell AST + Per-Session Actor）+ RFC-0003（正交 V2 压缩管道 + Hashline 编辑 + Mid-Turn Steering + Shadow Git `/rewind` + Agent LSP Client + `repo.map` + SQLite Outbox 原语 + Verification Gate + `ProviderTransform` + `FallbackProvider` + TOML Recipes）
- **目标版本**: `v2.2.0`

---

## 1. 审计问题全景与收敛原则

针对上一轮全仓深审发现的 **全部技术断层、隐藏工程暗坑与产品设计短板**（除开源许可证保持不变外），本方案划分为 **5 个可独立实编、独立验收的交付轨道（Track 1 – Track 5）**：

### 严格架构与安全护栏（开工前核验）
1. **保持 `minicoding-core` 依赖白名单 100% 不变**：不新增任何外部 crate（包括 `base64`——图片附件采用 ~25 行纯 Rust RFC 4648 编码器），严守 `crates/minicoding-core/tests/architecture.rs`；
2. **向后兼容零破坏**：`StorageBackend::Default` 保持 `Jsonl` 以保护既有会话与集成测试；新用户经 `minicoding init` 默认写入 `backend = "sqlite"`，旧用户支持零损迁移；
3. **安全红线零放松**：
   - `Attachment::File` 严守 C-03 `resolve_under(&workdir)` 与 C-04 敏感文件脱敏；
   - `Attachment::Image` 严格校验 MIME 白名单（`image/png`/`image/jpeg`/`image/webp`/`image/gif`）与单张体积上限（4 MiB，C-07）；
   - `WorktreeSubagentRunner` 的 `.minicoding/worktree-setup` 钩子强制过 Shell AST L0 黑名单 + `SAFE_ENV_WHITELIST` 凭证剥离 + 超时约束（30s）；
   - `ProviderConfig.fallbacks` 明文 `api_key` 经 `scrubbed_for_lkg` 剥离、支持 `env:VAR` 解析。
4. **门禁持续锁定**：每完成一个 Track 立即执行 `cargo fmt` + `cargo clippy --all-targets --all-features -- -D warnings` + `cargo test --workspace --exclude minicoding-desktop --all-features` + `pytest eval/test_arch_invariants.py`，保持 AI 补丁日记注释 = 0、架构与安全不变量 100%。

---

## 2. 五大交付轨道详细设计

### Track 1：全链路“建成未通车”闭环与编译/测试 100% 飘绿（即时收口）
1. **三轴 Compaction 完整接通**：
   - `ContextManager` trait 新增 `compact_phase(phase: CompactionPhase, focus: Option<String>)`；
   - `ContextManagerImpl` 实接 `compress_with_options(phase, focus.as_deref())`；
   - `Runtime::run_turn` 在 `iter > 0` 紧急压缩走 `CompactionPhase::MidTurn`，`Runtime::set_model` 切向更小窗口模型时支持 `CompactionPhase::ModelSwitch` 预压缩。
2. **`[[provider.fallbacks]]` → `FallbackProvider` 全端实接**：
   - `ProviderConfig` 新增 `#[serde(default)] pub fallbacks: Vec<FallbackProviderConfig>`（`kind` / `name` / `api_base` / `api_key` / `model`）；
   - `resolve_env_vars`、`scrubbed_for_lkg`、`config_json_schema()`、`docs/config.schema.json`、`minicoding-desktop/src/config.rs` 同步更新；
   - `sdk/provider_setup.rs::build_main_provider` 与 `server/runtime_builder.rs` 共用统一入口，配置 `fallbacks` 时自动包裹 `FallbackProvider`（冷却 60s，429/5xx 自动切换）。
3. **SQLite 原子事务 Outbox 实接 `Runtime`**：
   - 在 `minicoding-core/src/storage/` 定义可选 trait `AtomicSessionOutbox`（`append_message_and_event_atomic`），`RuntimeBuilder` 注入可选 `outbox: Option<Arc<dyn AtomicSessionOutbox>>`；
   - `SqliteStore` 实现 `AtomicSessionOutbox`，`StorageBundle::atomic_outbox()` 在 SQLite 后端下返回 `Some(...)` 并经 SDK/Server 注入 `Runtime`；
   - `Runtime` 持久化消息 + `MessageAppended` 事件时优先走单事务原子写入，严格在事务提交成功后发射 `EventBus::emit`（对应 OpenCode `Database.effect` 语义）。

### Track 2：动态模型目录、实时成本/预算硬护栏与多模态附件管道
1. **内置动态模型目录（`crates/minicoding-core/src/provider/catalog.rs`）**：
   - 覆盖主流模型家族（OpenAI `gpt-4o`/`gpt-4o-mini`/`gpt-5`/`o3`/`o4-mini`、Anthropic `claude-3-5-*`/`claude-3-7-*`/`claude-sonnet-4*`/`claude-opus-4*`、DeepSeek `deepseek-chat`/`deepseek-reasoner`、Gemini `gemini-2.5-*`、Qwen `qwen3-*`、Ollama 默认），声明精确 `context_window`、`max_output` 与每百万 token 价格（`input` / `output` / `cache_read` / `cache_write`）；
   - 支持可选 `~/.minicoding/models.json` 本地覆盖与 `MINICODING_CONTEXT_WINDOW` 环境变量最高优先级覆盖；
   - `OpenAiProvider` / `AnthropicProvider` / `OllamaProvider` 改由目录动态解析模型窗口而非写死 128K/200K。
2. **实时花费追踪与预算硬护栏（`/cost` & `max_budget_usd`）**：
   - `Runtime` 维护 `SessionCostStats`（累计 `input_tokens` / `output_tokens` / `cache_read_tokens` / `cost_usd` / `cache_hit_ratio_pct`），同步投影至 `SessionStatus`；
   - `RuntimeConfig.context` 新增 `max_budget_usd: Option<f64>`（`minicoding exec --max-budget-usd` 支持覆盖）；超预算时 fail-closed 终止新推理步并提示原因；
   - `SlashCommand` 新增 `/cost`（CLI / TUI / Actor 全端接线）。
3. **打通 `UserInput.attachments` 与 `context_hint` 多模态管道（`rt.rs`）**：
   - 移除 `rt.rs` 中静默丢弃附件的告警；
   - `Attachment::Image` 经 MIME 白名单与 4 MiB 上限校验后，以零依赖纯 Rust Base64 编码生成 `ContentBlock::Image { mime, data }` 随 `Role::User` 发送至 Vision 模型；
   - `Attachment::File` 经 C-03 `resolve_under(&workdir)` 与 C-04 敏感文件脱敏后注入 `<file_attachment path="...">` 文本块；
   - `ContextHint::{Edit, Explore}` 附加紧凑意图标签。

### Track 3：Outer Harness 闭环（独立 Review Sensor + Worktree Setup Hook）
1. **独立上下文 Code Review Sensor**：
   - `VerifyConfig` 新增 `review_diff: bool`（默认 `false`，`minicoding exec --review` 可开启）与独立 CLI 子命令 `minicoding review [--base <ref>]`；
   - 在全新隔离上下文中读取工作区 `git diff`（受字节上限与 C-04 脱敏约束），由只读审查提示模板输出结构化缺陷清单（严重度 / 文件行号 / 根因 / 修复建议），将“写代码”与“审代码”彻底解耦。
2. **Worktree 隔离环境自动初始化钩子（`crates/minicoding-tools/src/worktree.rs`）**：
   - 创建子 Agent worktree 后，若工作区存在受控初始化脚本（`.minicoding/worktree-setup.sh` / `.minicoding/worktree-setup.ps1`）且通过显式开关 `allow_setup_hook` + Shell AST 黑名单审查，则以 `SAFE_ENV_WHITELIST` 与 30s 超时执行（如软链依赖缓存、复制 `.env.example`），失败仅告警降级不阻断主流程。

### Track 4：产品级开箱体验、信任可视化与 Web/HTTP 协议补齐
1. **30 秒开箱向导（`minicoding init`）**：
   - 新增 `crates/minicoding-app/src/cli/commands/init.rs` 与 `Command::Init`；
   - 自动探测环境变量 API Key（`ANTHROPIC_API_KEY` / `OPENAI_API_KEY` / `DEEPSEEK_API_KEY`）或本机 Ollama 服务；
   - 以 `0600` 权限生成规范 `~/.minicoding/config.toml`（写入 `env:VAR` 凭证引用、`[storage] backend = "sqlite"`、V2 压缩默认参数）与可选项目 `AGENTS.md` 骨架（已存在时不覆盖，支持 `--yes` 非交互）。
2. **权限审批彩色行级 Diff 预览 + TUI 状态栏信任指标**：
   - `PermissionPrompt` 新增 `#[serde(default, skip_serializing_if = "Option::is_none")] pub preview: Option<String>`；
   - `Runtime` 在为 `fs.edit` / `fs.write` / `fs.multiedit` 发起 `Ask` 前，基于当前磁盘内容生成紧凑红绿行级 Diff 预览（最多 24 行，经 C-04 脱敏）；
   - `InteractivePrompter`（CLI ANSI 红绿着色）与 TUI `render_permission_popup`（动态高度 + 红绿着色 `Span`）直接展示 Diff 预览，彻底消除“盲点 Allow”；
   - TUI 顶部状态栏与 `/status` 实时展示 **Cache Hit %**、**累计 USD 费用**、**检查点栈深度**。
3. **HTTP Server 与 `minicoding-web` 全特性对齐**：
   - `server/http.rs` 新增：
     - `POST /sessions/{id}/compact`
     - `GET /sessions/{id}/context`
     - `POST /sessions/{id}/rewind`
     - `POST /sessions/{id}/redo-rewind`
     - `GET /sessions/{id}/cost`
   - `crates/minicoding-web/src/api/client.ts` 同步封装 `steerSession` / `compactSession` / `getContextBreakdown` / `rewindSession` / `redoRewindSession` / `getSessionCost`，并在对话工具栏挂载轻量操作按钮与状态指示。

### Track 5：核心上帝文件瘦身、真实多维 Benchmark 扩容与文档产品定位升级
1. **核心上帝文件结构性拆解（不破坏既有门禁路径）**：
   - 将 `runtime/rt.rs` 中的 Verification Gate / Steering / Attachment 解析拆至 `runtime/harness.rs`；
   - 将 `server/http.rs` 中新增的控制面端点（`steer`/`compact`/`context`/`rewind`/`cost`）独立至 `server/control_api.rs`；
   - 将 `policy/engine/builtin.rs` 中的单元测试或纯文本规则辅助适度归整，持续压降单文件行数。
2. **修复并扩容真实 Benchmark 评估套件（`eval/`）**：
   - 修复 `eval/runner.py` 中旧 crate 名 `minicoding-cli` → `minicoding-app --bin minicoding` 及 Windows `.exe` 兼容；
   - 升级 `eval/metrics.py` 同时支持 JSONL 与 SQLite 会话读取，并输出 `input_tokens` / `cache_read_tokens` / `cache_hit_pct` / `cost_usd`；
   - 在 `eval/tasks/` 新增 4 个高区分度真实工程任务（共 8 个任务，覆盖 Hashline 多处编辑、编译器诊断自修、多文件结构体字段重构、回归缺陷定位与测试补齐），同步更新 `eval/README.md` 与 `eval/test_arch_invariants.py`。
3. **明确产品定位（`README.md`）**：
   - 清晰界定 **Tier-1 主战场（CLI / TUI 终端 Agent + Headless `exec`/Recipes/Verification Gate 自治引擎）** 与 **薄协议适配层（HTTP/SSE/Web/Desktop/ACP/LSP）**，更新所有过期特性描述（正交 V2 压缩、Hashline、Shadow Git `/rewind`、LSP Client、`repo.map`、SQLite WAL、`/cost`、`minicoding init`）。

---

## 3. 新增自动化架构与安全门禁（#77 – #82）

- `#77`：`compaction_phase_and_fallback_provider_wired`（`compact_phase`、`MidTurn`/`ModelSwitch`、`ProviderConfig.fallbacks` LKG 脱敏与 `FallbackProvider` 实接）
- `#78`：`sqlite_atomic_outbox_wired_in_runtime`（`AtomicSessionOutbox` trait + `SqliteStore` 实接 + `Runtime` 事务后广播）
- `#79`：`model_catalog_cost_budget_and_multimodal_input`（动态模型目录 + `/cost` + `max_budget_usd` 护栏 + `UserInput.attachments` 多模态管道）
- `#80`：`outer_harness_review_sensor_and_worktree_hook`（独立 `minicoding review` / `review_diff` 审查传感器 + 受控 worktree setup 钩子）
- `#81`：`onboarding_init_diff_preview_and_web_control_api`（`minicoding init` + 权限红绿 Diff 预览 + TUI 成本/缓存状态 + HTTP/Web 控制面补齐）
- `#82`：`eval_runner_modernized_and_expanded_benchmarks`（`eval/runner.py` 适配 `minicoding-app` + 8 个真实评估任务 + SQLite/缓存指标提取）
