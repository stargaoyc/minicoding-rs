//! SSE cursor 恢复（event seq 单调递增）。
//!
//! 客户端断连后从 `last_seq` 恢复：Server 检查 `last_seq` 是否仍在内存 ring
//! buffer 中，命中则从 `last_seq+1` 重放；未命中但 ≤ `durable_seq` 则从
//! `EventStore` 重放；否则发 `RehydrateRequired`（见 `rehydrate.rs`）。

use std::collections::{BTreeMap, VecDeque};

/// 重放请求的三态结果。
#[derive(Debug)]
pub enum ReplayOutcome<'a> {
    /// ring buffer 命中：可直接重放的事件列表（可能为空 = 无新事件）。
    Buffer(Vec<(u64, &'a serde_json::Value)>),
    /// `after_seq` 已 evict 但可通过持久化事件流恢复，调用方应从 `EventStore` 重放。
    NeedsDurable,
    /// 不可恢复，调用方应发 `RehydrateRequired`。
    Unrecoverable,
}

/// 单个会话映射表上限，避免极端长会话下双索引无界增长。
const MAX_DURABLE_MAPPINGS: usize = 16_384;

/// 事件 cursor 管理器（每会话一个，内存 ring buffer + 持久化序号映射）。
///
/// 高频瞬态事件（如 `Token`）与持久化事件共享单调递增的 cursor `seq` 空间，
/// 同时维护 `cursor_seq <-> persisted_seq` 双向检查点映射，确保 ring buffer
/// 溢出或服务重启后仍能把客户端 `Last-Event-ID` 精确换算到 `EventStore` 序号。
#[derive(Debug)]
pub struct EventCursor {
    /// ring buffer（按 cursor seq 升序）。
    buffer: VecDeque<(u64, serde_json::Value)>,
    /// 最大容量。
    capacity: usize,
    /// 下一个待分配的 cursor seq。
    next_seq: u64,
    /// 已被内存 ring buffer 真正淘汰掉的最大 cursor seq（0 = 尚未发生淘汰）。
    ///
    /// 与 `buffer.front()` 区分：`allocate_ephemeral_seq()` 跳过入环的瞬态事件不推进此水位，
    /// 避免零持久化新会话上客户端以瞬态 seq 重连时被误判为 `Unrecoverable`。
    evicted_through: u64,
    /// 已持久化的最大 `EventStore` seq（0 = 无持久化）。
    durable_seq: u64,
    /// 通过 `seed` 播种的重启前持久化最大 seq（此区间内 `cursor_seq == persisted_seq`）。
    seeded_durable: u64,
    /// 进程内 `cursor_seq -> persisted_seq` 检查点表。
    cursor_to_durable: BTreeMap<u64, u64>,
    /// 进程内 `persisted_seq -> cursor_seq` 反向映射表。
    durable_to_cursor: BTreeMap<u64, u64>,
}

impl EventCursor {
    /// 创建 cursor 管理器。
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            buffer: VecDeque::with_capacity(cap),
            capacity: cap,
            next_seq: 1,
            evicted_through: 0,
            durable_seq: 0,
            seeded_durable: 0,
            cursor_to_durable: BTreeMap::new(),
            durable_to_cursor: BTreeMap::new(),
        }
    }

    /// 为高频瞬态事件（`Token`/`ReasoningDelta`/`LlmRetrying`）分配单调 seq 但不写入内存重放环，
    /// 避免长输出冲刷 1024 槽状态历史环并消除每 token 的 `serde_json::Value` 堆分配。
    pub fn allocate_ephemeral_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    /// 追加事件，返回分配的 cursor seq。
    pub fn push(&mut self, event: serde_json::Value) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        if self.buffer.len() >= self.capacity
            && let Some((evicted_seq, _)) = self.buffer.pop_front()
        {
            self.evicted_through = self.evicted_through.max(evicted_seq);
        }
        self.buffer.push_back((seq, event));
        seq
    }

    /// 追加事件并在该事件首次推进持久化进度时登记 `cursor_seq <-> persisted_seq` 检查点映射。
    pub fn push_with_durable(
        &mut self,
        event: serde_json::Value,
        persisted_seq: Option<u64>,
    ) -> u64 {
        let cursor_seq = self.push(event);
        if let Some(p_seq) = persisted_seq
            && p_seq > self.durable_seq
        {
            if self.cursor_to_durable.len() >= MAX_DURABLE_MAPPINGS
                && let Some((&oldest_c, &oldest_p)) = self.cursor_to_durable.iter().next()
            {
                self.cursor_to_durable.remove(&oldest_c);
                self.durable_to_cursor.remove(&oldest_p);
            }
            self.cursor_to_durable.insert(cursor_seq, p_seq);
            self.durable_to_cursor.insert(p_seq, cursor_seq);
            self.durable_seq = p_seq;
        }
        cursor_seq
    }

    /// 返回当前已记录的最大持久化 seq。
    #[must_use]
    pub fn durable_seq(&self) -> u64 {
        self.durable_seq
    }

    /// 将客户端携带的 cursor `after_seq` 换算为 `EventStore::load_after` 所需的持久化 seq。
    ///
    /// 返回 `None` 表示不可通过持久化流恢复（无持久化数据或游标超出已知范围）。
    #[must_use]
    pub fn translate_cursor_to_durable(&self, after_cursor_seq: u64) -> Option<u64> {
        if self.durable_seq == 0 {
            return None;
        }
        if after_cursor_seq == 0 {
            return Some(0);
        }
        if after_cursor_seq <= self.seeded_durable {
            return Some(after_cursor_seq);
        }
        if self.cursor_to_durable.is_empty() {
            return (after_cursor_seq <= self.durable_seq).then_some(after_cursor_seq);
        }
        if after_cursor_seq >= self.next_seq {
            return None;
        }
        let mapped = self
            .cursor_to_durable
            .range(..=after_cursor_seq)
            .next_back()
            .map_or(self.seeded_durable, |(_, &p_seq)| p_seq);
        Some(mapped)
    }

    /// [`Self::translate_cursor_to_durable`] 的兼容别名（供服务端 durable recovery 调用）。
    #[must_use]
    pub fn durable_after_for_cursor(&self, after_cursor_seq: u64) -> Option<u64> {
        self.translate_cursor_to_durable(after_cursor_seq)
    }

    /// 将 `EventStore` 持久化序号映射回对外 SSE cursor 序号（未命中则原样返回）。
    #[must_use]
    pub fn cursor_seq_for_durable(&self, persisted_seq: u64) -> u64 {
        self.durable_to_cursor
            .get(&persisted_seq)
            .copied()
            .unwrap_or(persisted_seq)
    }

    /// 从 `after_seq` 之后重放事件（不含 `after_seq`）。
    ///
    /// 返回 `None` 表示 `after_seq` 已从 ring buffer evict 且不可恢复
    /// （需发 `RehydrateRequired`）。
    #[must_use]
    pub fn replay_after(&self, after_seq: u64) -> Option<Vec<&serde_json::Value>> {
        match self.classify_replay(after_seq) {
            ReplayOutcome::Buffer(v) => Some(v.into_iter().map(|(_, ev)| ev).collect()),
            ReplayOutcome::NeedsDurable => Some(vec![]),
            ReplayOutcome::Unrecoverable => None,
        }
    }

    /// 从 `after_seq` 之后重放事件（含 seq 编号，供 SSE `id:` 字段用）。
    ///
    /// 与 `replay_after` 的区别：返回 `(seq, &Value)` 元组，SSE 流用 seq 设置
    /// `id:` 字段，客户端 `Last-Event-ID` header 据此恢复。
    ///
    /// 返回 `None` 表示 `after_seq` 已 evict 且不可恢复（需发 `RehydrateRequired`）。
    #[must_use]
    pub fn replay_after_with_seq(&self, after_seq: u64) -> Option<Vec<(u64, &serde_json::Value)>> {
        match self.classify_replay(after_seq) {
            ReplayOutcome::Buffer(v) => Some(v),
            // 兼容旧二态 API：durable 可恢复场景返回空列表
            ReplayOutcome::NeedsDurable => Some(vec![]),
            ReplayOutcome::Unrecoverable => None,
        }
    }

    /// 返回内存 ring buffer 中所有 `seq > after_seq` 的克隆事件（供 durable recovery 无缝衔接重启后非持久化实时事件）。
    #[must_use]
    pub fn buffered_after(&self, after_seq: u64) -> Vec<(u64, serde_json::Value)> {
        self.buffer
            .iter()
            .filter(|(seq, _)| *seq > after_seq)
            .map(|(seq, ev)| (*seq, ev.clone()))
            .collect()
    }

    /// 三态重放分类（供 server 区分 buffer / durable / unrecoverable）。
    #[must_use]
    pub fn classify_replay(&self, after_seq: u64) -> ReplayOutcome<'_> {
        // 服务重启后只要客户端断点落在重启前已持久化区间内（`after_seq < seeded_durable`），
        // 无论内存 buffer 是否已写入新事件，都必须先走 durable recovery，防止静默丢失 `after_seq+1..=seeded_durable`。
        if after_seq > 0 && after_seq < self.seeded_durable {
            return ReplayOutcome::NeedsDurable;
        }
        // 仅当 after_seq 落在真正被 ring buffer 淘汰的区间内，才转交 durable recovery 或判不可恢复；
        // 由 `allocate_ephemeral_seq` 跳过的瞬态事件间隙绝不触发误判 `Unrecoverable`。
        if after_seq > 0 && after_seq <= self.evicted_through {
            if self.translate_cursor_to_durable(after_seq).is_some() {
                return ReplayOutcome::NeedsDurable;
            }
            return ReplayOutcome::Unrecoverable;
        }
        let start = after_seq + 1;
        let result: Vec<(u64, &serde_json::Value)> = self
            .buffer
            .iter()
            .filter(|(seq, _)| *seq >= start)
            .map(|(seq, event)| (*seq, event))
            .collect();
        ReplayOutcome::Buffer(result)
    }

    /// 当前最大 seq。
    #[must_use]
    pub fn current_seq(&self) -> u64 {
        self.next_seq.saturating_sub(1)
    }

    /// 播种 seq 空间（懒恢复会话跨重启续接，幂等）。
    pub fn seed(&mut self, persisted_seq: u64) {
        self.next_seq = self.next_seq.max(persisted_seq.saturating_add(1));
        self.durable_seq = self.durable_seq.max(persisted_seq);
        self.seeded_durable = self.seeded_durable.max(persisted_seq);
    }

    /// 更新 durable seq（持久化完成后调用）。
    pub fn set_durable(&mut self, seq: u64) {
        self.durable_seq = seq;
    }
}

