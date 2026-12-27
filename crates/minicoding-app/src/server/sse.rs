//! SSE 流（Server-Sent Events）。
//!
//! 把 `EventBus` 的 `Event` 转为 SSE 格式（`id:`/`data:`），
//! 支持 `Last-Event-ID` header cursor 恢复。
//!
//! 事件类型约定：**不使用 `event:` 命名事件字段**，所有事件走默认
//! `message` 类型（浏览器 `EventSource.onmessage` 即可接收）。若发送
//! `event: <kind>` 命名事件，浏览器只触发对应的 `addEventListener(kind)`
//! 回调，`onmessage` 收不到——曾导致前端 token/工具/权限事件全部丢失
//! （权限弹窗不出现 → 300s 超时静默 Deny）。事件类型由 `data` JSON 的
//! `type` 字段区分。
//!
//! SSE 协议格式：
//! ```text
//! id: 42
//! data: {"type":"token","text":"hello"}
//!
//! ```
//!
//! cursor 恢复流程（见 `design.md` §25.5）：
//! 1. 客户端连接时携带 `Last-Event-ID: <seq>` header；
//! 2. **内存 ring buffer 命中**：Server 从 `EventCursor` 重放 `seq+1..` 的事件；
//! 3. **durable recovery**：若 `seq` 已从 ring buffer evict 但 ≤ `durable_seq`，
//!    Server 从 `EventStore::load_after(seq)` 重放持久化事件（仅状态变更事件子集，
//!    瞬态事件如 `Token` 不可恢复，客户端应容忍缺失）；
//! 4. **不可恢复**：`seq` > `durable_seq`（或 `EventStore` 为 `NoopEventStore`），
//!    发 `RehydrateRequired` 后关闭流；
//! 5. 重放完毕后从已带 seq 的实时通道推送新事件。
//!
//! **seq 单一写者**：seq 由会话常驻 sequencer task 单一分配（见 `session_mgr.rs`），
//! SSE 订阅端统一消费 `subscribe_sequenced()` 与 `replay_after()`。

use crate::server::session_mgr::ServerSession;
use minicoding_protocol::event::{EventDto, EventKind};
use minicoding_protocol::rehydrate::RehydrateRequired;
use std::convert::Infallible;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

/// 解析 `Last-Event-ID` header 为 seq。
///
/// 返回 `None` 表示 header 缺失或**畸形**（非数字）。 ：畸形值此前
/// 回退 `0` 触发全量重放——历史 `permission_requested` 事件重放会让前端弹窗
/// pid 错乱（与首次连接 `sse_live` 想避免的场景同源）。畸形 header 视为
/// "无 cursor"，由调用方走 `sse_live`（只推新事件）。
#[must_use]
pub fn parse_last_event_id(header: Option<&str>) -> Option<u64> {
    header?.trim().parse::<u64>().ok()
}

/// 构造单条 SSE 事件块（`id:`/`data:` + 空行终止符）。
///
/// 不发送 `event:` 命名事件字段：浏览器 `onmessage` 只能收到默认
/// `message` 类型事件，命名事件会静默丢失（见模块注释）。
///
///  `data:` 载荷除 `EventKind` 外**注入 `seq` 字段**——`EventDto`
/// 类型声明 `seq` 必填，但此前 seq 仅在 `id:` 字段（前端 `dto.seq` 恒
/// `undefined`，与生成类型契约漂移）。`id:` 仍保留（浏览器 `EventSource`
/// 用 `Last-Event-ID` 自动重连恢复），`data:` 补 seq 使载荷与 `EventDto`
/// 序列化形态一致，前端可直接消费 cursor。
/// 直接序列化 `EventDto { seq, kind }` 为单条 SSE 事件块（单遍序列化，无中间 `Value` 克隆）。
fn format_sse_dto(seq: u64, kind: EventKind) -> String {
    let dto = EventDto { seq, kind };
    let data = serde_json::to_string(&dto).unwrap_or_default();
    format!("id: {seq}\ndata: {data}\n\n")
}

