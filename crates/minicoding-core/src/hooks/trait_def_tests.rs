#![allow(clippy::pedantic)]
use super::*;

#[test]
fn event_supports_async_rewake() {
    assert!(HookEvent::PostToolUse.supports_async_rewake());
    assert!(HookEvent::PostToolUseFailure.supports_async_rewake());
    assert!(HookEvent::Stop.supports_async_rewake());
    assert!(!HookEvent::PreToolUse.supports_async_rewake());
    assert!(!HookEvent::SessionStart.supports_async_rewake());
    assert!(!HookEvent::PermissionRequest.supports_async_rewake());
}

#[test]
fn event_can_block() {
    assert!(HookEvent::UserPromptSubmit.can_block());
    assert!(HookEvent::PreToolUse.can_block());
    assert!(HookEvent::Stop.can_block());
    assert!(HookEvent::PermissionRequest.can_block());
    assert!(!HookEvent::PostToolUse.can_block());
    assert!(!HookEvent::SessionStart.can_block());
}

#[test]
fn event_can_modify() {
    assert!(HookEvent::PreToolUse.can_modify());
    assert!(HookEvent::PostToolUse.can_modify());
    assert!(HookEvent::PostToolUseFailure.can_modify());
    assert!(!HookEvent::Stop.can_modify());
    assert!(!HookEvent::SessionStart.can_modify());
}

#[test]
fn matcher_matches_event_only() {
    let m = HookMatcher::for_events(vec![HookEvent::PreToolUse, HookEvent::PostToolUse]);
    assert!(m.matches_event(HookEvent::PreToolUse));
    assert!(m.matches_event(HookEvent::PostToolUse));
    assert!(!m.matches_event(HookEvent::Stop));
}

#[test]
fn matcher_matches_all_tools_when_none() {
    let m = HookMatcher::for_events(vec![HookEvent::PreToolUse]);
    assert!(m.matches(HookEvent::PreToolUse, Some("fs.write")));
    assert!(m.matches(HookEvent::PreToolUse, Some("shell.run")));
}

#[test]
fn matcher_matches_specific_tools() {
    let m = HookMatcher::for_tools(
        vec![HookEvent::PreToolUse],
        vec!["fs.write".to_string(), "fs.edit".to_string()],
    );
    assert!(m.matches(HookEvent::PreToolUse, Some("fs.write")));
    assert!(m.matches(HookEvent::PreToolUse, Some("fs.edit")));
    assert!(!m.matches(HookEvent::PreToolUse, Some("shell.run")));
}

#[test]
fn matcher_glob_star() {
    let m = HookMatcher::for_tools(vec![HookEvent::PreToolUse], vec!["fs.*".to_string()]);
    assert!(m.matches(HookEvent::PreToolUse, Some("fs.write")));
    assert!(m.matches(HookEvent::PreToolUse, Some("fs.read")));
    assert!(m.matches(HookEvent::PreToolUse, Some("fs.list")));
    assert!(!m.matches(HookEvent::PreToolUse, Some("shell.run")));
}

#[test]
fn matcher_glob_pipe() {
    let m = HookMatcher::for_tools(
        vec![HookEvent::PreToolUse],
        vec!["fs.write|fs.edit".to_string()],
    );
    assert!(m.matches(HookEvent::PreToolUse, Some("fs.write")));
    assert!(m.matches(HookEvent::PreToolUse, Some("fs.edit")));
    assert!(!m.matches(HookEvent::PreToolUse, Some("fs.read")));
}

#[test]
fn matcher_non_tool_event_ignores_tool_filter() {
    let m = HookMatcher::for_tools(vec![HookEvent::SessionStart], vec!["fs.write".to_string()]);
    assert!(m.matches(HookEvent::SessionStart, None));
    assert!(m.matches(HookEvent::SessionStart, Some("anything")));
}

#[test]
fn glob_match_exact() {
    assert!(single_glob_match("fs.write", "fs.write"));
    assert!(!single_glob_match("fs.write", "fs.read"));
}

#[test]
fn glob_match_wildcard() {
    assert!(single_glob_match("fs.*", "fs.write"));
    assert!(single_glob_match("fs.*", "fs.read"));
    assert!(!single_glob_match("fs.*", "shell.run"));
    assert!(single_glob_match("*", "anything"));
    assert!(single_glob_match("*.rs", "main.rs"));
    assert!(!single_glob_match("*.rs", "main.ts"));
}

