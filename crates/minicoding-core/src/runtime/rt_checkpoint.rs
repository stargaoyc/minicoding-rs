//! `Runtime` 检查点、上下文透视与工作区回滚子模块（RFC-0010 Wave 2，自 `rt.rs` 拆分）。

use crate::model::RuntimeError;
use crate::runtime::Runtime;
use crate::runtime::rt::RedoKind;

impl Runtime {
    /// 主动触发正交 V2 结构化压缩（`/compact [focus]`）。
    ///
    /// # Errors
    /// 压缩管道或熔断器报错时返回 `RuntimeError`。
    pub async fn compact_context(
        &self,
        focus: Option<String>,
    ) -> Result<crate::context::CompactionSummary, RuntimeError> {
        let summary = self.ctx.compact_with_focus(focus).await?;
        if summary.summarized_count > 0 || summary.truncated_count > 0 {
            self.persist_snapshot_now().await;
        }
        Ok(summary)
    }

    /// 返回最近一次 L2/L3 压缩覆盖到的最后一条原始消息 ID（供 Web UI 渲染上下文压缩分割线）。
    #[must_use]
    pub fn compacted_through_message_id(&self) -> Option<String> {
        self.ctx.compacted_through_message_id()
    }

    /// 恢复快照中持久化的压缩分割线锚点 ID（跨重启/驱逐保持 Web UI 视觉分割线不丢失）。
    pub fn set_compacted_through_message_id(&self, id: Option<String>) {
        self.ctx.set_compacted_through_message_id(id);
    }

    /// 获取当前上下文各部分 token 占用透视（`/context`，与 `config.tools.profile` 与 `deferred_tools` 实际下发口径一致）。
    #[must_use]
    pub async fn context_breakdown(&self) -> crate::context::ContextBreakdown {
        let (profile, deferred_tools) = {
            let cfg = self
                .config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (cfg.tools.profile, cfg.tools.deferred_tools)
        };
        self.ctx
            .context_breakdown_for_request(&self.tools, profile, deferred_tools)
            .await
    }

    /// 尝试按独立对话锚点执行 `RewindMode::ConversationOnly` 回溯；
    /// 若无有效锚点且发生过 L2/L3 压缩则返回错误，防止误回退至压缩前过期消息计数。
    async fn try_rewind_conversation_anchor(
        &self,
        steps: usize,
    ) -> Result<Option<crate::journal::RewindReport>, RuntimeError> {
        let current_snap = self.ctx.snapshot().await;
        let current_len = current_snap.messages.len();
        let popped_anchors = {
            let mut anchors = self
                .turn_msg_anchors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // 丢弃因 L2/L3 压缩导致消息变短后已失效的锚点（避免空操作回溯仍返回 Ok）。
            anchors.retain(|&a| a < current_len);
            let mut popped = Vec::with_capacity(steps.min(anchors.len()));
            for _ in 0..steps {
                match anchors.pop() {
                    Some(a) => popped.push(a),
                    None => break,
                }
            }
            // 反转为原栈底到栈顶顺序，确保 `/redo-rewind` 完整恢复多步回溯弹出的全部中间锚点。
            popped.reverse();
            popped
        };
        if let Some(&target_count) = popped_anchors.first() {
            let prev_compacted = self.compacted_through_message_id();
            let mut restored = current_snap.messages.clone();
            restored.truncate(target_count);
            let restored_len = restored.len();
            self.redo_conv_only_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((current_snap.messages, popped_anchors, prev_compacted));
            self.redo_order
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(RedoKind::ConvOnly);
            self.ctx
                .restore(crate::context::ContextSnapshot {
                    messages: restored,
                    token_count: 0,
                })
                .await;
            self.persist_snapshot_now().await;
            let report = crate::journal::RewindReport {
                checkpoint_id: format!("conv-anchor-{restored_len}"),
                tree_sha: String::new(),
                restored_message_count: restored_len,
                mode: crate::journal::RewindMode::ConversationOnly,
                redo_available: true,
            };
            self.record_rewind_audit("rewind", steps, &report).await;
            return Ok(Some(report));
        }
        if self.compacted_through_message_id().is_some() {
            return Err(RuntimeError::Config(
                "rewind failed: 当前对话已发生压缩且无可用的压缩后轮次锚点，无法仅回溯至压缩前消息位置"
                    .to_string(),
            ));
        }
        Ok(None)
    }