/// 构造单条 SSE 事件块（重放路径复用已有 `serde_json::Value`，避免额外克隆）。
fn format_sse_event(seq: u64, mut data: serde_json::Value) -> String {
    if let Some(obj) = data.as_object_mut() {
        obj.insert("seq".to_string(), serde_json::json!(seq));
    }
    let data = serde_json::to_string(&data).unwrap_or_default();
    format!("id: {seq}\ndata: {data}\n\n")
}

/// 构造 `RehydrateRequired` SSE 事件块。
///
/// SSE `id:` 必须携带**当前实际 seq** 而非 0——
/// 固定 `id: 0` 会让浏览器 `EventSource` 自动重连时回传 `Last-Event-ID: 0`，
/// 服务端从 ring buffer 全量重放历史（已决权限弹窗错位复活），cursor 为空
/// 时更形成 Rehydrate→重连→Rehydrate 的无限循环。
fn format_rehydrate(session_id: &str, last_known_seq: u64, current_seq: u64) -> String {
    let rehydrate = RehydrateRequired::new(session_id, last_known_seq);
    let payload = serde_json::to_string(&rehydrate).unwrap_or_default();
    format!("id: {current_seq}\ndata: {payload}\n\n")
}

/// SSE 订阅者 guard，Drop 时递减会话的活动计数。
struct SubscriberGuard(Arc<ServerSession>);

