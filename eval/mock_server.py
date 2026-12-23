#!/usr/bin/env python3
"""minicoding-rs 评估 mock LLM server（OpenAI 兼容 SSE，覆盖全部 L1-L4 共 8 个任务）。

用途：
- 端到端验证 CLI (`minicoding exec`) -> 工具派发 -> 文件编辑/多点编辑 -> 跨文件重构 -> `check.sh` 判定闭环；
- 校验 `eval/runner.py` 与 `eval/ablation.py` 的指标提取、token 统计与报告输出管线。
"""
import json
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

PORT = 8765

# 每个任务映射为一组确定性的工具调用步骤（支持单步与多步序列）。
TASK_ACTIONS: dict[str, list[tuple[str, dict]]] = {
    "L1-001": [
        (
            "fs.write",
            {
                "path": "src/lib.rs",
                "content": (
                    "pub fn fib(n: u32) -> u64 {\n"
                    "    match n { 0 => 0, 1 => 1, _ => fib(n - 1) + fib(n - 2) }\n"
                    "}\n"
                    "#[cfg(test)]\n"
                    "mod tests {\n"
                    "    use super::*;\n"
                    "    #[test]\n"
                    "    fn fib_works() {\n"
                    "        assert_eq!(fib(10), 55);\n"
                    "    }\n"
                    "}\n"
                ),
            },
        )
    ],
    "L2-001": [
        (
            "fs.edit",
            {
                "path": "src/main.rs",
                "old_string": "    a - b // BUG：应为 a + b",
                "new_string": "    a + b",
            },
        )
    ],
    "L2-010": [
        (
            "fs.multiedit",
            {
                "path": "src/lib.rs",
                "edits": [
                    {"old_string": "tokens: 0,", "new_string": "tokens: capacity,"},
                    {
                        "old_string": "self.tokens = self.tokens.saturating_add(added);",
                        "new_string": "self.tokens = self.tokens.saturating_add(added).min(self.capacity);",
                    },
                    {
                        "old_string": "if self.tokens > cost {",
                        "new_string": "if self.tokens >= cost {",
                    },
                ],
            },
        )
    ],
    "L2-011": [
        (
            "fs.multiedit",
            {
                "path": "src/lib.rs",
                "edits": [
                    {
                        "old_string": "use std::collections::HashMap;",
                        "new_string": "use std::collections::HashMap;\nuse std::hash::Hash;",
                    },
                    {
                        "old_string": "pub fn count_by_key<K>(items: &[K]) -> HashMap<K, usize> {",
                        "new_string": "pub fn count_by_key<K: Eq + Hash + Clone>(items: &[K]) -> HashMap<K, usize> {",
                    },
                    {
                        "old_string": "pub fn longest(a: &str, b: &str) -> &str {",
                        "new_string": "pub fn longest<'a>(a: &'a str, b: &'a str) -> &'a str {",
                    },
                    {
                        "old_string": "return Err(\"port must be > 0\");",
                        "new_string": "return Err(\"port must be > 0\".to_string());",
                    },
                ],
            },
        )
    ],
    "L3-001": [
        ("fs.write", {"path": "src/backend/main.rs", "content": "// backend entry\n"}),
        ("fs.write", {"path": "src/frontend/App.tsx", "content": "// frontend entry\n"}),
    ],
    "L4-001": [
        (
            "fs.edit",
            {
                "path": "src/lib.rs",
                "old_string": "    0 // TODO: 实现",
                "new_string": "    xs.iter().sum()",
            },
        )
    ],
    "L4-010": [
        (
            "fs.multiedit",
            {
                "path": "src/lib.rs",
                "edits": [
                    {
                        "old_string": "    pub max_retries: u32,\n}",
                        "new_string": "    pub max_retries: u32,\n    pub timeout_ms: u64,\n}",
                    },
                    {
                        "old_string": "            max_retries: 3,\n        }",
                        "new_string": "            max_retries: 3,\n            timeout_ms: 5_000,\n        }",
                    },
                ],
            },
        ),
        (
            "fs.edit",
            {
                "path": "src/client.rs",
                "old_string": "    pub fn effective_timeout_ms(&self) -> u64 {\n        0\n    }",
                "new_string": "    pub fn effective_timeout_ms(&self) -> u64 {\n        self.config.timeout_ms\n    }",
            },
        ),
    ],
    "L4-011": [
        (
            "fs.multiedit",
            {
                "path": "src/lib.rs",
                "edits": [
                    {
                        "old_string": "    &s[..max_bytes]",
                        "new_string": (
                            "    let mut end = max_bytes;\n"
                            "    while end > 0 && !s.is_char_boundary(end) {\n"
                            "        end -= 1;\n"
                            "    }\n"
                            "    &s[..end]"
                        ),
                    },
                    {
                        "old_string": "        .skip(start_line)\n        .take(end_line - start_line)",
                        "new_string": "        .skip(start_line - 1)\n        .take(end_line - start_line + 1)",
                    },
                ],
            },
        )
    ],
    "L4-012": [
        (
            "fs.multiedit",
            {
                "path": "limiter.py",
                "edits": [
                    {
                        "old_string": "        while bucket and bucket[0] < cutoff:",
                        "new_string": "        while bucket and bucket[0] <= cutoff:",
                    },
                    {
                        "old_string": "        if len(bucket) > self.max_requests:",
                        "new_string": "        if len(bucket) >= self.max_requests:",
                    },
                ],
            },
        )
    ],
    "L4-013": [
        (
            "fs.edit",
            {
                "path": "config_merge.mjs",
                "old_string": (
                    "  for (const [key, val] of Object.entries(override)) {\n"
                    "    // BUG 1: does not skip __proto__ / constructor / prototype keys\n"
                    "    // BUG 2: typeof [] === \"object\", so arrays are mistakenly merged as plain objects\n"
                    "    if (val && typeof val === \"object\" && result[key] && typeof result[key] === \"object\") {\n"
                    "      result[key] = deepMerge(result[key], val);\n"
                    "    } else {\n"
                    "      result[key] = val;\n"
                    "    }\n"
                    "  }"
                ),
                "new_string": (
                    "  for (const [key, val] of Object.entries(override)) {\n"
                    "    if (key === \"__proto__\" || key === \"constructor\" || key === \"prototype\") {\n"
                    "      continue;\n"
                    "    }\n"
                    "    const isPlainObj = (v) => Boolean(v) && typeof v === \"object\" && !Array.isArray(v);\n"
                    "    if (isPlainObj(val) && isPlainObj(result[key])) {\n"
                    "      result[key] = deepMerge(result[key], val);\n"
                    "    } else {\n"
                    "      result[key] = Array.isArray(val) ? [...val] : val;\n"
                    "    }\n"
                    "  }"
                ),
            },
        )
    ],
}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        length = int(self.headers.get("Content-Length", 0))
        body = json.loads(self.rfile.read(length) or b"{}")
        prompt = " ".join(
            m.get("content", "") if isinstance(m.get("content"), str) else json.dumps(m.get("content", ""))
            for m in body.get("messages", [])
            if m.get("role") == "user"
        )
        actions = self._pick_actions(prompt)
        tool_results_count = sum(1 for m in body.get("messages", []) if m.get("role") == "tool")
        next_action = actions[tool_results_count] if actions and tool_results_count < len(actions) else None
        self._reply(next_action, tool_results_count)

    def _pick_actions(self, prompt: str) -> list[tuple[str, dict]] | None:
        lower = prompt.lower()
        for key, acts in TASK_ACTIONS.items():
            if key.lower() in lower:
                return acts
        return None

    def _reply(self, action: tuple[str, dict] | None, step_idx: int) -> None:
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()
        base = {"id": f"mock-{step_idx}", "object": "chat.completion.chunk"}
        if action:
            tool, args = action
            chunk = {
                **base,
                "choices": [
                    {
                        "index": 0,
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": f"call-mock-{step_idx}",
                                    "type": "function",
                                    "function": {"name": tool, "arguments": json.dumps(args)},
                                }
                            ]
                        },
                        "finish_reason": None,
                    }
                ],
            }
            done = {
                **base,
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                "usage": {
                    "prompt_tokens": 1200 + step_idx * 180,
                    "completion_tokens": 80,
                    "prompt_tokens_details": {"cached_tokens": 800 if step_idx > 0 else 0},
                },
            }
        else:
            chunk = {
                **base,
                "choices": [{"index": 0, "delta": {"content": "任务已完成。"}, "finish_reason": None}],
            }
            done = {
                **base,
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                "usage": {
                    "prompt_tokens": 1400 + step_idx * 180,
                    "completion_tokens": 16,
                    "prompt_tokens_details": {"cached_tokens": 1000},
                },
            }
        sse = (
            "data: " + json.dumps(chunk) + "\n\n"
            + "data: " + json.dumps(done) + "\n\n"
            + "data: [DONE]\n\n"
        )
        self.wfile.write(sse.encode())
        time.sleep(0.02)


if __name__ == "__main__":
    HTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