    /// 经独立 Shadow Git 检查点回溯工作区代码与/或对话历史（`/rewind [steps]`）。
    ///
    /// 当 `mode == RewindMode::ConversationOnly` 且当前会话存在独立对话锚点（`turn_msg_anchors`）时，
    /// 直接按轮次消息边界回溯，使纯问答/只读回合在懒 Shadow Git 未触发快照时依然支持精准对话回溯与 `/redo-rewind`。
    ///
    /// # Errors
    /// 检查点为空、分支不匹配或 IO 失败时返回 `RuntimeError`。
    pub async fn rewind_checkpoint(
        &self,
        steps: usize,
        mode: crate::journal::RewindMode,
    ) -> Result<crate::journal::RewindReport, RuntimeError> {
        let steps = steps.max(1);
        if mode == crate::journal::RewindMode::ConversationOnly
            && let Some(report) = self.try_rewind_conversation_anchor(steps).await?
        {
            return Ok(report);
        }

        let workdir = self.workspace_snapshot().workdir;
        let report = self
            .checkpoints
            .rewind(&self.session.id, &workdir, steps, mode)
            .await
            .map_err(|e| RuntimeError::Config(format!("rewind failed: {e}")))?;

        if matches!(
            mode,
            crate::journal::RewindMode::ConversationOnly | crate::journal::RewindMode::Both
        ) {
            let current_snap = self.ctx.snapshot().await;
            let prev_compacted = self.compacted_through_message_id();
            let mut restored = current_snap.messages.clone();
            if report.restored_message_count < restored.len() {
                restored.truncate(report.restored_message_count);
            }
            let restored_len = restored.len();
            self.turn_msg_anchors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|&a| a < restored_len);
            self.redo_messages_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Some((current_snap.messages, prev_compacted)));
            self.redo_order
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(RedoKind::Checkpoint);
            self.ctx
                .restore(crate::context::ContextSnapshot {
                    messages: restored,
                    token_count: 0,
                })
                .await;
            self.persist_snapshot_now().await;
        } else {
            self.redo_messages_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(None);
            self.redo_order
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(RedoKind::Checkpoint);
        }
        self.record_rewind_audit("rewind", steps, &report).await;
        Ok(report)
    }

    async fn record_rewind_audit(
        &self,
        tool: &str,
        steps: usize,
        report: &crate::journal::RewindReport,
    ) {
        // C-28：统一在 Runtime 层落 `FileUndone` 审计（覆盖 CLI / TUI / SDK / HTTP 全部入口）
        if let Err(e) = self
            .audit
            .record(crate::storage::AuditRecord {
                ts: time::OffsetDateTime::now_utc(),
                session: self.session.id.clone(),
                kind: crate::storage::AuditKind::FileUndone,
                tool: Some(tool.to_string()),
                decision: Some("allow".to_string()),
                detail: format!(
                    "steps={steps} mode={:?} checkpoint={} tree_sha={} restored_messages={}",
                    report.mode,
                    report.checkpoint_id,
                    report.tree_sha,
                    report.restored_message_count,
                ),
            })
            .await
        {
            tracing::warn!(error = %e, tool, "rewind audit record failed");
        }
    }

    /// 撤销最近一次 `/rewind`，恢复回溯前的工作区代码与对话历史（`/redo-rewind`）。
    ///
    /// # Errors
    /// 无可恢复的 redo 快照、分支不匹配或 IO 失败时返回 `RuntimeError`。
    pub async fn redo_rewind_checkpoint(
        &self,
    ) -> Result<crate::journal::RewindReport, RuntimeError> {
        let next_kind = self
            .redo_order
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop();
        if next_kind == Some(RedoKind::ConvOnly) {
            let conv_redo = self
                .redo_conv_only_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop();
            if let Some((messages, popped_anchors, prev_compacted)) = conv_redo {
                let restored_len = messages.len();
                self.turn_msg_anchors
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .extend(popped_anchors);
                self.ctx
                    .restore(crate::context::ContextSnapshot {
                        messages,
                        token_count: 0,
                    })
                    .await;
                self.set_compacted_through_message_id(prev_compacted);
                self.persist_snapshot_now().await;
                let redo_available = !self
                    .redo_order
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty();
                let report = crate::journal::RewindReport {
                    checkpoint_id: format!("conv-redo-{restored_len}"),
                    tree_sha: String::new(),
                    restored_message_count: restored_len,
                    mode: crate::journal::RewindMode::ConversationOnly,
                    redo_available,
                };
                self.record_rewind_audit("redo_rewind", 1, &report).await;
                return Ok(report);
            }
        }

        let workdir = self.workspace_snapshot().workdir;
        let mut report = self
            .checkpoints
            .redo_rewind(&self.session.id, &workdir)
            .await
            .map_err(|e| RuntimeError::Config(format!("redo-rewind failed: {e}")))?;
        let saved = self
            .redo_messages_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .flatten();
        if let Some((messages, prev_compacted)) = saved {
            report.restored_message_count = messages.len();
            if report.mode != crate::journal::RewindMode::ConversationOnly {
                report.mode = crate::journal::RewindMode::Both;
            }
            self.ctx
                .restore(crate::context::ContextSnapshot {
                    messages,
                    token_count: 0,
                })
                .await;
            self.set_compacted_through_message_id(prev_compacted);
            self.persist_snapshot_now().await;
        }
        report.redo_available = report.redo_available
            || !self
                .redo_order
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty();
        self.record_rewind_audit("redo_rewind", 1, &report).await;
        Ok(report)
    }

    /// 统一文件撤销入口（由 `ShadowGitCheckpointStore` 单一引擎承载）：
    /// 通过独立 Shadow Git 检查点回溯工作区代码（`RewindMode::CodeOnly`，同时覆盖 `fs.*`
    /// 与 `shell.run` 改动并支持跨重启），并统一落 C-28 审计。
    ///
    /// # Errors
    /// 路径越界、无可撤销检查点或底层 IO 失败时返回 [`crate::model::JournalError`]。
    pub async fn undo_workspace(
        &self,
        steps: usize,
    ) -> Result<crate::journal::UndoReport, crate::model::JournalError> {
        let steps = steps.max(1);
        let outcome = self.undo_via_checkpoint_fallback(steps).await;

        let (decision, detail) = match &outcome {
            Ok(report) => (
                "allow",
                format!(
                    "steps={steps} undone_entries={} restored={} conflicts={}",
                    report.undone_entries,
                    report.restored_files.len(),
                    report.failed_files.len(),
                ),
            ),
            Err(e) => ("deny", format!("steps={steps} failed: {e}")),
        };
        if let Err(e) = self
            .audit
            .record(crate::storage::AuditRecord {
                ts: time::OffsetDateTime::now_utc(),
                session: self.session.id.clone(),
                kind: crate::storage::AuditKind::FileUndone,
                tool: Some("undo".to_string()),
                decision: Some(decision.to_string()),
                detail,
            })
            .await
        {
            tracing::warn!(error = %e, "undo audit record failed");
        }
        outcome
    }

    /// 统一工作区文件差异入口（由 `ShadowGitCheckpointStore` 单一引擎承载）：
    /// 返回独立 Shadow Git 检查点自会话起点至今的持久化差异（涵盖 `fs.*` 与 `shell.run` 改动，
    /// 跨重启不丢失且已按 C-04 脱敏）。
    ///
    /// # Errors
    /// Shadow Git 读取失败时返回 [`crate::model::JournalError`]。
    pub async fn workspace_diff(
        &self,
    ) -> Result<Vec<crate::journal::DiffEntry>, crate::model::JournalError> {
        let workdir = self.workspace_snapshot().workdir;
        match self
            .checkpoints
            .diff_session(&self.session.id, &workdir)
            .await
        {
            Ok(entries) => Ok(entries),
            Err(e) => {
                tracing::debug!(error = %e, "shadow git workspace_diff unavailable");
                Ok(Vec::new())
            }
        }
    }

    async fn undo_via_checkpoint_fallback(
        &self,
        steps: usize,
    ) -> Result<crate::journal::UndoReport, crate::model::JournalError> {
        let workdir = self.workspace_snapshot().workdir;
        let cp = self
            .checkpoints
            .rewind(
                &self.session.id,
                &workdir,
                steps,
                crate::journal::RewindMode::CodeOnly,
            )
            .await?;
        // 同步占位 redo 栈，保证 `/undo` 后再调用 `/redo-rewind` 时与 Shadow Git 栈 1:1 对齐。
        self.redo_messages_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(None);
        self.redo_order
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(RedoKind::Checkpoint);
        let short_sha = &cp.tree_sha[..cp.tree_sha.len().min(8)];
        Ok(crate::journal::UndoReport {
            undone_entries: steps,
            restored_files: vec![camino::Utf8PathBuf::from(format!("checkpoint:{short_sha}"))],
            failed_files: Vec::new(),
        })
    }
}
