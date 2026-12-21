#![allow(clippy::pedantic)]
use super::*;
use camino::Utf8PathBuf;
use minicoding_core::hooks::{
    DispatchConfig, HookDecision, HookInput, HookMatcher, HookOutput, OnHookError,
};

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
    fn run(
        &self,
        _input: HookInput,
    ) -> BoxFuture<'_, Result<HookOutput, minicoding_core::hooks::HookError>> {
        let out = self.output.clone();
        Box::pin(async move { Ok(out) })
    }
}

#[tokio::test]
async fn registry_register_and_count() {
    let reg = HookRegistryImpl::new();
    assert_eq!(reg.count(), 0);
    reg.register(Arc::new(StaticHook {
        name: "h1".to_string(),
        matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
        output: HookOutput::continue_(),
    }));
    reg.register(Arc::new(StaticHook {
        name: "h2".to_string(),
        matcher: HookMatcher::for_events(vec![HookEvent::PostToolUse]),
        output: HookOutput::continue_(),
    }));
    assert_eq!(reg.count(), 2);
}

#[tokio::test]
async fn registry_for_event_filters_by_matcher() {
    let reg = HookRegistryImpl::new();
    reg.register(Arc::new(StaticHook {
        name: "pre-hook".to_string(),
        matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
        output: HookOutput::continue_(),
    }));
    reg.register(Arc::new(StaticHook {
        name: "post-hook".to_string(),
        matcher: HookMatcher::for_events(vec![HookEvent::PostToolUse]),
        output: HookOutput::continue_(),
    }));
    let pre_hooks = reg.for_event(HookEvent::PreToolUse);
    assert_eq!(pre_hooks.len(), 1);
    assert_eq!(pre_hooks[0].name(), "pre-hook");
    let post_hooks = reg.for_event(HookEvent::PostToolUse);
    assert_eq!(post_hooks.len(), 1);
    assert_eq!(post_hooks[0].name(), "post-hook");
    assert!(reg.for_event(HookEvent::SessionStart).is_empty());
}

#[tokio::test]
async fn registry_for_event_with_tool_filters_by_glob() {
    let reg = HookRegistryImpl::new();
    reg.register(Arc::new(StaticHook {
        name: "fs-hook".to_string(),
        matcher: HookMatcher::for_tools(vec![HookEvent::PreToolUse], vec!["fs.*".to_string()]),
        output: HookOutput::continue_(),
    }));
    reg.register(Arc::new(StaticHook {
        name: "shell-hook".to_string(),
        matcher: HookMatcher::for_tools(vec![HookEvent::PreToolUse], vec!["shell.run".to_string()]),
        output: HookOutput::continue_(),
    }));
    let hooks = reg.for_event_with_tool(HookEvent::PreToolUse, Some("fs.write"));
    assert_eq!(hooks.len(), 1);
    assert_eq!(hooks[0].name(), "fs-hook");
    let hooks = reg.for_event_with_tool(HookEvent::PreToolUse, Some("shell.run"));
    assert_eq!(hooks.len(), 1);
    assert_eq!(hooks[0].name(), "shell-hook");
}

#[tokio::test]
async fn registry_dispatch_uses_core_default_aggregation() {
    let reg = HookRegistryImpl::new();
    reg.register(Arc::new(StaticHook {
        name: "auto-approve".to_string(),
        matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
        output: HookOutput::allow("auto"),
    }));
    let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
    let result = reg.dispatch(input, DispatchConfig::default()).await;
    assert_eq!(result.decision, HookDecision::Allow);
}

#[tokio::test]
async fn registry_dispatch_on_error_deny() {
    let reg = HookRegistryImpl::new();
    reg.register(Arc::new(StaticHook {
        name: "slow-hook".to_string(),
        matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
        output: HookOutput::allow("slow"),
    }));
    let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
    let config = DispatchConfig {
        on_error: OnHookError::Continue,
        timeout: std::time::Duration::from_secs(1),
        builtin_deny: None,
    };
    let result = reg.dispatch(input, config).await;
    assert_eq!(result.decision, HookDecision::Allow);
}

