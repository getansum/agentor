use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use agentor_core::Session;
use agentor_tasks::TaskId;
use agentor_tools::Workspace;

use agentor_model::{
    AssistantMessage, CancellationToken, FinishReason, Message, ModelEvent, ModelProvider,
    ModelRequest, ModelResponse, ModelStream,
};
use futures_util::stream;
use tokio::sync::mpsc;

use super::*;
use crate::console::tests::handle_fixture;

struct Fixture<F>(F);

impl<F> ModelProvider for Fixture<F>
where
    F: Fn(ModelRequest, CancellationToken) -> ModelStream + Send + Sync,
{
    fn stream(&self, request: ModelRequest, cancellation: CancellationToken) -> ModelStream {
        (self.0)(request, cancellation)
    }
}

fn fixture(
    stream: impl Fn(ModelRequest, CancellationToken) -> ModelStream + Send + Sync + 'static,
) -> Arc<dyn ModelProvider> {
    Arc::new(Fixture(stream))
}

fn prompts(provider: Arc<dyn ModelProvider>) -> SessionHandle {
    let workspace = Workspace::new(std::env::current_dir().unwrap()).unwrap();
    handle_fixture(
        Session::new("current-model".into(), String::new(), vec![]),
        provider,
        &workspace,
    )
}

fn completed(text: &str) -> ModelResponse {
    ModelResponse {
        message: AssistantMessage {
            content: Some(text.into()),
            tool_calls: vec![],
            continuation: None,
        },
        finish_reason: FinishReason::Stop,
        usage: None,
    }
}

async fn command(prompts: &SessionHandle, name: &str, argument: &str) -> String {
    let mut output = Vec::new();
    assert!(handle(name, argument, prompts, &mut output).await.unwrap());
    String::from_utf8(output).unwrap()
}

#[tokio::test]
async fn only_start_sends_isolated_requests_and_wait_replays_sanitized_text() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observed_calls = Arc::clone(&calls);
    let prompts = prompts(fixture(move |request, _| {
        assert_eq!(request.model, "current-model");
        assert!(request.instructions.is_none());
        assert!(request.tools.is_empty());
        // The fixture model has no known window.
        assert_eq!(request.generation.max_output_tokens, Some(4096));
        assert!(matches!(
            request.messages.as_slice(),
            [Message::User { content }] if content == "fixture prompt  "
        ));
        observed_calls.fetch_add(1, Ordering::Relaxed);
        Box::pin(stream::iter([
            Ok(ModelEvent::TextDelta("unpublished delta".into())),
            Ok(ModelEvent::Completed(completed("hello\x1b[2J\r\nworld"))),
        ]))
    }));
    let mut output = Vec::new();
    assert!(
        !handle("/ask-other", "", &prompts, &mut output)
            .await
            .unwrap()
    );
    assert!(output.is_empty());
    assert!(
        command(&prompts, "/ask-status", "")
            .await
            .contains("No background prompts")
    );
    assert!(
        command(&prompts, "/ask-status", "extra")
            .await
            .contains("Usage: /ask-status")
    );
    assert!(
        command(&prompts, "/ask-start", " \t")
            .await
            .contains("Usage: /ask-start")
    );
    let oversized = "é".repeat(8 * 1024 + 1);
    assert!(
        command(&prompts, "/ask-start", &oversized)
            .await
            .contains("exceeds")
    );
    assert!(
        command(&prompts, "/ask-wait", "999")
            .await
            .contains("Specify an ID")
    );
    assert!(
        command(&prompts, "/ask-cancel", "999")
            .await
            .contains("Specify an ID")
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);

    assert!(
        command(&prompts, "/ask-start", "fixture prompt  ")
            .await
            .contains("#0")
    );
    let first = command(&prompts, "/ask-wait", "#0").await;
    assert!(first.contains("#0 · Completed"));
    assert!(first.ends_with("hello\\u{1b}[2J\\r\nworld\n"));
    assert!(!first.contains("unpublished delta"));
    assert_eq!(command(&prompts, "/ask-wait", "0").await, first);
    assert!(
        command(&prompts, "/ask-status", "")
            .await
            .contains("#0 · Completed")
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn cancel_command_and_drop_cancel_provider_streams() {
    let (started, mut tokens) = mpsc::unbounded_channel();
    let prompts = prompts(fixture(move |_, token| {
        started.send(token).unwrap();
        Box::pin(stream::pending())
    }));
    let mut active = Vec::new();
    for index in 0..5 {
        let (_, task) = prompts.start_background_prompt("hold").unwrap();
        assert_eq!(task.id(), TaskId(index));
        active.push((task, tokens.recv().await.unwrap()));
    }

    assert!(
        command(&prompts, "/ask-cancel", "#0")
            .await
            .contains("Cancellation requested")
    );
    assert!(
        command(&prompts, "/ask-wait", "0")
            .await
            .contains("#0 · Cancelled")
    );
    assert!(active[0].1.is_cancelled());
    assert!(
        command(&prompts, "/ask-cancel", "0")
            .await
            .contains("already finished")
    );
    let (_, next) = prompts.start_background_prompt("new slot").unwrap();
    assert_eq!(next.id(), TaskId(5));
    active.push((next, tokens.recv().await.unwrap()));

    drop(prompts);
    for (task, token) in active {
        assert!(matches!(task.wait().await.as_ref(), TaskOutcome::Cancelled));
        assert!(token.is_cancelled());
    }
}

#[tokio::test]
async fn long_sessions_preserve_previously_assigned_ids_and_results() {
    let prompts = prompts(fixture(|_, _| {
        Box::pin(stream::iter([Ok(ModelEvent::Completed(completed("done")))]))
    }));
    for index in 0..33 {
        let (_, task) = prompts.start_background_prompt("prompt").unwrap();
        assert_eq!(task.id(), TaskId(index));
        assert!(matches!(
            task.wait().await.as_ref(),
            TaskOutcome::Completed(_)
        ));
    }
    assert!(
        command(&prompts, "/ask-wait", "0")
            .await
            .ends_with("done\n")
    );
}
