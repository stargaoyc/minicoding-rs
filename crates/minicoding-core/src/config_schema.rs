//! `config.toml` JSON Schema 生成（Draft 2020-12，自 `config.rs` 拆分）。

/// 导出 `config.toml` 的 JSON Schema（Draft 2020-12，供编辑器补全与 `minicoding doctor --schema` 使用）。
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn config_json_schema() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "urn:minicoding-rs:config-schema:v2",
        "title": "minicoding-rs RuntimeConfig",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "revision": { "type": "integer", "minimum": 0, "default": 0 },
            "provider": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "default": { "type": "string", "enum": ["openai", "openai-responses", "anthropic", "ollama"], "default": "openai" },
                    "name": { "type": ["string", "null"] },
                    "api_base": { "type": "string", "default": "https://api.openai.com/v1" },
                    "api_key": { "type": "string" },
                    "model": { "type": "string", "default": "gpt-4o-mini" },
                    "timeout_sec": { "type": "integer", "minimum": 1, "default": 120 },
                    "max_retries": { "type": "integer", "minimum": 0, "default": 3 },
                    "small": {
                        "type": ["object", "null"],
                        "additionalProperties": false,
                        "required": ["model"],
                        "properties": {
                            "model": { "type": "string" },
                            "api_base": { "type": ["string", "null"] },
                            "api_key": { "type": ["string", "null"] }
                        }
                    },
                    "fallbacks": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["model"],
                            "properties": {
                                "kind": { "type": ["string", "null"], "enum": ["openai", "openai-responses", "anthropic", "ollama", null] },
                                "name": { "type": ["string", "null"] },
                                "api_base": { "type": ["string", "null"] },
                                "api_key": { "type": ["string", "null"] },
                                "model": { "type": "string" }
                            }
                        },
                        "default": []
                    },
                    "roles": {
                        "type": "object",
                        "additionalProperties": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["model"],
                            "properties": {
                                "kind": { "type": ["string", "null"], "enum": ["openai", "openai-responses", "anthropic", "ollama", null] },
                                "name": { "type": ["string", "null"] },
                                "api_base": { "type": ["string", "null"] },
                                "api_key": { "type": ["string", "null"] },
                                "model": { "type": "string" }
                            }
                        },
                        "default": {}
                    },
                    "supports_vision": {
                        "type": ["boolean", "null"],
                        "default": null,
                        "description": "Explicitly override multimodal vision capability for custom OpenAI-compatible gateways."
                    }
                }
            },
            "context": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "budget_ratio": { "type": "number", "minimum": 0.1, "maximum": 1.0, "default": 0.85 },
                    "max_tool_iters": { "type": "integer", "minimum": 1, "default": 50 },
                    "turn_timeout_sec": { "type": "integer", "minimum": 1, "default": 600 },
                    "compress": { "type": "boolean", "default": true },
                    "summarize_max_tokens": { "type": "integer", "minimum": 1, "default": 1024 },
                    "summarize_timeout_secs": { "type": "integer", "minimum": 1, "default": 30 },
                    "max_budget_usd": { "type": ["number", "null"], "minimum": 0.0, "default": null },
                    "soft_compact_messages": { "type": "integer", "minimum": 0, "default": 80 }
                }
            },
            "tools": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "enabled_groups": { "type": "array", "items": { "type": "string" } },
                    "fs_max_read_bytes": { "type": "integer", "minimum": 1024, "default": 1_048_576 },
                    "shell_timeout_sec": { "type": "integer", "minimum": 1, "default": 120 },
                    "shell_max_output_bytes": { "type": "integer", "minimum": 1024, "default": 1_048_576 },
                    "repeat_guard_thresholds": { "type": "array", "items": { "type": "integer", "minimum": 1 }, "default": [3, 5, 8] },
                    "parallel_reads": { "type": "integer", "minimum": 0, "default": 8 },
                    "allow_worktree_setup_hook": { "type": "boolean", "default": false },
                    "profile": { "type": "string", "enum": ["minimal", "standard", "full"], "default": "full" },
                    "deferred_tools": { "type": "boolean", "default": true }
                }
            },
            "storage": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "dir": { "type": "string", "default": "~/.minicoding/sessions" },
                    "backend": { "type": "string", "enum": ["sqlite"], "default": "sqlite" }
                }
            },
            "hooks": {
                "type": "object",
                "properties": {
                    "on_hook_error": { "type": "string", "enum": ["continue", "deny", "fail"], "default": "continue" },
                    "default_timeout_sec": { "type": "integer", "minimum": 1, "default": 30 }
                }
            },
            "verify": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "command": { "type": ["string", "null"], "default": null },
                    "max_retries": { "type": "integer", "minimum": 0, "default": 3 },
                    "timeout_sec": { "type": "integer", "minimum": 1, "default": 120 },
                    "review_diff": { "type": "boolean", "default": false }
                }
            }
        }
    })
}