#[test]
fn glob_match_pipe() {
    assert!(glob_match("fs.write|fs.edit", "fs.write"));
    assert!(glob_match("fs.write|fs.edit", "fs.edit"));
    assert!(!glob_match("fs.write|fs.edit", "fs.read"));
}

#[test]
fn hook_output_continue_default() {
    let out = HookOutput::continue_();
    assert_eq!(out.decision, HookDecision::Continue);
    assert!(out.reason.is_none());
    assert!(out.modify_input.is_none());
    assert!(out.inject_context.is_none());
}

#[test]
fn hook_output_allow_with_reason() {
    let out = HookOutput::allow("auto-approved");
    assert_eq!(out.decision, HookDecision::Allow);
    assert_eq!(out.reason.as_deref(), Some("auto-approved"));
}

#[test]
fn hook_output_deny_with_reason() {
    let out = HookOutput::deny("blocked by hook");
    assert_eq!(out.decision, HookDecision::Deny);
    assert_eq!(out.reason.as_deref(), Some("blocked by hook"));
}

#[test]
fn hook_output_inject() {
    let out = HookOutput::inject("sprint context");
    assert_eq!(out.decision, HookDecision::Continue);
    assert_eq!(out.inject_context.as_deref(), Some("sprint context"));
}

#[test]
fn noop_registry_returns_empty() {
    let reg = NoopHookRegistry;
    assert!(reg.for_event(HookEvent::PreToolUse).is_empty());
    assert_eq!(reg.count(), 0);
}

#[test]
fn hook_input_new_minimal() {
    let input = HookInput::new(
        HookEvent::SessionStart,
        "sess_01H",
        1,
        Utf8PathBuf::from("/tmp"),
    );
    assert_eq!(input.event, HookEvent::SessionStart);
    assert_eq!(input.turn, 1);
    assert!(input.tool.is_none());
    assert!(input.side_effect.is_none());
    assert!(input.verdict.is_none());
}

struct StaticHook {
    name: String,
    matcher: HookMatcher,
    output: HookOutput,
}

impl Hook for StaticHook {
    fn name(&self) -> &str {
        &self.name
    }
    fn matcher(&self) -> &HookMatcher {
        &self.matcher
    }
    fn run(&self, _input: HookInput) -> BoxFuture<'_, Result<HookOutput, HookError>> {
        let out = self.output.clone();
        Box::pin(async move { Ok(out) })
    }
}

#[test]
fn on_hook_error_default_is_continue() {
    assert_eq!(OnHookError::default(), OnHookError::Continue);
}

#[test]
fn hook_decision_default_is_continue() {
    assert_eq!(HookDecision::default(), HookDecision::Continue);
}

#[test]
fn dispatch_config_default_values() {
    let cfg = DispatchConfig::default();
    assert_eq!(cfg.on_error, OnHookError::Continue);
    assert_eq!(cfg.timeout, std::time::Duration::from_secs(30));
    assert!(cfg.builtin_deny.is_none());
}

#[test]
fn dispatch_result_default_is_empty() {
    let r = DispatchResult::default();
    assert_eq!(r.decision, HookDecision::Continue);
    assert!(r.reason.is_none());
    assert!(r.modify_input.is_none());
    assert!(
        r.inject_contexts.is_empty(),
        "expected empty: r.inject_contexts"
    );
    assert!(
        r.exit_messages.is_empty(),
        "expected empty: r.exit_messages"
    );
    assert!(r.async_rewake.is_none());
    assert!(r.errors.is_empty(), "expected empty: r.errors");
    assert!(r.fatal_error.is_none());
}

#[test]
fn hook_output_default_is_continue() {
    let out = HookOutput::default();
    assert_eq!(out.decision, HookDecision::Continue);
    assert!(out.reason.is_none());
}

#[test]
fn on_hook_error_serde_lowercase() {
    assert_eq!(
        serde_json::to_string(&OnHookError::Continue).expect("ser"),
        "\"continue\""
    );
    assert_eq!(
        serde_json::to_string(&OnHookError::Deny).expect("ser"),
        "\"deny\""
    );
    assert_eq!(
        serde_json::to_string(&OnHookError::Fail).expect("ser"),
        "\"fail\""
    );
}