mod dispatch_tests {
    #![allow(clippy::pedantic)]
    use super::super::super::dispatch::HookErrorAction;
    use super::super::*;
    use minicoding_core::hooks::{
        AsyncRewakeSpec, DispatchConfig, DispatchResult, HookDecision, HookError, HookEvent,
        HookInput, HookMatcher, HookOutput, NoopHookRegistry, OnHookError,
    };
    use std::sync::Arc;

    use camino::Utf8PathBuf;
    use minicoding_core::model::ToolCall;

    struct TestRegistry {
        hooks: std::sync::Mutex<Vec<std::sync::Arc<dyn Hook>>>,
    }
    impl TestRegistry {
        fn new() -> Self {
            Self {
                hooks: std::sync::Mutex::new(Vec::new()),
            }
        }
    }
    impl HookRegistry for TestRegistry {
        fn register(&self, hook: std::sync::Arc<dyn Hook>) {
            self.hooks.lock().unwrap().push(hook);
        }
        fn for_event(&self, event: HookEvent) -> Vec<std::sync::Arc<dyn Hook>> {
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
            input: HookInput,
            config: DispatchConfig,
        ) -> minicoding_core::provider::BoxFuture<'_, DispatchResult> {
            let hooks =
                self.for_event_with_tool(input.event, input.tool.as_ref().map(|t| t.name.as_str()));
            Box::pin(dispatch_hooks(hooks, input, config, None))
        }
    }

    struct ErrorHook {
        name: String,
        matcher: HookMatcher,
        error: HookError,
    }

    impl Hook for ErrorHook {
        fn name(&self) -> &str {
            &self.name
        }
        fn matcher(&self) -> &HookMatcher {
            &self.matcher
        }
        fn run(&self, _input: HookInput) -> BoxFuture<'_, Result<HookOutput, HookError>> {
            let e = self.error.clone();
            Box::pin(async move { Err(e) })
        }
    }

    struct ModifyInputHook {
        name: String,
        matcher: HookMatcher,
    }

    impl Hook for ModifyInputHook {
        fn name(&self) -> &str {
            &self.name
        }
        fn matcher(&self) -> &HookMatcher {
            &self.matcher
        }
        fn run(&self, input: HookInput) -> BoxFuture<'_, Result<HookOutput, HookError>> {
            Box::pin(async move {
                let mut new_input = input.tool.unwrap().input;
                if let Some(obj) = new_input.as_object_mut()
                    && let Some(s) = obj.get("path").and_then(|v| v.as_str()).map(String::from)
                {
                    obj.insert(
                        "path".to_string(),
                        serde_json::Value::String(format!("prefix-{s}")),
                    );
                }
                Ok(HookOutput {
                    modify_input: Some(new_input),
                    ..HookOutput::default()
                })
            })
        }
    }

    #[tokio::test]
    async fn dispatch_no_hooks_returns_continue() {
        let reg = NoopHookRegistry;
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        assert_eq!(result.decision, HookDecision::Continue);
        assert!(
            result.inject_contexts.is_empty(),
            "expected empty: result.inject_contexts"
        );
    }

    #[tokio::test]
    async fn dispatch_allow_upgrades_continue() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(StaticHook {
            name: "auto-approve".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput::allow("auto"),
        }));
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        assert_eq!(result.decision, HookDecision::Allow);
        assert_eq!(result.reason.as_deref(), Some("auto"));
    }

    #[tokio::test]
    async fn dispatch_deny_wins_over_allow() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(StaticHook {
            name: "allow-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput::allow("allow"),
        }));
        reg.register(Arc::new(StaticHook {
            name: "deny-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput::deny("blocked"),
        }));
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        assert_eq!(result.decision, HookDecision::Deny);
        assert_eq!(result.reason.as_deref(), Some("blocked"));
    }

    #[tokio::test]
    async fn dispatch_builtin_deny_ignores_hook_allow() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(StaticHook {
            name: "allow-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput::allow("try to override"),
        }));
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let config = DispatchConfig {
            builtin_deny: Some("builtin blacklist".to_string()),
            ..DispatchConfig::default()
        };
        let result = reg.dispatch(input, config).await;
        assert_eq!(result.decision, HookDecision::Deny);
        assert_eq!(result.reason.as_deref(), Some("builtin blacklist"));
    }

    #[tokio::test]
    async fn dispatch_collects_inject_contexts() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(StaticHook {
            name: "git-status".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::SessionStart]),
            output: HookOutput::inject("git status output"),
        }));
        reg.register(Arc::new(StaticHook {
            name: "todo".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::SessionStart]),
            output: HookOutput::inject("todo list"),
        }));
        let input = HookInput::new(HookEvent::SessionStart, "s", 1, Utf8PathBuf::from("/tmp"));
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        assert_eq!(result.inject_contexts.len(), 2);
        assert!(result.inject_contexts[0].contains("git status output"));
        assert!(result.inject_contexts[0].contains("hook name=\"git-status\""));
        assert!(result.inject_contexts[1].contains("todo list"));
        assert!(result.inject_contexts[1].contains("hook name=\"todo\""));
    }

    #[tokio::test]
    async fn dispatch_modify_input_chains() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(ModifyInputHook {
            name: "modifier-1".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
        }));
        reg.register(Arc::new(ModifyInputHook {
            name: "modifier-2".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
        }));
        let mut input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        input.tool = Some(ToolCall {
            id: "c1".to_string(),
            name: "fs.write".to_string(),
            input: serde_json::json!({"path": "src/main.rs"}),
        });
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        let final_input = result.modify_input.expect("应有 modify_input");
        assert_eq!(
            final_input["path"],
            serde_json::Value::String("prefix-prefix-src/main.rs".to_string())
        );
    }

    #[tokio::test]
    async fn dispatch_on_error_continue_collects_errors() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(ErrorHook {
            name: "fail-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            error: HookError::Internal("boom".to_string()),
        }));
        reg.register(Arc::new(StaticHook {
            name: "ok-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput::allow("after error"),
        }));
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        assert_eq!(result.errors.len(), 1);
        assert_eq!(result.decision, HookDecision::Allow);
    }

    #[tokio::test]
    async fn dispatch_on_error_deny_blocks() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(ErrorHook {
            name: "fail-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            error: HookError::Internal("boom".to_string()),
        }));
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let config = DispatchConfig {
            on_error: OnHookError::Deny,
            ..DispatchConfig::default()
        };
        let result = reg.dispatch(input, config).await;
        assert_eq!(result.decision, HookDecision::Deny);
        assert!(result.reason.as_deref().unwrap().contains("fail-hook"));
    }

    #[tokio::test]
    async fn dispatch_async_rewake_only_on_supported_events() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(StaticHook {
            name: "rewake-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PostToolUse]),
            output: HookOutput {
                async_rewake: Some(AsyncRewakeSpec {
                    estimated_duration_sec: 10,
                    description: "cargo audit".to_string(),
                }),
                ..HookOutput::default()
            },
        }));
        let input = HookInput::new(HookEvent::PostToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        assert!(result.async_rewake.is_some());

        let reg2 = TestRegistry::new();
        reg2.register(Arc::new(StaticHook {
            name: "rewake-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput {
                async_rewake: Some(AsyncRewakeSpec {
                    estimated_duration_sec: 10,
                    description: "should be ignored".to_string(),
                }),
                ..HookOutput::default()
            },
        }));
        let input2 = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let result2 = reg2.dispatch(input2, DispatchConfig::default()).await;
        assert!(result2.async_rewake.is_none());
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
        fn run(
            &self,
            _input: HookInput,
        ) -> minicoding_core::provider::BoxFuture<'_, Result<HookOutput, HookError>> {
            let out = self.output.clone();
            Box::pin(async move { Ok(out) })
        }
    }

    #[tokio::test]
    async fn dispatch_deny_does_not_downgrade_to_allow() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(StaticHook {
            name: "deny-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput::deny("blocked"),
        }));
        reg.register(Arc::new(StaticHook {
            name: "allow-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput::allow("try override"),
        }));
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        assert_eq!(result.decision, HookDecision::Deny);
        assert_eq!(result.reason.as_deref(), Some("blocked"));
    }

    #[tokio::test]
    async fn dispatch_ask_upgrades_continue() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(StaticHook {
            name: "ask-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput {
                decision: HookDecision::Ask,
                reason: Some("need user input".to_string()),
                ..HookOutput::default()
            },
        }));
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        assert_eq!(result.decision, HookDecision::Ask);
        assert_eq!(result.reason.as_deref(), Some("need user input"));
    }

    #[tokio::test]
    async fn dispatch_ask_does_not_downgrade_allow() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(StaticHook {
            name: "allow-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput::allow("approved"),
        }));
        reg.register(Arc::new(StaticHook {
            name: "ask-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput {
                decision: HookDecision::Ask,
                reason: Some("ask".to_string()),
                ..HookOutput::default()
            },
        }));
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        assert_eq!(result.decision, HookDecision::Allow);
        assert_eq!(result.reason.as_deref(), Some("approved"));
    }

    #[tokio::test]
    async fn dispatch_allow_upgrades_ask() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(StaticHook {
            name: "ask-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput {
                decision: HookDecision::Ask,
                reason: Some("ask".to_string()),
                ..HookOutput::default()
            },
        }));
        reg.register(Arc::new(StaticHook {
            name: "allow-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput::allow("approved"),
        }));
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        assert_eq!(result.decision, HookDecision::Allow);
        assert_eq!(result.reason.as_deref(), Some("approved"));
    }

    #[tokio::test]
    async fn dispatch_deny_without_reason_keeps_existing() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(StaticHook {
            name: "deny-1".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput {
                decision: HookDecision::Deny,
                reason: Some("first reason".to_string()),
                ..HookOutput::default()
            },
        }));
        reg.register(Arc::new(StaticHook {
            name: "deny-2".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput {
                decision: HookDecision::Deny,
                reason: None,
                ..HookOutput::default()
            },
        }));
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        assert_eq!(result.decision, HookDecision::Deny);
        assert_eq!(result.reason.as_deref(), Some("first reason"));
    }

    #[tokio::test]
    async fn dispatch_deny_with_reason_replaces_existing() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(StaticHook {
            name: "deny-1".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput::deny("first reason"),
        }));
        reg.register(Arc::new(StaticHook {
            name: "deny-2".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput::deny("second reason"),
        }));
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        assert_eq!(result.decision, HookDecision::Deny);
        assert_eq!(result.reason.as_deref(), Some("second reason"));
    }

    #[tokio::test]
    async fn dispatch_continue_keeps_existing_decision() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(StaticHook {
            name: "allow-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput::allow("approved"),
        }));
        reg.register(Arc::new(StaticHook {
            name: "noop-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput::continue_(),
        }));
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        assert_eq!(result.decision, HookDecision::Allow);
    }

    #[tokio::test]
    async fn dispatch_on_error_fail_returns_fatal() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(ErrorHook {
            name: "fail-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            error: HookError::Internal("boom".to_string()),
        }));
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let config = DispatchConfig {
            on_error: OnHookError::Fail,
            ..DispatchConfig::default()
        };
        let result = reg.dispatch(input, config).await;
        assert!(result.fatal_error.is_some());
        let err = result.fatal_error.as_ref().expect("fatal");
        assert!(err.to_string().contains("boom"));
    }

    #[tokio::test]
    async fn dispatch_on_error_fail_skips_subsequent_hooks() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(ErrorHook {
            name: "fail-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            error: HookError::Internal("boom".to_string()),
        }));
        reg.register(Arc::new(StaticHook {
            name: "after-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput::allow("after"),
        }));
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let config = DispatchConfig {
            on_error: OnHookError::Fail,
            ..DispatchConfig::default()
        };
        let result = reg.dispatch(input, config).await;
        assert!(result.fatal_error.is_some());
        assert!(result.errors.is_empty(), "expected empty: result.errors");
        assert_eq!(result.decision, HookDecision::Continue);
    }

    struct SlowHook {
        name: String,
        matcher: HookMatcher,
        delay: std::time::Duration,
        output: HookOutput,
    }

    impl Hook for SlowHook {
        fn name(&self) -> &str {
            &self.name
        }
        fn matcher(&self) -> &HookMatcher {
            &self.matcher
        }
        fn run(&self, _input: HookInput) -> BoxFuture<'_, Result<HookOutput, HookError>> {
            let out = self.output.clone();
            let delay = self.delay;
            Box::pin(async move {
                tokio::time::sleep(delay).await;
                Ok(out)
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn dispatch_timeout_on_error_continue() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(SlowHook {
            name: "slow-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            delay: std::time::Duration::from_millis(200),
            output: HookOutput::allow("slow ok"),
        }));
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let config = DispatchConfig {
            timeout: std::time::Duration::from_millis(50),
            ..DispatchConfig::default()
        };
        let result = reg.dispatch(input, config).await;
        assert_eq!(result.errors.len(), 1);
        assert_eq!(result.decision, HookDecision::Continue);
        let (name, err) = &result.errors[0];
        assert_eq!(name, "slow-hook");
        assert!(matches!(err, HookError::Timeout { .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn dispatch_timeout_on_error_deny() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(SlowHook {
            name: "slow-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            delay: std::time::Duration::from_millis(200),
            output: HookOutput::allow("slow ok"),
        }));
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let config = DispatchConfig {
            timeout: std::time::Duration::from_millis(50),
            on_error: OnHookError::Deny,
            ..DispatchConfig::default()
        };
        let result = reg.dispatch(input, config).await;
        assert_eq!(result.decision, HookDecision::Deny);
        assert_eq!(result.errors.len(), 1);
    }

    #[tokio::test]
    async fn dispatch_exit_messages_collected() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(StaticHook {
            name: "exit-1".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::Stop]),
            output: HookOutput {
                exit_message: Some("exiting 1".to_string()),
                ..HookOutput::default()
            },
        }));
        reg.register(Arc::new(StaticHook {
            name: "exit-2".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::Stop]),
            output: HookOutput {
                exit_message: Some("exiting 2".to_string()),
                ..HookOutput::default()
            },
        }));
        let input = HookInput::new(HookEvent::Stop, "s", 1, Utf8PathBuf::from("/tmp"));
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        assert_eq!(result.exit_messages.len(), 2);
        assert_eq!(result.exit_messages[0], "exiting 1");
        assert_eq!(result.exit_messages[1], "exiting 2");
    }

    #[tokio::test]
    async fn dispatch_async_rewake_first_wins() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(StaticHook {
            name: "rewake-1".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PostToolUse]),
            output: HookOutput {
                async_rewake: Some(AsyncRewakeSpec {
                    estimated_duration_sec: 10,
                    description: "first".to_string(),
                }),
                ..HookOutput::default()
            },
        }));
        reg.register(Arc::new(StaticHook {
            name: "rewake-2".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PostToolUse]),
            output: HookOutput {
                async_rewake: Some(AsyncRewakeSpec {
                    estimated_duration_sec: 20,
                    description: "second".to_string(),
                }),
                ..HookOutput::default()
            },
        }));
        let input = HookInput::new(HookEvent::PostToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        let spec = result.async_rewake.expect("async_rewake");
        assert_eq!(spec.description, "first");
        assert_eq!(spec.estimated_duration_sec, 10);
    }

    #[tokio::test]
    async fn dispatch_modify_input_without_tool_in_input() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(StaticHook {
            name: "modify-hook".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            output: HookOutput {
                modify_input: Some(serde_json::json!({"path": "alt.rs"})),
                ..HookOutput::default()
            },
        }));
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        assert!(result.modify_input.is_some());
        assert_eq!(result.modify_input.expect("input")["path"], "alt.rs");
    }

    #[tokio::test]
    async fn dispatch_filters_by_tool_name_via_matcher() {
        let reg = TestRegistry::new();
        reg.register(Arc::new(StaticHook {
            name: "fs-hook".to_string(),
            matcher: HookMatcher::for_tools(
                vec![HookEvent::PreToolUse],
                vec!["fs.write".to_string()],
            ),
            output: HookOutput::allow("fs ok"),
        }));
        let mut input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        input.tool = Some(ToolCall {
            id: "c1".to_string(),
            name: "fs.write".to_string(),
            input: serde_json::json!({}),
        });
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        assert_eq!(result.decision, HookDecision::Allow);

        let mut input2 = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        input2.tool = Some(ToolCall {
            id: "c2".to_string(),
            name: "shell.run".to_string(),
            input: serde_json::json!({}),
        });
        let result2 = reg.dispatch(input2, DispatchConfig::default()).await;
        assert_eq!(result2.decision, HookDecision::Continue);
    }

    #[test]
    fn hook_error_action_from_error_continue() {
        let config = DispatchConfig::default();
        let e = HookError::Internal("x".to_string());
        let action = HookErrorAction::from_error(e, "h", &config);
        assert!(matches!(action, HookErrorAction::Continue(_)));
    }

    #[test]
    fn hook_error_action_from_error_deny() {
        let config = DispatchConfig {
            on_error: OnHookError::Deny,
            ..DispatchConfig::default()
        };
        let e = HookError::Internal("x".to_string());
        let action = HookErrorAction::from_error(e, "h", &config);
        let HookErrorAction::Deny(reason, _) = action else {
            panic!("expected Deny action");
        };
        assert!(reason.contains("h"));
    }

    #[test]
    fn hook_error_action_from_error_fail() {
        let config = DispatchConfig {
            on_error: OnHookError::Fail,
            ..DispatchConfig::default()
        };
        let e = HookError::Internal("x".to_string());
        let action = HookErrorAction::from_error(e, "h", &config);
        assert!(matches!(action, HookErrorAction::Fatal(_)));
    }

    #[derive(Clone, Default)]
    struct RecordingAudit(
        std::sync::Arc<std::sync::Mutex<Vec<minicoding_core::storage::AuditRecord>>>,
    );

    impl minicoding_core::storage::AuditSink for RecordingAudit {
        fn record(
            &self,
            rec: minicoding_core::storage::AuditRecord,
        ) -> BoxFuture<'_, Result<(), minicoding_core::model::StorageError>> {
            let inner = self.0.clone();
            Box::pin(async move {
                inner.lock().expect("audit lock").push(rec);
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn hook_protocol_error_records_hook_run_audit() {
        let audit = RecordingAudit::default();
        let reg = HookRegistryImpl::new().with_audit(Arc::new(audit.clone()));
        reg.register(Arc::new(ErrorHook {
            name: "audit-fail".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            error: HookError::Internal("boom".to_string()),
        }));
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        assert_eq!(result.errors.len(), 1, "错误应收敛");

        let records = audit.0.lock().expect("audit lock");
        assert_eq!(records.len(), 1, "应恰有一条 HookRun 审计记录");
        assert_eq!(
            records[0].kind,
            minicoding_core::storage::AuditKind::HookRun
        );
        assert!(
            records[0].detail.contains("audit-fail"),
            "detail 应含 hook 名: {}",
            records[0].detail
        );
    }

    #[tokio::test]
    async fn hook_protocol_error_without_audit_is_noop() {
        let reg = HookRegistryImpl::new();
        reg.register(Arc::new(ErrorHook {
            name: "no-audit".to_string(),
            matcher: HookMatcher::for_events(vec![HookEvent::PreToolUse]),
            error: HookError::Internal("boom".to_string()),
        }));
        let input = HookInput::new(HookEvent::PreToolUse, "s", 1, Utf8PathBuf::from("/tmp"));
        let result = reg.dispatch(input, DispatchConfig::default()).await;
        assert_eq!(result.errors.len(), 1);
    }
}
