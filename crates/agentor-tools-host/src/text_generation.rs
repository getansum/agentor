use std::num::NonZeroU32;

use agentor_core::{RequestBudgetError, validate_request_budget};
use agentor_model::{
    CancellationToken, FinishReason, GenerationOptions, Message, ModelError, ModelEvent,
    ModelProvider, ModelRequest, StreamExt,
};
use thiserror::Error;

/// Output cap of a short tool-free answer. Providers count hidden reasoning against
/// the cap, so it is far larger than the answer itself: `max_response_bytes` bounds
/// the visible text. A known window keeps the cap near an eighth of it, so that a
/// small window still has room for the input the answer is about.
pub fn short_answer_output_cap(window: Option<NonZeroU32>) -> u32 {
    window.map_or(4096, |window| (window.get() / 8).clamp(1024, 8192))
}

/// A single user message with caller-selected model settings and no tool access.
pub struct TextRequest {
    pub model: String,
    pub instructions: Option<String>,
    pub prompt: String,
    pub generation: GenerationOptions,
    /// Limits cumulative text deltas and final text independently, in UTF-8 bytes.
    pub max_response_bytes: usize,
}

/// The tool-free request in its provider-ready form, with its local response limit.
pub struct PreparedTextRequest {
    request: ModelRequest,
    max_response_bytes: usize,
}

impl TextRequest {
    pub fn prepare(self) -> PreparedTextRequest {
        PreparedTextRequest {
            request: ModelRequest {
                cache_key: None,
                images: Default::default(),
                model: self.model,
                instructions: self.instructions,
                messages: vec![Message::User {
                    content: self.prompt,
                }],
                tools: Vec::new(),
                generation: self.generation,
            },
            max_response_bytes: self.max_response_bytes,
        }
    }
}

impl PreparedTextRequest {
    /// Retry the same input with a smaller output budget, without changing its context.
    pub fn shorter_retry(&self) -> Self {
        let mut request = self.request.clone();
        request.generation.max_output_tokens =
            request.generation.max_output_tokens.map(|n| n.div_ceil(2));
        Self {
            request,
            max_response_bytes: self.max_response_bytes,
        }
    }

    pub fn validate_context(
        &mut self,
        window: Option<NonZeroU32>,
    ) -> Result<(), RequestBudgetError> {
        validate_request_budget(&mut self.request, window)
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum TextGenerationError {
    #[error("text request cancelled")]
    Cancelled,
    #[error("text response exceeds its byte limit")]
    ResponseTooLarge,
    #[error("text response contains a tool call")]
    ToolCall,
    #[error("text stream ended before completion")]
    IncompleteResponse,
    #[error("text response stopped with finish reason {0:?}")]
    UnsuccessfulFinish(FinishReason),
    #[error("text response is blank")]
    EmptyResponse,
    #[error("text request failed: {0}")]
    Provider(#[source] ModelError),
}

/// Prepares and sends one request, with the same cancellation and response limits as
/// [`generate_prepared`].
pub async fn generate(
    provider: &dyn ModelProvider,
    request: TextRequest,
    cancellation: &CancellationToken,
) -> Result<String, TextGenerationError> {
    generate_prepared(provider, request.prepare(), cancellation).await
}

/// Sends one prepared request to the supplied provider and returns only its completed text.
/// A pre-cancelled token skips the request. Returning or dropping this future
/// cancels the provider's child token without cancelling the caller's token.
/// The caller owns any deadline and can enforce it by dropping this future.
pub async fn generate_prepared(
    provider: &dyn ModelProvider,
    prepared: PreparedTextRequest,
    cancellation: &CancellationToken,
) -> Result<String, TextGenerationError> {
    use agentor_diagnostics::Instrument;

    let span = agentor_diagnostics::info_span!(
        "text_generation",
        model = prepared.request.model,
        max_response_bytes = prepared.max_response_bytes
    );
    async {
        let started = std::time::Instant::now();
        agentor_diagnostics::info!(event = "text_generation_started");
        let result = collect_text(provider, prepared, cancellation).await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        match &result {
            Ok(text) => agentor_diagnostics::info!(
                event = "text_generation_finished",
                response_bytes = text.len(),
                elapsed_ms
            ),
            Err(error) => {
                agentor_diagnostics::warn!(event = "text_generation_failed", error = %error, elapsed_ms)
            }
        }
        result
    }
    .instrument(span)
    .await
}

async fn collect_text(
    provider: &dyn ModelProvider,
    prepared: PreparedTextRequest,
    cancellation: &CancellationToken,
) -> Result<String, TextGenerationError> {
    if cancellation.is_cancelled() {
        return Err(TextGenerationError::Cancelled);
    }
    let PreparedTextRequest {
        request,
        max_response_bytes,
    } = prepared;
    let request_cancellation = cancellation.child_token();
    let _cancel_request = request_cancellation.clone().drop_guard();
    let mut events = provider.stream(request, request_cancellation);
    let mut remaining_stream_bytes = max_response_bytes;
    loop {
        let event = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(TextGenerationError::Cancelled),
            event = async {
                // Always-ready streams must still yield to the caller's deadline.
                tokio::task::consume_budget().await;
                events.next().await
            } => event,
        };
        if cancellation.is_cancelled() {
            return Err(TextGenerationError::Cancelled);
        }
        match event {
            // Provider progress, display-only reasoning and the state that belongs to a
            // conversation message are not the answer.
            Some(Ok(
                ModelEvent::Retrying { .. }
                | ModelEvent::Waiting { .. }
                | ModelEvent::ReasoningDelta(_)
                | ModelEvent::Continuation(_),
            )) => continue,
            Some(Ok(ModelEvent::TextDelta(text))) => {
                remaining_stream_bytes = remaining_stream_bytes
                    .checked_sub(text.len())
                    .ok_or(TextGenerationError::ResponseTooLarge)?;
            }
            Some(Ok(ModelEvent::ToolCallDelta(_))) => return Err(TextGenerationError::ToolCall),
            Some(Ok(ModelEvent::Completed(response))) => {
                if response.finish_reason == FinishReason::ToolCalls
                    || !response.message.tool_calls.is_empty()
                {
                    return Err(TextGenerationError::ToolCall);
                }
                if response.finish_reason != FinishReason::Stop {
                    return Err(TextGenerationError::UnsuccessfulFinish(
                        response.finish_reason,
                    ));
                }
                let text = response.message.content.unwrap_or_default();
                if text.len() > max_response_bytes {
                    return Err(TextGenerationError::ResponseTooLarge);
                }
                if text.trim().is_empty() {
                    return Err(TextGenerationError::EmptyResponse);
                }
                return Ok(text);
            }
            None | Some(Err(ModelError::Interrupted)) => {
                return Err(TextGenerationError::IncompleteResponse);
            }
            Some(Err(ModelError::Cancelled)) => return Err(TextGenerationError::Cancelled),
            Some(Err(error)) => return Err(TextGenerationError::Provider(error)),
        }
    }
}
