use std::sync::Mutex;

use agentor_model::{
    AssistantMessage, ModelEvent, ModelRequest, ModelResponse, ModelStream, ToolCall, ToolCallDelta,
};
use futures_util::stream;
use tokio::sync::mpsc;

use super::*;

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

#[tokio::test]
async fn cancellation_reaches_provider_even_for_a_pending_stream() {
    let (started, mut tokens) = mpsc::unbounded_channel();
    let cancellation = CancellationToken::new();
    let pending = tokio::spawn(run_prompt(
        fixture(move |_, token| {
            started.send(token).unwrap();
            Box::pin(stream::pending())
        }),
        request(),
        cancellation.clone(),
    ));
    let token = tokens.recv().await.unwrap();
    cancellation.cancel();
    assert_eq!(pending.await.unwrap(), TaskOutcome::Cancelled);
    assert!(token.is_cancelled());
}

#[tokio::test]
async fn enforces_both_byte_limits_and_requires_a_complete_text_only_answer() {
    let at_limit = "é".repeat(MAX_RESPONSE_BYTES / 2);
    let over_limit = format!("{at_limit}é");
    let mut tool_response = completed("mixed response");
    tool_response.message.tool_calls.push(ToolCall {
        id: "id".into(),
        name: "fixture".into(),
        arguments: serde_json::Map::new(),
    });
    let mut cut_off = completed("partial response");
    cut_off.finish_reason = FinishReason::Length;
    for (events, expected) in [
        (
            vec![
                Ok(ModelEvent::TextDelta(at_limit.clone())),
                Ok(ModelEvent::Completed(completed(&at_limit))),
            ],
            TaskOutcome::Completed(at_limit.clone().into_boxed_str()),
        ),
        (
            vec![
                Ok(ModelEvent::TextDelta(at_limit)),
                Ok(ModelEvent::TextDelta("é".into())),
            ],
            TaskOutcome::Failed(PromptError::ResponseTooLarge),
        ),
        (
            vec![Ok(ModelEvent::Completed(completed(&over_limit)))],
            TaskOutcome::Failed(PromptError::ResponseTooLarge),
        ),
        (
            vec![Ok(ModelEvent::ToolCallDelta(ToolCallDelta {
                index: 0,
                id: None,
                name: None,
                arguments: None,
            }))],
            TaskOutcome::Failed(PromptError::ToolCall),
        ),
        (
            vec![Ok(ModelEvent::Completed(tool_response))],
            TaskOutcome::Failed(PromptError::ToolCall),
        ),
        (
            vec![Ok(ModelEvent::Completed(cut_off))],
            TaskOutcome::Failed(PromptError::UnsuccessfulFinish(FinishReason::Length)),
        ),
        (
            vec![Ok(ModelEvent::TextDelta("partial response".into()))],
            TaskOutcome::Failed(PromptError::IncompleteResponse),
        ),
        (
            vec![Ok(ModelEvent::Completed(completed(" \n")))],
            TaskOutcome::Failed(PromptError::EmptyResponse),
        ),
        (
            vec![Err(ModelError::Provider)],
            TaskOutcome::Failed(PromptError::Provider(ModelError::Provider)),
        ),
        (vec![Err(ModelError::Cancelled)], TaskOutcome::Cancelled),
    ] {
        let events = Mutex::new(events);
        let outcome = run_prompt(
            fixture(move |_, _| {
                Box::pin(stream::iter(std::mem::take(&mut *events.lock().unwrap())))
            }),
            request(),
            CancellationToken::new(),
        )
        .await;
        assert_eq!(outcome, expected);
    }
}

fn request() -> TextRequest {
    TextRequest {
        model: "fixture".into(),
        instructions: None,
        prompt: "fixture".into(),
        generation: GenerationOptions::default(),
        max_response_bytes: MAX_RESPONSE_BYTES,
    }
}
