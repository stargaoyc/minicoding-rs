//! 工作区切换（自 `rt.rs` 抽出；见 `docs/security.md`）。
//!
//! `switch_workdir` 是唯一在工具执行链之外改变副作用作用域的入口，
//! 独立成文以隔离其"校验 → 弹窗 → 审计 → 生效"的完整因果链。

use super::Event;
use super::rt::Runtime;
use crate::model::RuntimeError;
use crate::policy::{Decision, PermissionPrompt};
use camino::Utf8PathBuf;

/// 校验并规范化工作区切换目标（必须为绝对路径且真实存在为 UTF-8 目录）。
async fn validate_switch_target(target: &Utf8PathBuf) -> Result<Utf8PathBuf, RuntimeError> {
    if !target.is_absolute() {
        return Err(RuntimeError::Permission(
            "workspace.switch: 目标路径必须是绝对路径".to_string(),
        ));
    }
    let canonical = tokio::fs::canonicalize(target).await.map_err(|e| {
        RuntimeError::Permission(format!(
            "workspace.switch: 目标目录不存在或不可访问 `{target}`: {e}"
        ))
    })?;
    let meta = tokio::fs::metadata(&canonical).await.map_err(|e| {
        RuntimeError::Permission(format!(
            "workspace.switch: 无法读取目标目录 `{target}`: {e}"
        ))
    })?;
    if !meta.is_dir() {
        return Err(RuntimeError::Permission(format!(
            "workspace.switch: 目标不是目录 `{target}`"
        )));
    }
    Utf8PathBuf::from_path_buf(canonical).map_err(|_| {
        RuntimeError::Permission(format!("workspace.switch: 目标路径非 UTF-8 `{target}`"))
    })
}

impl Runtime {
    /// 切换工作目录（工作区切换，需用户显式批准，Ask 级权限）。
    ///
    /// 流程（与副作用工具权限路径一致，见 `docs/security.md`）：
    /// 1. 校验 `target` 为绝对路径 + 目标**真实存在且是目录**（`canonicalize`）——
    ///    校验在弹权限窗前完成，目录不存在/不可访问时立即报错（避免用户等待
    ///    审批后才在后续浏览中到处 404）；
    /// 2. 构造 `PermissionPrompt`（`tool: "workspace.switch"`，`Risk::Medium`，
    ///    仅 `AllowOnce`/`DenyOnce`——不允许 `AllowAlways`，切换必须逐次确认）；
    /// 3. 广播 `Event::PermissionRequested`（SSE 推送到前端弹窗，复用权限
    ///    弹窗机制）→ `prompter.prompt` 等待决策；
    /// 4. 广播 + 持久化 `Event::PermissionResolved`，落 `audit.log`（C-01 语义：
    ///    工作区切换改变后续所有副作用工具的作用范围，等同副作用决策）；
    /// 5. `Allow` → 更新 `workdir` 为 canonicalize 后的规范化路径（后续工具调用
    ///    自动生效，C-03 跟随新 root）；`Deny` → 保持原目录。
    ///
    /// 调用方（HTTP `POST /sessions/{id}/workspace`）应在持有 turn 锁时调用，
    /// 避免与进行中的 turn 交错（本方法在 Runtime 内不自行加锁）。
    ///
    /// # Errors
    /// `target` 非绝对路径、目录不存在或不可访问时返回 `RuntimeError::Permission`；
    /// 存储持久化失败时返回 `RuntimeError::Storage`。
    ///
    /// # Returns
    /// `true` = 切换成功；`false` = 用户拒绝。
    pub async fn switch_workdir(&self, target: &Utf8PathBuf) -> Result<bool, RuntimeError> {
        let canonical = validate_switch_target(target).await?;
        // 权限弹窗展示 canonical 后的路径（剥离控制字符防摘要伪造）
        let target_display: String = canonical
            .as_str()
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();

        let prompt = PermissionPrompt {
            id: format!("ws-{}", ulid::Ulid::new()),
            tool: "workspace.switch".to_string(),
            summary: format!("切换工作区到 {target_display}"),
            risk: crate::policy::Risk::Medium,
            options: vec![
                crate::policy::PromptOption::AllowOnce,
                crate::policy::PromptOption::DenyOnce,
            ],
            preview: None,
        };

        self.events.emit(Event::PermissionRequested {
            id: prompt.id.clone(),
            tool: prompt.tool.clone(),
            summary: prompt.summary.clone(),
            risk: prompt.risk,
            options: prompt.options.clone(),
        });
        let raw_decision = tokio::select! {
            () = self.root_cancel_token.cancelled() => Decision::Deny("session shutting down".to_string()),
            d = self.prompter.prompt(prompt.clone()) => d,
        };
        // `workspace.switch` 仅提供一次性选项；若外部前端回传 Always 变体，强制折叠为一次性决策再落事件与审计。
        let decision = match raw_decision {
            Decision::AllowAlways => {
                tracing::warn!(
                    "workspace.switch received unoffered AllowAlways; collapsed to Allow"
                );
                Decision::Allow
            }
            Decision::DenyAlways(reason) => {
                tracing::warn!("workspace.switch received unoffered DenyAlways; collapsed to Deny");
                Decision::Deny(reason)
            }
            other => other,
        };
        let prompt_id = prompt.id.clone();
        let event = Event::PermissionResolved {
            id: prompt_id.clone(),
            decision: decision.clone(),
        };
        self.persist_event(&event).await;
        self.events.emit(event);
        self.record_permission_audit("workspace.switch", &decision, Some(prompt_id), None)
            .await;

        match decision {
            Decision::Allow | Decision::AllowAlways => {
                // Atomically swap WorkspaceSnapshot (workdir + sandbox_policy) and sync all anchors.
                {
                    let mut ws = self
                        .workspace
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let next = ws.with_workdir(canonical.clone());
                    debug_assert_eq!(next.workdir, canonical);
                    *ws = next;
                }
                if let Some(persist) = &self.policy_persist {
                    persist.set_workdir(canonical.clone());
                }
                self.ctx.set_workdir_hint_async(canonical.clone()).await;
                self.skill_store.set_workdir(&canonical);
                tracing::info!(
                    session = %self.session.id,
                    workdir = %canonical,
                    "workspace switched (WorkspaceSnapshot + sandbox_policy + all anchors synchronized)"
                );
                Ok(true)
            }
            Decision::Deny(reason) | Decision::DenyAlways(reason) => {
                tracing::info!(
                    session = %self.session.id,
                    reason = %reason,
                    "workspace switch denied"
                );
                Ok(false)
            }
        }
    }
}