#[test]
fn hook_decision_serde_snake_case() {
    assert_eq!(
        serde_json::to_string(&HookDecision::Allow).expect("ser"),
        "\"allow\""
    );
    assert_eq!(
        serde_json::to_string(&HookDecision::Deny).expect("ser"),
        "\"deny\""
    );
    assert_eq!(
        serde_json::to_string(&HookDecision::Ask).expect("ser"),
        "\"ask\""
    );
    assert_eq!(
        serde_json::to_string(&HookDecision::Continue).expect("ser"),
        "\"continue\""
    );
}

#[test]
fn async_rewake_spec_serde_round_trip() {
    let spec = AsyncRewakeSpec {
        estimated_duration_sec: 30,
        description: "cargo audit".to_string(),
    };
    let json = serde_json::to_string(&spec).expect("ser");
    let back: AsyncRewakeSpec = serde_json::from_str(&json).expect("de");
    assert_eq!(back.estimated_duration_sec, 30);
    assert_eq!(back.description, "cargo audit");
}

#[test]
fn hook_input_serde_round_trip_minimal() {
    let input = HookInput::new(
        HookEvent::SessionStart,
        "sess-1",
        1,
        Utf8PathBuf::from("/tmp"),
    );
    let json = serde_json::to_string(&input).expect("ser");
    let back: HookInput = serde_json::from_str(&json).expect("de");
    assert_eq!(back.event, HookEvent::SessionStart);
    assert_eq!(back.session_id, "sess-1");
    assert_eq!(back.turn, 1);
    assert!(back.tool.is_none());
    assert!(back.side_effect.is_none());
    assert!(back.verdict.is_none());
}

#[test]
fn hook_input_serde_round_trip_full() {
    let mut input = HookInput::new(
        HookEvent::PreToolUse,
        "sess-1",
        1,
        Utf8PathBuf::from("/tmp"),
    );
    input.tool = Some(ToolCall {
        id: "c1".to_string(),
        name: "fs.write".to_string(),
        input: serde_json::json!({"path": "main.rs"}),
    });
    input.side_effect = Some(SideEffect::FileWrite);
    input.verdict = Some(VerdictSerde::Ask {
        tool: "fs.write".to_string(),
        summary: "writing main.rs".to_string(),
    });
    input.extras = serde_json::json!({"tokens_before": 100});
    let json = serde_json::to_string(&input).expect("ser");
    let back: HookInput = serde_json::from_str(&json).expect("de");
    assert_eq!(back.event, HookEvent::PreToolUse);
    assert!(back.tool.is_some());
    assert_eq!(back.side_effect, Some(SideEffect::FileWrite));
    assert!(back.verdict.is_some());
    assert_eq!(back.extras["tokens_before"], 100);
}

#[test]
fn hook_output_serde_round_trip_full() {
    let out = HookOutput {
        decision: HookDecision::Deny,
        reason: Some("blocked".to_string()),
        modify_input: Some(serde_json::json!({"path": "alt.rs"})),
        inject_context: Some("ctx".to_string()),
        exit_message: Some("bye".to_string()),
        async_rewake: Some(AsyncRewakeSpec {
            estimated_duration_sec: 5,
            description: "task".to_string(),
        }),
    };
    let json = serde_json::to_string(&out).expect("ser");
    let back: HookOutput = serde_json::from_str(&json).expect("de");
    assert_eq!(back.decision, HookDecision::Deny);
    assert_eq!(back.reason.as_deref(), Some("blocked"));
    assert!(back.modify_input.is_some());
    assert_eq!(back.inject_context.as_deref(), Some("ctx"));
    assert_eq!(back.exit_message.as_deref(), Some("bye"));
    assert!(back.async_rewake.is_some());
}

#[test]
fn hook_output_skip_serializing_none_fields() {
    let out = HookOutput::continue_();
    let json = serde_json::to_string(&out).expect("ser");
    assert!(!json.contains("reason"));
    assert!(!json.contains("modify_input"));
    assert!(!json.contains("inject_context"));
    assert!(!json.contains("exit_message"));
    assert!(!json.contains("async_rewake"));
}