impl Default for EventCursor {
    fn default() -> Self {
        Self::new(1024)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn push_assigns_sequential_ids() {
        let mut cursor = EventCursor::new(64);
        let s1 = cursor.push(serde_json::json!({"a": 1}));
        let s2 = cursor.push(serde_json::json!({"a": 2}));
        assert_eq!(s1, 1);
        assert_eq!(s2, 2);
        assert_eq!(cursor.current_seq(), 2);
    }

    #[test]
    fn replay_after_returns_later_events() {
        let mut cursor = EventCursor::new(64);
        cursor.push(serde_json::json!({"n": 1}));
        cursor.push(serde_json::json!({"n": 2}));
        cursor.push(serde_json::json!({"n": 3}));
        let replay = cursor.replay_after(1).unwrap();
        assert_eq!(replay.len(), 2);
    }

    #[test]
    fn replay_from_zero_returns_all() {
        let mut cursor = EventCursor::new(64);
        cursor.push(serde_json::json!({"n": 1}));
        cursor.push(serde_json::json!({"n": 2}));
        let replay = cursor.replay_after(0).unwrap();
        assert_eq!(replay.len(), 2);
    }

    #[test]
    fn evicted_old_events_unrecoverable() {
        let mut cursor = EventCursor::new(2);
        cursor.push(serde_json::json!({"n": 1}));
        cursor.push(serde_json::json!({"n": 2}));
        cursor.push(serde_json::json!({"n": 3})); // evicts seq=1
        // after_seq=1 已 evict，无 durable → None
        assert!(cursor.replay_after(1).is_none());
    }

    #[test]
    fn fe1_classify_replay_distinguishes_durable_from_unrecoverable() {
        // 场景 A：evict 且 ≤ durable → NeedsDurable（旧 API 返回 Some(vec![])，
        // 调用方提前返回空重放致 EventStore 恢复死代码）
        let mut cursor = EventCursor::new(2);
        cursor.push(serde_json::json!({"n": 1}));
        cursor.push(serde_json::json!({"n": 2}));
        cursor.push(serde_json::json!({"n": 3})); // evicts seq=1
        cursor.set_durable(2);
        assert!(matches!(
            cursor.classify_replay(1),
            ReplayOutcome::NeedsDurable
        ));
        // buffer 命中（含"无新事件"的空列表）
        assert!(matches!(
            cursor.classify_replay(0),
            ReplayOutcome::Buffer(_)
        ));
        assert!(matches!(
            cursor.classify_replay(3),
            ReplayOutcome::Buffer(_)
        ));
        // 场景 B：evict 且 > durable（此处 durable=0）→ Unrecoverable
        let mut cursor2 = EventCursor::new(2);
        cursor2.push(serde_json::json!({"n": 1}));
        cursor2.push(serde_json::json!({"n": 2}));
        cursor2.push(serde_json::json!({"n": 3})); // evicts seq=1
        assert!(matches!(
            cursor2.classify_replay(1),
            ReplayOutcome::Unrecoverable
        ));
    }

    #[test]
    fn ephemeral_tokens_map_accurately_to_durable_checkpoints() {
        let mut cursor = EventCursor::new(4);
        // Persisted event 1 at cursor seq 1
        let c1 = cursor.push_with_durable(serde_json::json!({"type": "message_appended"}), Some(1));
        assert_eq!(c1, 1);
        // 10 ephemeral tokens evict c1 and early tokens from the 4-slot ring buffer
        for i in 0..10 {
            cursor.push_with_durable(serde_json::json!({"type": "token", "i": i}), None);
        }
        // Persisted event 2 at cursor seq 12
        let c2 = cursor.push_with_durable(serde_json::json!({"type": "turn_end"}), Some(2));
        assert_eq!(c2, 12);

        // Client disconnected at evicted token cursor seq 5 (between persisted 1 and persisted 2)
        assert!(matches!(
            cursor.classify_replay(5),
            ReplayOutcome::NeedsDurable
        ));
        assert_eq!(cursor.translate_cursor_to_durable(5), Some(1));
        assert_eq!(cursor.cursor_seq_for_durable(2), 12);
    }

    #[test]
    fn ephemeral_seq_skip_does_not_trigger_false_unrecoverable() {
        let mut cursor = EventCursor::new(8);
        // 零持久化新会话先发 3 个瞬态事件（仅分配 seq，不入环），再推 1 个状态事件（seq=4）
        assert_eq!(cursor.allocate_ephemeral_seq(), 1);
        assert_eq!(cursor.allocate_ephemeral_seq(), 2);
        assert_eq!(cursor.allocate_ephemeral_seq(), 3);
        let s4 = cursor.push(serde_json::json!({"type": "tool_call_started"}));
        assert_eq!(s4, 4);

        // 客户端在 seq=2 断线重连：环内未发生任何淘汰，应返回 Buffer([seq=4]) 而非 Unrecoverable
        match cursor.classify_replay(2) {
            ReplayOutcome::Buffer(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].0, 4);
            }
            other => panic!("expected Buffer([4]), got {other:?}"),
        }
    }

    #[test]
    fn post_restart_empty_buffer_routes_older_cursor_to_durable() {
        let mut cursor = EventCursor::new(64);
        cursor.seed(10);
        assert!(matches!(
            cursor.classify_replay(5),
            ReplayOutcome::NeedsDurable
        ));
        assert_eq!(cursor.translate_cursor_to_durable(5), Some(5));
        assert!(matches!(
            cursor.classify_replay(10),
            ReplayOutcome::Buffer(ref v) if v.is_empty()
        ));
    }

    #[test]
    fn post_restart_non_empty_buffer_still_routes_older_cursor_to_durable() {
        let mut cursor = EventCursor::new(64);
        cursor.seed(10);
        // 重启后已推入 1 条新的内存事件（buffer 不再为空，但 6..=10 仅存在于 EventStore）
        let s11 = cursor.push(serde_json::json!({"type": "tool_call_started"}));
        assert_eq!(s11, 11);
        assert!(matches!(
            cursor.classify_replay(5),
            ReplayOutcome::NeedsDurable
        ));
        assert_eq!(cursor.translate_cursor_to_durable(5), Some(5));
        let tail = cursor.buffered_after(10);
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].0, 11);
    }
}