impl Drop for SubscriberGuard {
    fn drop(&mut self) {
        self.0
            .sse_subscribers
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// 构造 SSE 流。
///
/// 1. 从 `session.replay_after(last_seq)` 重放历史事件（若 `last_seq` 已 evict，
///    先发 `RehydrateRequired` 再关闭流）；
/// 2. 从已带 seq 的实时通道（`subscribe_sequenced`）推送新事件；
/// 3. 实时通道 `Lagged` 时发 `RehydrateRequired`（事件已丢失，客户端应重拉 snapshot）。
///
/// 返回 `ReceiverStream<String>`，每条 item 是完整的 SSE 事件块。
///
/// 内部 spawn 一个 tokio task 驱动事件流，task 结束时关闭 channel（流终止）。
pub fn sse_stream(
    session: Arc<ServerSession>,
    last_seq: u64,
) -> ReceiverStream<Result<String, Infallible>> {
    let (tx, rx) = mpsc::channel::<Result<String, Infallible>>(64);

    // 活动订阅者计数——空闲驱逐据此跳过该会话。
    // task 结束时（流关闭/客户端断开）递减归零。计数增减在 task 边界内完成，
    // 避免流被 drop 后计数残留。
    session
        .sse_subscribers
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // **同步提前订阅实时通道**：确保 HTTP 200 返回给客户端时 broadcast receiver 已注册就绪，
    // 消除 `tokio::spawn` 调度延迟导致首个 `POST /messages` 事件丢失的竞态（重复事件由下方 seq 去重剔除）。
    let live_rx = session.subscribe_sequenced();
    let session_sub = session.clone();
    let _ = &session;

    tokio::spawn(async move {
        // 确保无论何种退出路径（replay 失败/客户端断开/正常结束）都递减计数
        let _decrement = SubscriberGuard(session_sub.clone());

        // 1. 重放历史事件
        let replay = session.replay_after(last_seq).await;
        match replay {
            None => {
                // last_seq 已 evict，发 RehydrateRequired 后关闭
                // （id 用 cursor 当前 seq，防 EventSource 重连风暴）
                let current = session.cursor.lock().await.current_seq();
                let _ = tx
                    .send(Ok(format_rehydrate(
                        session.session_id(),
                        last_seq,
                        current,
                    )))
                    .await;
            }
            Some(events) => {
                // 去重基准：已重放的最大 seq（无重放项时为断点本身）
                let mut floor = last_seq;
                for (seq, kind_json) in events {
                    floor = floor.max(seq);
                    let sse = format_sse_event(seq, kind_json);
                    if tx.send(Ok(sse)).await.is_err() {
                        // 客户端断连，停止推送
                        return;
                    }
                }
                forward_live_events(session, tx, live_rx, floor).await;
            }
        }
    });

    ReceiverStream::new(rx)
}

/// 构造仅推新事件的 SSE 流（首次连接，无 `Last-Event-ID`）。
pub fn sse_live(session: Arc<ServerSession>) -> ReceiverStream<Result<String, Infallible>> {
    let (tx, rx) = mpsc::channel::<Result<String, Infallible>>(64);

    session
        .sse_subscribers
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // **同步提前订阅实时通道**：在 HTTP 200 返回前完成订阅，杜绝客户端建连后立即发消息丢事件。
    let live_rx = session.subscribe_sequenced();

    tokio::spawn(async move {
        let _decrement = SubscriberGuard(session.clone());
        forward_live_events(session, tx, live_rx, 0).await;
    });

    ReceiverStream::new(rx)
}

/// 从已带 seq 的实时通道转发新事件到 SSE 流，直到客户端断连、会话删除或服务端停机。
///
/// `floor` 用于跳过重放窗口与实时订阅之间的重叠事件。
/// 同时监听 `tx.closed()` 与 `session.shutdown_token().cancelled()`，彻底消除：
/// ① 客户端静默断开后空闲会话 `sse_subscribers` 永不归零、无法被空闲驱逐的泄漏；
/// ② 会话删除或 HTTP 优雅停机时 SSE 任务持有 `Arc<ServerSession>` 导致 `sequenced_tx` 永不关闭的挂起。
async fn forward_live_events(
    session: Arc<ServerSession>,
    tx: mpsc::Sender<Result<String, Infallible>>,
    mut rx: tokio::sync::broadcast::Receiver<(u64, EventKind)>,
    floor: u64,
) {
    let mut floor = floor;
    let shutdown = session.shutdown_token();
    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            () = tx.closed() => break,
            recv = rx.recv() => match recv {
                Ok((seq, kind)) => {
                    if seq <= floor {
                        continue; // 重放窗口重叠，幂等去重
                    }
                    floor = seq;
                    let sse = format_sse_dto(seq, kind);
                    if tx.send(Ok(sse)).await.is_err() {
                        // 客户端断连
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    // broadcast 溢出——发 RehydrateRequired（携带实际已交付游标 floor 与当前 seq）
                    let current = session.cursor.lock().await.current_seq();
                    if tx
                        .send(Ok(format_rehydrate(session.session_id(), floor, current)))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn format_sse_event_includes_seq_in_data() {
        //  data 载荷须含 seq（EventDto 契约），id: 字段保留供
        // EventSource Last-Event-ID 重连。
        let kind = serde_json::json!({"type": "token", "text": "hi"});
        let block = format_sse_event(42, kind);
        assert!(block.starts_with("id: 42\n"), "{block}");
        let data_line = block.lines().find(|l| l.starts_with("data: ")).unwrap();
        let payload: serde_json::Value =
            serde_json::from_str(data_line.trim_start_matches("data: ")).unwrap();
        assert_eq!(payload["seq"], 42, "data 载荷应含 seq: {payload}");
        assert_eq!(payload["type"], "token");
        assert_eq!(payload["text"], "hi");
        // 序列化形态与 EventDto（seq + flatten kind）一致
        assert!(payload.as_object().unwrap().contains_key("seq"));
    }

    #[test]
    fn parse_last_event_id_returns_none_for_malformed() {
        //  畸形 header 视为无 cursor（走 sse_live），不回退 0
        assert_eq!(parse_last_event_id(None), None);
        assert_eq!(parse_last_event_id(Some("42")), Some(42));
        assert_eq!(parse_last_event_id(Some(" 7 ")), Some(7));
        assert_eq!(parse_last_event_id(Some("abc")), None);
        assert_eq!(parse_last_event_id(Some("")), None);
    }
}