#[test]
fn hook_output_deserialize_missing_decision_uses_default() {
    let json = r#"{}"#;
    let out: HookOutput = serde_json::from_str(json).expect("de");
    assert_eq!(out.decision, HookDecision::Continue);
}

#[test]
fn noop_registry_register_is_noop() {
    let reg = NoopHookRegistry;
    let hook: Arc<dyn Hook> = Arc::new(StaticHook {
        name: "test".to_string(),
        matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
        output: HookOutput::continue_(),
    });
    reg.register(hook);
    assert_eq!(reg.count(), 0);
    assert!(reg.for_event(HookEvent::PreToolUse).is_empty());
}

struct MinimalRegistry {
    hooks: std::sync::Mutex<Vec<Arc<dyn Hook>>>,
}
impl MinimalRegistry {
    fn new() -> Self {
        Self {
            hooks: std::sync::Mutex::new(Vec::new()),
        }
    }
}
impl HookRegistry for MinimalRegistry {
    fn register(&self, hook: Arc<dyn Hook>) {
        self.hooks.lock().unwrap().push(hook);
    }
    fn for_event(&self, event: HookEvent) -> Vec<Arc<dyn Hook>> {
        self.hooks
            .lock()
            .unwrap()
            .iter()
            .filter(|h| h.matcher().matches_event(event))
            .cloned()
            .collect()
    }
    fn count(&self) -> usize {
        self.hooks.lock().unwrap().len()
    }
    fn dispatch(
        &self,
        _input: HookInput,
        _config: DispatchConfig,
    ) -> crate::provider::BoxFuture<'_, DispatchResult> {
        unreachable!("for_event_with_tool 测试不调用 dispatch");
    }
}

#[test]
fn for_event_with_tool_filters_by_matcher() {
    let reg = MinimalRegistry::new();
    reg.register(Arc::new(StaticHook {
        name: "fs-hook".to_string(),
        matcher: HookMatcher::for_tools(vec![HookEvent::PreToolUse], vec!["fs.write".to_string()]),
        output: HookOutput::continue_(),
    }));
    reg.register(Arc::new(StaticHook {
        name: "all-hook".to_string(),
        matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
        output: HookOutput::continue_(),
    }));
    assert_eq!(reg.for_event(HookEvent::PreToolUse).len(), 2);
    let with_none = reg.for_event_with_tool(HookEvent::PreToolUse, None);
    assert_eq!(with_none.len(), 2);
    let with_fs = reg.for_event_with_tool(HookEvent::PreToolUse, Some("fs.write"));
    assert_eq!(with_fs.len(), 2);
    let with_shell = reg.for_event_with_tool(HookEvent::PreToolUse, Some("shell.run"));
    assert_eq!(with_shell.len(), 1);
    assert_eq!(with_shell[0].name(), "all-hook");
}

#[test]
fn glob_match_single_star_only() {
    assert!(single_glob_match("*", "anything"));
    assert!(single_glob_match("*", ""));
}

#[test]
fn glob_match_multiple_stars() {
    assert!(single_glob_match("a*c*e", "abcde"));
    assert!(single_glob_match("a*c*e", "abbbcccde"));
    assert!(!single_glob_match("a*c*e", "abcd"));
    assert!(single_glob_match("a*b*c", "axxbyyyc"));
}

#[test]
fn glob_match_pipe_with_whitespace() {
    assert!(glob_match("fs.write | fs.edit", "fs.write"));
    assert!(glob_match("fs.write | fs.edit", "fs.edit"));
    assert!(!glob_match("fs.write | fs.edit", "fs.read"));
}

#[test]
fn matcher_for_tools_constructor() {
    let m = HookMatcher::for_tools(vec![HookEvent::PostToolUse], vec!["shell.run".to_string()]);
    assert_eq!(m.events.len(), 1);
    assert!(m.tools.is_some());
    assert_eq!(m.tools.as_ref().expect("tools").len(), 1);
}

#[test]
fn matcher_matches_unsubscribed_event() {
    let m = HookMatcher::for_events(vec![HookEvent::PreToolUse]);
    assert!(!m.matches(HookEvent::PostToolUse, Some("fs.write")));
}
