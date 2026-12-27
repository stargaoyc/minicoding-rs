#!/usr/bin/env python3
"""从 ~/.minicoding 会话存储（兼容 JSONL 与 SQLite WAL `state.db`）提取评估指标。

每个任务执行前记录存储快照，执行后识别新增或更新的会话，提取：
- steps（LLM 迭代轮次）
- tool_calls（工具调用总数）
- input_tokens / output_tokens / cache_read_tokens / cache_hit_pct
- cost_usd（按模型目录估算费用，可通过 MINICODING_EVAL_PRICE 覆盖）
"""
from __future__ import annotations

import json
import os
import sqlite3
from pathlib import Path

MINICODING_HOME = Path(os.environ.get("MINICODING_HOME", Path.home() / ".minicoding"))
SESSIONS_DIR = MINICODING_HOME / "sessions"
STATE_DB = MINICODING_HOME / "state.db"

# 每 M output token 单价（美元）；可通过 MINICODING_EVAL_PRICE 覆盖。
PRICE_PER_M = {
    "agnes-3.0-flash": 0.30,
    "agnes-2.5-flash": 0.30,
    "gpt-4o": 10.00,
    "gpt-4o-mini": 0.60,
    "deepseek-chat": 1.10,
    "deepseek-reasoner": 2.19,
    "claude-sonnet-4": 15.00,
    "claude-sonnet-4-20250514": 15.00,
    "gemini-2.5-pro": 10.00,
    "gemini-2.5-flash": 0.60,
}


def _empty_metrics() -> dict:
    return {
        "steps": 0,
        "tool_calls": 0,
        "input_tokens": 0,
        "output_tokens": 0,
        "cache_read_tokens": 0,
        "cache_hit_pct": 0.0,
        "cost_usd": 0.0,
        "session": "",
    }


def _sqlite_session_snapshot() -> dict[str, tuple[float, int]]:
    snap: dict[str, tuple[float, int]] = {}
    if not STATE_DB.exists():
        return snap
    try:
        conn = sqlite3.connect(str(STATE_DB), timeout=5.0)
        try:
            conn.execute("PRAGMA query_only = ON")
            cur = conn.execute(
                "SELECT session_id, COUNT(*), MAX(id) FROM messages GROUP BY session_id"
            )
            for sid, cnt, max_id in cur.fetchall():
                snap[f"sqlite:{sid}"] = (float(max_id or 0), int(cnt or 0))
        finally:
            conn.close()
    except sqlite3.Error:
        return {}
    return snap


def session_snapshot() -> dict[str, tuple[float, int]]:
    """返回 `{key: (mtime_or_seq, size_or_count)}` 快照，同时覆盖 JSONL 与 SQLite WAL。"""
    snap = _sqlite_session_snapshot()
    if SESSIONS_DIR.exists():
        for f in SESSIONS_DIR.glob("*.jsonl"):
            if f.name.endswith(".events.jsonl") or f.name == "index.json":
                continue
            st = f.stat()
            snap[f.name] = (st.st_mtime, st.st_size)
    return snap


def extract_metrics(before: dict[str, tuple[float, int]]) -> dict:
    """对比 before 快照，聚合所有新增/更新会话（含子代理会话）的完整指标（优先 SQLite，回退 JSONL）。"""
    after = session_snapshot()
    metrics = _empty_metrics()
    changed_sessions: list[str] = []

    for key, (marker, size) in after.items():
        prev = before.get(key)
        if prev is None or prev[0] < marker or prev[1] < size:
            changed_sessions.append(key)
            if key.startswith("sqlite:"):
                _parse_sqlite_session(key.removeprefix("sqlite:"), metrics)
            else:
                _parse_jsonl_session(SESSIONS_DIR / key, metrics)
    if changed_sessions:
        metrics["session"] = changed_sessions[0]
        metrics["session_count"] = len(changed_sessions)
    _finalize_cache_ratio(metrics)
    return metrics


def _accumulate_message(m: dict, acc: dict) -> None:
    if m.get("role") != "assistant":
        return
    acc["steps"] += 1
    acc["tool_calls"] += len(m.get("tool_calls") or [])
    meta = m.get("metadata") or {}
    acc["output_tokens"] += int(meta.get("tokens") or 0)
    acc["input_tokens"] += int(meta.get("input_tokens") or 0)
    acc["cache_read_tokens"] += int(meta.get("cache_read_tokens") or 0)


def _finalize_cache_ratio(metrics: dict) -> None:
    denom = max(metrics["input_tokens"], metrics["cache_read_tokens"])
    if denom > 0:
        metrics["cache_hit_pct"] = round(
            100.0 * metrics["cache_read_tokens"] / denom, 1
        )


def _parse_jsonl_session(path: Path, metrics: dict) -> None:
    for line in path.read_text(encoding="utf-8", errors="ignore").splitlines():
        try:
            m = json.loads(line)
        except json.JSONDecodeError:
            continue
        _accumulate_message(m, metrics)
    _finalize_cache_ratio(metrics)


def _parse_sqlite_session(session_id: str, metrics: dict) -> None:
    if not STATE_DB.exists():
        return
    try:
        conn = sqlite3.connect(str(STATE_DB), timeout=5.0)
        try:
            conn.execute("PRAGMA query_only = ON")
            cur = conn.execute(
                "SELECT payload_json FROM messages WHERE session_id = ? ORDER BY id ASC",
                (session_id,),
            )
            for (payload,) in cur.fetchall():
                try:
                    m = json.loads(payload)
                except json.JSONDecodeError:
                    continue
                _accumulate_message(m, metrics)
        finally:
            conn.close()
    except sqlite3.Error:
        return
    _finalize_cache_ratio(metrics)


def cost_for(
    model: str,
    output_tokens: int,
    input_tokens: int = 0,
    cache_read_tokens: int = 0,
) -> float:
    out_price = float(os.environ.get("MINICODING_EVAL_PRICE", PRICE_PER_M.get(model, 0.0)))
    # 保守按 output 单价 25% 估算未缓存 input，按 10% 估算 cache_read（兼容无输入统计的旧会话）。
    in_price = out_price * 0.25
    cache_price = in_price * 0.10
    uncached_in = max(input_tokens - cache_read_tokens, 0)
    usd = (
        output_tokens / 1_000_000 * out_price
        + uncached_in / 1_000_000 * in_price
        + cache_read_tokens / 1_000_000 * cache_price
    )
    return round(usd, 5)
