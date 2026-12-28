#![allow(clippy::pedantic)]
use super::*;
use crate::config::RuntimeConfig;
use crate::context::{ContextManager, ContextSnapshot};
use crate::model::{Message, StopReason};
use crate::provider::{
    BoxFuture, BoxStream, Capabilities, ChatRequest, Delta, GenerationParams, LlmProvider,
    Tokenizer,
};
use crate::runtime::RuntimeBuilder;
use crate::storage::{SessionListItem, Storage, StorageError};
use crate::tool::ToolRegistry;
use std::sync::Mutex;
use tokio::sync::Notify;

struct DummyTokenizer;
impl Tokenizer for DummyTokenizer {
    fn count(&self, text: &str) -> usize {
        text.chars().count()
    }
    fn count_messages(&self, msgs: &[Message]) -> usize {
        msgs.iter().map(|m| self.count(&m.text())).sum()
    }
    fn id(&self) -> &'static str {
        "dummy"
    }
}

struct BlockingProvider {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

impl LlmProvider for BlockingProvider {
    fn id(&self) -> &'static str {
        "blocking-mock"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_tool_call: true,
            supports_vision: false,
            supports_streaming: true,
            supports_json_mode: false,
            context_window: 32_768,
            max_output: 4096,
        }
    }
    fn tokenizer(&self) -> Arc<dyn Tokenizer> {
        Arc::new(DummyTokenizer)
    }
    fn chat_stream(
        &self,
        _req: ChatRequest,
    ) -> BoxFuture<
        '_,
        Result<BoxStream<'static, Result<Delta, crate::model::LlmError>>, crate::model::LlmError>,
    > {
        let started = Arc::clone(&self.started);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            started.notify_one();
            release.notified().await;
            let s = futures::stream::iter(vec![
                Ok(Delta::Text("done".into())),
                Ok(Delta::Stop(StopReason::EndTurn)),
            ]);
            Ok(Box::pin(s)
                as BoxStream<
                    'static,
                    Result<Delta, crate::model::LlmError>,
                >)
        })
    }
    fn count_tokens(&self, _messages: &[Message]) -> BoxFuture<'_, usize> {
        Box::pin(async { 0 })
    }
}

struct MemCtx(Mutex<Vec<Message>>);
impl ContextManager for MemCtx {
    fn append(&self, msg: Message) -> BoxFuture<'_, ()> {
        self.0.lock().unwrap().push(msg);
        Box::pin(async {})
    }
    fn build_chat_request(
        &self,
        _tools: &ToolRegistry,
        config: &RuntimeConfig,
    ) -> BoxFuture<'_, Result<ChatRequest, RuntimeError>> {
        let msgs = self.0.lock().unwrap().clone();
        let model = config.provider.model.clone();
        Box::pin(async move {
            Ok(ChatRequest {
                system: "sys".into(),
                messages: msgs,
                tools: Vec::new(),
                params: GenerationParams {
                    model,
                    temperature: None,
                    top_p: None,
                    max_output_tokens: None,
                    stop: Vec::new(),
                    seed: None,
                    thinking_budget_tokens: None,
                    cache_key: None,
                },
            })
        })
    }
    fn token_count(&self) -> usize {
        0
    }
    fn message_count(&self) -> usize {
        self.0.lock().unwrap().len()
    }
    fn snapshot(&self) -> BoxFuture<'_, ContextSnapshot> {
        let msgs = self.0.lock().unwrap().clone();
        Box::pin(async move {
            ContextSnapshot {
                messages: msgs,
                token_count: 0,
            }
        })
    }
    fn restore(&self, snap: ContextSnapshot) -> BoxFuture<'_, ()> {
        *self.0.lock().unwrap() = snap.messages;
        Box::pin(async {})
    }
}

struct MemStorage;
impl Storage for MemStorage {
    fn append(&self, _s: &SessionId, _m: &Message) -> BoxFuture<'_, Result<(), StorageError>> {
        Box::pin(async { Ok(()) })
    }
    fn load(&self, _s: &SessionId) -> BoxFuture<'_, Result<Vec<Message>, StorageError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionListItem>, StorageError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn delete(&self, _s: &SessionId) -> BoxFuture<'_, Result<(), StorageError>> {
        Box::pin(async { Ok(()) })
    }
    fn update_summary(
        &self,
        _s: &SessionId,
        _sum: &str,
    ) -> BoxFuture<'_, Result<(), StorageError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn actor_handles_concurrent_cancel_and_rejects_overlapping_turns() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let rt = RuntimeBuilder::new()
        .provider(Arc::new(BlockingProvider {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        }))
        .context(Arc::new(MemCtx(Mutex::new(Vec::new()))))
        .storage(Arc::new(MemStorage))
        .workdir(".")
        .build()
        .expect("build runtime");
    let handle = SessionHandle::spawn(Arc::new(rt));

    let h1 = handle.clone();
    let turn_task = tokio::spawn(async move { h1.submit_turn(UserInput::from_text("hi")).await });

    started.notified().await;

    // Overlapping submit must fail immediately with TurnInProgress.
    let dup = handle.submit_turn(UserInput::from_text("dup")).await;
    assert!(matches!(dup, Err(RuntimeError::TurnInProgress)));

    // Cancel must interrupt immediately without waiting for `release`.
    handle.cancel();
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), turn_task)
        .await
        .expect("cancel must not block")
        .expect("join");
    assert!(matches!(outcome, Ok(TurnOutcome::Interrupted(_))));

    // Control commands update watch status cleanly after turn finishes.
    handle.set_model("gpt-4o").await.unwrap();
    assert_eq!(handle.status().model, "gpt-4o");
    handle
        .set_permission_mode(PermissionMode::Plan)
        .await
        .unwrap();
    assert_eq!(handle.status().permission_mode, PermissionMode::Plan);

    handle.shutdown();
}
