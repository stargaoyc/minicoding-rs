//! 与 `SessionActor` 的异步通道桥接（RFC-0002 Track B：基于多线程 Tokio 与 `Send + Sync` 的 [`SessionHandle`]）。
//!
//! 在专用线程上启动 Tokio 运行时，并通过 `SessionHandle` 驱动单会话 Actor：
//! - **event forwarder**（`tokio::spawn`）：订阅 `EventBus`，转发为 [`AppEvent::Runtime`]；
//! - **permission forwarder**（`tokio::spawn`）：消费 `TuiPrompter` 发来的 [`TuiPermissionRequest`]；
//! - **command handler**：消费 [`UiCommand`]，将 `Submit`/`CancelTurn`/`Model`/`PlanToggle`/`Undo` 投递给 `SessionHandle`。

use std::sync::Arc;

use minicoding_core::model::UserInput;
use minicoding_core::policy::TuiPermissionRequest;
use minicoding_core::runtime::{Runtime, SessionHandle};
use tokio::sync::{broadcast, mpsc};

use crate::tui::event::AppEvent;

/// UI → Runtime 的命令。
#[derive(Debug)]
pub enum UiCommand {
    /// 提交用户输入（投递给 `SessionHandle::submit_turn`）。
    Submit(String),
    /// 切换到指定会话：bridge 取消并关闭当前 Actor 后回 `AppEvent::SwitchSession`。
    SwitchSession(String),
    /// 生成会话摘要。
    Summary,
    /// `/tokens`：查询 token/消息计数。
    Tokens,
    /// `/status`：会话状态摘要（模型/工作目录/权限模式）。
    Status,
    /// `/model [name]`：无参查看当前模型，带参切换。
    Model(Option<String>),
    /// `/plan`：切换 Plan 模式。
    PlanToggle,
    /// `/undo [steps]`：回滚文件改动。
    Undo { steps: usize },
    /// `/compact [focus]`：主动触发结构化上下文压缩。
    Compact(Option<String>),
    /// `/context`：查询上下文各部分 token 占用。
    ContextBreakdown,
    /// `/steer <message>`：向运行中 turn 注入轮中纠偏指令。
    Steer(String),
    /// `/rewind [steps]`：经独立 Shadow Git 检查点回溯代码与对话。
    Rewind { steps: usize },
    /// `/redo-rewind`：撤销最近一次 `/rewind`。
    RedoRewind,
    /// `/cost`：查询本会话累计 token、缓存命中率与实时估算美元花费。
    Cost,
    /// 即时取消当前 turn（Ctrl-C），永不阻塞于 turn 执行。
    CancelTurn,
    /// 退出 TUI（优雅关闭 Actor 与后台转发任务）。
    Exit,
}

