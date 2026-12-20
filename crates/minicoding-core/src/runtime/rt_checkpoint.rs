//! `Runtime` 检查点、上下文透视与工作区回滚子模块（RFC-0010 Wave 2，自 `rt.rs` 拆分）。

use crate::model::RuntimeError;
use crate::runtime::Runtime;

impl Runtime {
    /// 主动触发正交 V2 结构化压缩（`/compact [focus]`）。
    ///
    /// # Errors
    /// 压缩管道或熔断器报错时返回 `RuntimeError`。
    pub async fn compact_context(
        &self,
        focus: Option<String>,
    ) -> Result<crate::context::CompactionSummary, RuntimeError> {
        self.ctx.compact_with_focus(focus).await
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

    /// 经独立 Shadow Git 检查点回溯工作区代码与/或对话历史（`/rewind [steps]`）。
    ///
    /// # Errors
    /// 检查点为空、分支不匹配或 IO 失败时返回 `RuntimeError`。
    pub async fn rewind_checkpoint(
        &self,
        steps: usize,
        mode: crate::journal::RewindMode,
    ) -> Result<crate::journal::RewindReport, RuntimeError> {
        let workdir = self.workspace_snapshot().workdir;
        let report = self
            .checkpoints
            .rewind(&self.session.id, &workdir, steps.max(1), mode)
            .await
            .map_err(|e| RuntimeError::Config(format!("rewind failed: {e}")))?;

        if matches!(
            mode,
            crate::journal::RewindMode::ConversationOnly | crate::journal::RewindMode::Both
        ) {
            let current_snap = self.ctx.snapshot().await;
            let mut restored = current_snap.messages.clone();
            if report.restored_message_count < restored.len() {
                restored.truncate(report.restored_message_count);
            }
            self.redo_messages_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Some(current_snap.messages));
            self.ctx
                .restore(crate::context::ContextSnapshot {
                    messages: restored,
                    token_count: 0,
                })
                .await;
        } else {
            self.redo_messages_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(None);
        }
        Ok(report)
    }

    /// 撤销最近一次 `/rewind`，恢复回溯前的工作区代码与对话历史（`/redo-rewind`）。
    ///
    /// # Errors
    /// 无可恢复的 redo 快照、分支不匹配或 IO 失败时返回 `RuntimeError`。
    pub async fn redo_rewind_checkpoint(
        &self,
    ) -> Result<crate::journal::RewindReport, RuntimeError> {
        let workdir = self.workspace_snapshot().workdir;
        let mut report = self
            .checkpoints
            .redo_rewind(&self.session.id, &workdir)
            .await
            .map_err(|e| RuntimeError::Config(format!("redo-rewind failed: {e}")))?;
        let saved_msgs = self
            .redo_messages_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .flatten();
        if let Some(messages) = saved_msgs {
            report.restored_message_count = messages.len();
            report.mode = crate::journal::RewindMode::Both;
            self.ctx
                .restore(crate::context::ContextSnapshot {
                    messages,
                    token_count: 0,
                })
                .await;
        }
        Ok(report)
    }

    /// 统一文件撤销入口（RFC-0007 Track 6：由 `ShadowGitCheckpointStore` 全面主导）：
    /// 优先通过独立 Shadow Git 检查点回溯工作区代码（`RewindMode::CodeOnly`，同时覆盖 `fs.*`
    /// 与 `shell.run` 改动并支持跨重启）；仅当 Shadow Git 无检查点（如 `NoopCheckpointStore`
    /// 单测或无 git 环境回退）且注入了内存 `FileChangeJournal` 时才回退内存账本，并统一落 C-28 审计。
    ///
    /// # Errors
    /// 路径越界、无可撤销条目、文件冲突或底层 IO 失败时返回 [`crate::model::JournalError`]。
    pub async fn undo_workspace(
        &self,
        steps: usize,
    ) -> Result<crate::journal::UndoReport, crate::model::JournalError> {
        let steps = steps.max(1);
        let outcome = match self.undo_via_checkpoint_fallback(steps).await {
            Ok(report) => Ok(report),
            Err(crate::model::JournalError::NoEntries) => {
                if let Some(journal) = &self.journal {
                    journal.undo(steps).await
                } else {
                    Err(crate::model::JournalError::NoEntries)
                }
            }
            Err(e) => Err(e),
        };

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

    /// 统一工作区文件差异入口（RFC-0006 Track 5）：
    /// 优先返回独立 Shadow Git 检查点自会话起点至今的持久化差异（涵盖 `fs.*` 与 `shell.run` 改动，
    /// 跨重启不丢失且已按 C-04 脱敏）；若尚未产生检查点则回退至内存 `FileChangeJournal`。
    ///
    /// # Errors
    /// Shadow Git 或内存账本读取失败时返回 [`crate::model::JournalError`]。
    pub async fn workspace_diff(
        &self,
    ) -> Result<Vec<crate::journal::DiffEntry>, crate::model::JournalError> {
        let workdir = self.workspace_snapshot().workdir;
        match self
            .checkpoints
            .diff_session(&self.session.id, &workdir)
            .await
        {
            Ok(entries) if !entries.is_empty() => return Ok(entries),
            Ok(_) => {}
            Err(e) => {
                tracing::debug!(error = %e, "shadow git workspace_diff unavailable; falling back to journal");
            }
        }
        if let Some(journal) = &self.journal {
            return journal.diff().await;
        }
        Ok(Vec::new())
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
        let short_sha = &cp.tree_sha[..cp.tree_sha.len().min(8)];
        Ok(crate::journal::UndoReport {
            undone_entries: steps,
            restored_files: vec![camino::Utf8PathBuf::from(format!("checkpoint:{short_sha}"))],
            failed_files: Vec::new(),
        })
    }
}
