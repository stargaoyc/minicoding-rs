//! 与 `SessionActor` 的异步通道桥接（基于多线程 Tokio 与 `Send + Sync` 的 [`SessionHandle`]）。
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
/// # Errors
/// 底层 `std::thread::Builder::spawn` 失败时返回 `std::io::Error`。
pub fn spawn_runtime_bridge(
    rt: Runtime,
    mut ui_rx: mpsc::Receiver<UiCommand>,
    mut perm_rx: mpsc::Receiver<TuiPermissionRequest>,
    rt_tx: mpsc::Sender<AppEvent>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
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
            let msg = minicoding_core::util::terminal::format_tokens_summary(
                ctx.message_count(),
                ctx.token_count(),
                None,
                None,
            );
            rt_tx.send(AppEvent::CommandOutput(msg)).await.is_ok()
        }
        UiCommand::Status => {
            let status = handle.status();
            #[allow(clippy::cast_precision_loss)]
            let cost_usd = (status.cost_usd_micros as f64) / 1_000_000.0;
            let cache_pct = f64::from(status.cache_hit_pct_x10) / 10.0;
            let phase = format!("{:?}", status.phase);
            let msg = minicoding_core::util::terminal::format_session_status(
                &status.model,
                status.workdir.as_str(),
                status.permission_mode,
                &phase,
                cost_usd,
                cache_pct,
                &status.session_id,
            );
            rt_tx.send(AppEvent::CommandOutput(msg)).await.is_ok()
        }
        UiCommand::Model(Some(name)) => {
            let prev = handle.status().model;
            let msg = match handle.set_model(name.clone()).await {
                Ok(()) => format!("模型切换: {prev} → {name}"),
                Err(e) => format!("/model 切换失败: {e}"),
            };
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
            let msg = match handle.set_permission_mode(target).await {
                Ok(()) => format!("权限模式: {mode:?} → {target:?}"),
                Err(e) => format!("/plan 切换失败: {e}"),
            };
            rt_tx.send(AppEvent::CommandOutput(msg)).await.is_ok()
        }
        UiCommand::Undo { steps } => {
            let msg = match handle.undo(steps.max(1)).await {
                Ok(report) => minicoding_core::util::slash::format_undo_report(&report),
                Err(e) => format!("/undo 失败: {e}"),
            };
            rt_tx.send(AppEvent::CommandOutput(msg)).await.is_ok()
        }
        UiCommand::Compact(focus) => {
            let msg = match handle.compact(focus).await {
                Ok(s) => minicoding_core::util::slash::format_compact_summary(&s),
                Err(e) => format!("/compact 失败: {e}"),
            };
            rt_tx.send(AppEvent::CommandOutput(msg)).await.is_ok()
        }
        UiCommand::ContextBreakdown => {
            let msg = match handle.context_breakdown().await {
                Ok(b) => minicoding_core::util::slash::format_context_breakdown(&b),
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
                Ok(rep) => minicoding_core::util::slash::format_rewind_report(&rep),
                Err(e) => format!("/rewind 失败: {e}"),
            };
            rt_tx.send(AppEvent::CommandOutput(msg)).await.is_ok()
        }
        UiCommand::RedoRewind => {
            let msg = match handle.redo_rewind().await {
                Ok(rep) => minicoding_core::util::slash::format_redo_rewind_report(&rep),
                Err(e) => format!("/redo-rewind 失败: {e}"),
            };
            rt_tx.send(AppEvent::CommandOutput(msg)).await.is_ok()
        }
        UiCommand::Cost => {
            let msg = match handle.cost_stats().await {
                Ok(s) => minicoding_core::util::slash::format_cost_stats(&s),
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