/// 启动基于 Per-Session Actor (`SessionHandle`) 的 TUI 桥接后台线程。
///
/// # Panics
/// 底层 `std::thread::Builder::spawn` 失败时 panic。
pub fn spawn_runtime_bridge(
    rt: Runtime,
    mut ui_rx: mpsc::Receiver<UiCommand>,
    mut perm_rx: mpsc::Receiver<TuiPermissionRequest>,
    rt_tx: mpsc::Sender<AppEvent>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("tui-runtime".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(e) => {
                    tracing::error!("创建 tokio runtime 失败: {e}");
                    return;
                }
            };
            runtime.block_on(async move {
                let handle = SessionHandle::spawn(Arc::new(rt));

                // event forwarder：EventBus → AppEvent::Runtime
                let rt_tx_events = rt_tx.clone();
                let mut event_rx = handle.events().subscribe();
                let events_handle = tokio::spawn(async move {
                    loop {
                        match event_rx.recv().await {
                            Ok(ev) => {
                                if rt_tx_events.send(AppEvent::Runtime(ev)).await.is_err() {
                                    break;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(n)) => {
                                tracing::warn!("TUI 事件总线落后 {n} 条事件（已丢弃旧事件）");
                            }
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                });

                // permission forwarder：TuiPrompter mpsc → AppEvent::PermissionRequest
                let rt_tx_perm = rt_tx.clone();
                let perm_handle = tokio::spawn(async move {
                    while let Some(req) = perm_rx.recv().await {
                        if rt_tx_perm
                            .send(AppEvent::PermissionRequest(req))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });

                // 先初始化事件流（持久化 SessionCreated / 推进 resumed 会话的 event_seq，防止 SQLite seq=1 主键冲突）
                if let Err(e) = handle.init_event_stream().await {
                    tracing::error!("初始化事件流失败: {e}");
                    let _ = rt_tx
                        .send(AppEvent::TurnResult(Err(format!("初始化事件流失败: {e}"))))
                        .await;
                }

                // resume/fork 模式：首个 turn 前通过 Actor 恢复历史上下文
                if let Err(e) = handle.restore_history().await {
                    tracing::error!("恢复会话历史失败: {e}");
                    let _ = rt_tx
                        .send(AppEvent::TurnResult(Err(format!("恢复历史失败: {e}"))))
                        .await;
                }

                // command handler：UiCommand → SessionHandle
                while let Some(cmd) = ui_rx.recv().await {
                    if !handle_ui_command(&handle, &rt_tx, cmd).await {
                        break;
                    }
                }
                handle.shutdown();
                events_handle.abort();
                perm_handle.abort();
            });
        })
        .expect("spawn tui-runtime 线程失败")
}

/// 处理单个 `UiCommand`，返回 `false` 表示 UI 端已关闭（应终止循环）。
#[allow(clippy::too_many_lines)]
async fn handle_ui_command(
    handle: &SessionHandle,
    rt_tx: &mpsc::Sender<AppEvent>,
    cmd: UiCommand,
) -> bool {
    match cmd {
        UiCommand::Submit(text) => {
            let h = handle.clone();
            let tx_turn = rt_tx.clone();
            tokio::spawn(async move {
                let result = h.submit_turn(UserInput::from_text(text)).await;
                let st = h.status();
                let _ = tx_turn
                    .send(AppEvent::Telemetry {
                        cost_usd_micros: st.cost_usd_micros,
                        cache_hit_pct_x10: st.cache_hit_pct_x10,
                    })
                    .await;
                let mapped = result.map_err(|e| e.to_string());
                let _ = tx_turn.send(AppEvent::TurnResult(mapped)).await;
            });
            true
        }
        UiCommand::SwitchSession(id) => {
            handle.shutdown();
            rt_tx.send(AppEvent::SwitchSession(id)).await.is_ok()
        }
        UiCommand::Summary => match handle.summarize().await {
            Ok(summary) => rt_tx.send(AppEvent::Summary(summary)).await.is_ok(),
            Err(e) => rt_tx
                .send(AppEvent::Summary(Some(format!("摘要生成失败: {e}"))))
                .await
                .is_ok(),
        },
        UiCommand::Tokens => {
            let ctx = handle.runtime().context();
            let msg = format!(
                "消息 {} 条 / token {}（压缩触发比例阈值由上下文预算决定）",
                ctx.message_count(),
                ctx.token_count()
            );
            rt_tx.send(AppEvent::CommandOutput(msg)).await.is_ok()
        }
        UiCommand::Status => {
            let status = handle.status();
            #[allow(clippy::cast_precision_loss)]
            let cost_usd = (status.cost_usd_micros as f64) / 1_000_000.0;
            let cache_pct = f64::from(status.cache_hit_pct_x10) / 10.0;
            let msg = format!(
                "模型: {} | 工作目录: {} | 权限模式: {:?} | 阶段: {:?} | 成本: ${cost_usd:.4} (Cache {cache_pct:.1}%) | 会话: {}",
                status.model,
                status.workdir,
                status.permission_mode,
                status.phase,
                status.session_id
            );
            rt_tx.send(AppEvent::CommandOutput(msg)).await.is_ok()
        }
        UiCommand::Model(Some(name)) => {
            let prev = handle.status().model;
            let _ = handle.set_model(name.clone()).await;
            let msg = format!("模型切换: {prev} → {name}");
            rt_tx.send(AppEvent::CommandOutput(msg)).await.is_ok()
        }
        UiCommand::Model(None) => {
            let msg = format!("当前模型: {}", handle.status().model);
            rt_tx.send(AppEvent::CommandOutput(msg)).await.is_ok()
        }
        UiCommand::PlanToggle => {
            let mode = handle.status().permission_mode;
            let target = if mode == minicoding_core::policy::PermissionMode::Plan {
                minicoding_core::policy::PermissionMode::Default
            } else {
                minicoding_core::policy::PermissionMode::Plan
            };
            let _ = handle.set_permission_mode(target).await;
            let msg = format!("权限模式: {mode:?} → {target:?}");
            rt_tx.send(AppEvent::CommandOutput(msg)).await.is_ok()
        }
        UiCommand::Undo { steps } => {
            let msg = match handle.undo(steps.max(1)).await {
                Ok(report) => {
                    let mut msg = format!(
                        "已撤销 {} 条 operation，恢复 {} 个文件",
                        report.undone_entries,
                        report.restored_files.len()
                    );
                    if !report.failed_files.is_empty() {
                        use std::fmt::Write as _;
                        let _ = write!(
                            msg,
                            "；{} 个文件冲突未覆盖（C-28）：{}",
                            report.failed_files.len(),
                            report
                                .failed_files
                                .iter()
                                .map(|(p, e)| format!("{p} ({e})"))
                                .collect::<Vec<_>>()
                                .join("; ")
                        );
                    }
                    msg
                }
                Err(e) => format!("/undo 失败: {e}"),
            };
            rt_tx.send(AppEvent::CommandOutput(msg)).await.is_ok()
        }
        UiCommand::Compact(focus) => {
            let msg = match handle.compact(focus).await {
                Ok(s) => format!(
                    "压缩完成: {} -> {} tokens (masked={}, summarized={}, truncated={})",
                    s.tokens_before,
                    s.tokens_after,
                    s.masked_count,
                    s.summarized_count,
                    s.truncated_count
                ),
                Err(e) => format!("/compact 失败: {e}"),
            };
            rt_tx.send(AppEvent::CommandOutput(msg)).await.is_ok()
        }
        UiCommand::ContextBreakdown => {
            let msg = match handle.context_breakdown().await {
                Ok(b) => format!(
                    "上下文占用: used={} / window={} (high={} / low={} / free={}) | system={} tools={} history={} ({} msgs)",
                    b.used_tokens(),
                    b.context_window,
                    b.high_watermark,
                    b.low_watermark,
                    b.free_until_compact(),
                    b.system_tokens,
                    b.tools_tokens,
                    b.history_tokens,
                    b.message_count
                ),
                Err(e) => format!("/context 失败: {e}"),
            };
            rt_tx.send(AppEvent::CommandOutput(msg)).await.is_ok()
        }
        UiCommand::Steer(text) => {
            let msg = match handle.steer(UserInput::from_text(text)).await {
                Ok(()) => "已注入轮中纠偏指令（将在当前工具批次后生效）".to_string(),
                Err(e) => format!("/steer 失败: {e}"),
            };
            rt_tx.send(AppEvent::CommandOutput(msg)).await.is_ok()
        }
        UiCommand::Rewind { steps } => {
            let msg = match handle
                .rewind(steps.max(1), minicoding_core::journal::RewindMode::Both)
                .await
            {
                Ok(rep) => format!(
                    "已回溯至检查点 {} (tree={}, 保留 {} 条消息；可用 /redo-rewind 恢复)",
                    rep.checkpoint_id,
                    &rep.tree_sha[..rep.tree_sha.len().min(8)],
                    rep.restored_message_count
                ),
                Err(e) => format!("/rewind 失败: {e}"),
            };
            rt_tx.send(AppEvent::CommandOutput(msg)).await.is_ok()
        }
        UiCommand::RedoRewind => {
            let msg = match handle.redo_rewind().await {
                Ok(rep) => format!(
                    "已撤销回溯并恢复检查点 {} (tree={}, {} 条消息)",
                    rep.checkpoint_id,
                    &rep.tree_sha[..rep.tree_sha.len().min(8)],
                    rep.restored_message_count
                ),
                Err(e) => format!("/redo-rewind 失败: {e}"),
            };
            rt_tx.send(AppEvent::CommandOutput(msg)).await.is_ok()
        }
        UiCommand::Cost => {
            let msg = match handle.cost_stats().await {
                Ok(s) => format!(
                    "会话成本: ${:.4} | calls={} in={} out={} cache_read={} (Cache 命中率 {:.1}%)",
                    s.total_cost_usd,
                    s.llm_calls,
                    s.input_tokens,
                    s.output_tokens,
                    s.cache_read_tokens,
                    s.cache_hit_ratio_pct()
                ),
                Err(e) => format!("/cost 失败: {e}"),
            };
            rt_tx.send(AppEvent::CommandOutput(msg)).await.is_ok()
        }
        UiCommand::Exit => {
            handle.shutdown();
            false
        }
        UiCommand::CancelTurn => {
            handle.cancel();
            true
        }
    }
}
