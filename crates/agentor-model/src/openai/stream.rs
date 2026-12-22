use std::collections::{BTreeMap, HashSet};

use agentor_diagnostics::{ArtifactKind, capture};
use async_stream::try_stream;
use eventsource_stream::{EventStreamError, Eventsource};
use futures_util::StreamExt;

use super::wire;
use crate::{
    AssistantMessage, CancellationToken, FinishReason, ModelError, ModelEvent, ModelResponse,
    TokenUsage, ToolCall, ToolCallDelta,
};

/// None denotes provider progress that must not be published as output.
pub(super) fn read<'a>(
    response: impl Future<Output = Result<reqwest::Response, ModelError>> + Send + 'a,
    cancellation: CancellationToken,
    llama_cpp: bool,
    zai: bool,
    thinking: Option<(super::thinking::Mode, &'a str)>,
) -> futures_util::stream::BoxStream<'a, Result<Option<ModelEvent>, ModelError>> {
    let stream = try_stream! {
        let started = std::time::Instant::now();
        let response = tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(ModelError::Cancelled),
            response = response => response,
        }?;
        let mut events = response.bytes_stream().eventsource();
        let mut completion = Completion::default();
        let mut reasoning = String::new();
        let mut first_event = true;
        let mut first_text = true;
        let mut event_count = 0usize;
        let outcome = 'stream: loop {
            let event = tokio::select! {
                biased;
                () = cancellation.cancelled() => break Err(ModelError::Cancelled),
                event = events.next() => event,
            };
            let event = event.ok_or(ModelError::Interrupted)?.map_err(|error| match error {
                EventStreamError::Transport(_) => ModelError::Interrupted,
                _ => ModelError::InvalidStream,
            })?;
            capture(ArtifactKind::StreamChunk, || event.data.as_bytes().to_vec());
            event_count += 1;
            if first_event {
                first_event = false;
                agentor_diagnostics::info!(event = "model_stream_first_event", elapsed_ms = started.elapsed().as_millis() as u64);
            }

            if event.data.trim().is_empty() || matches!(event.event.as_str(), "ping" | "heartbeat") {
                continue;
            }
            if event.data.trim() == "[DONE]" {
                break completion.finish();
            }
            let chunk: wire::Chunk = serde_json::from_str(&event.data)
                .map_err(|_| ModelError::InvalidStream)?;
            if let Some(error) = chunk.error {
                Err(error.kind(llama_cpp, zai))?;
            }
            if llama_cpp && chunk.prompt_progress.as_ref().is_some_and(serde_json::Value::is_object) {
                yield None;
            }
            if let Some(usage) = chunk.usage {
                completion.usage = Some(usage.into());
            }
            for choice in chunk.choices {
                let progress = choice.finish_reason.is_some() || choice.delta.as_ref().is_some_and(|delta| {
                    delta.reasoning_content.as_ref().is_some_and(|s| !s.is_empty()) ||
                    delta.reasoning.as_ref().and_then(serde_json::Value::as_str).is_some_and(|s| !s.is_empty())
                });
                // Display only: never appended to the message content or the transcript.
                let thought = choice.delta.as_ref().and_then(|delta| {
                    delta.reasoning_content.as_deref().or_else(|| delta.reasoning.as_ref().and_then(serde_json::Value::as_str))
                }).filter(|fragment| !fragment.is_empty()).map(str::to_owned);
                // The stored continuation keeps reading `reasoning_content` only.
                if thinking.is_some() && let Some(fragment) = choice.delta.as_ref().and_then(|d| d.reasoning_content.as_deref()).filter(|s| !s.is_empty()) {
                    if reasoning.len().saturating_add(fragment.len()) > 1024 * 1024 {
                        Err(ModelError::InvalidStream)?;
                    }
                    reasoning.push_str(fragment);
                }
                let changes = completion.apply(choice)?;
                if progress && changes.is_empty() { yield None; }
                if let Some(fragment) = thought {
                    if cancellation.is_cancelled() {
                        break 'stream Err(ModelError::Cancelled);
                    }
                    yield Some(ModelEvent::ReasoningDelta(fragment));
                }
                for event in changes {
                    if cancellation.is_cancelled() {
                        break 'stream Err(ModelError::Cancelled);
                    }
                    if first_text && matches!(event, ModelEvent::TextDelta(_)) {
                        first_text = false;
                        agentor_diagnostics::info!(event = "model_stream_first_text", elapsed_ms = started.elapsed().as_millis() as u64);
                    }
                    yield Some(event);
                }
            }
        };
        drop(events);
        let response = outcome?;
        agentor_diagnostics::info!(event = "model_stream_completed", event_count, elapsed_ms = started.elapsed().as_millis() as u64, finish_reason = ?response.finish_reason, input_tokens = response.usage.and_then(|usage| usage.input_tokens), output_tokens = response.usage.and_then(|usage| usage.output_tokens), total_tokens = response.usage.and_then(|usage| usage.total_tokens), tool_count = response.message.tool_calls.len(), text_bytes = response.message.content.as_ref().map_or(0, String::len));
        if let Some((mode, model)) = thinking {
            if mode.requires_reasoning()
                && reasoning.is_empty()
                && !response.message.tool_calls.is_empty()
            {
                Err(ModelError::ContinuationUnavailable)?;
            }
            // The conversation keeps the reasoning; the adapter holds none of its own.
            yield Some(ModelEvent::Continuation(crate::Continuation {
                kind: super::thinking::KIND.to_owned(),
                state: serde_json::json!({ "model": model, "reasoning": reasoning }),
            }));
        }
        yield Some(ModelEvent::Completed(response));
    };
    Box::pin(
        stream.inspect(|event: &Result<Option<ModelEvent>, ModelError>| {
            if let Err(error) = event {
                agentor_diagnostics::warn!(event = "model_stream_failed", error = %error);
            }
        }),
    )
}

/// Z.ai ends a stream that terminated abnormally with HTTP 200 and names the
/// cause in `finish_reason` instead of returning an error body. Such a stream
/// must not pass for a completed answer.
fn finish_reason(reason: &str) -> Result<FinishReason, ModelError> {
    Ok(match reason {
        "stop" => FinishReason::Stop,
        "tool_calls" => FinishReason::ToolCalls,
        "length" => FinishReason::Length,
        "content_filter" | "sensitive" => FinishReason::ContentFilter,
        "model_context_window_exceeded" => return Err(ModelError::ContextLengthExceeded),
        "network_error" => return Err(ModelError::Interrupted),
        _ => FinishReason::Other,
    })
}

#[derive(Default)]
struct Completion {
    text: Option<String>,
    tools: BTreeMap<u32, PendingTool>,
    reason: Option<FinishReason>,
    usage: Option<TokenUsage>,
}

impl Completion {
    fn apply(&mut self, choice: wire::Choice) -> Result<Vec<ModelEvent>, ModelError> {
        if choice.index != 0 || self.reason.is_some() {
            return Err(ModelError::InvalidStream);
        }
        let mut events = Vec::new();
        if let Some(delta) = choice.delta {
            if let Some(text) = delta.content.filter(|text| !text.is_empty()) {
                self.text.get_or_insert_default().push_str(&text);
                events.push(ModelEvent::TextDelta(text));
            }
            for delta in delta.tool_calls.unwrap_or_default() {
                let delta = ToolCallDelta::try_from(delta)?;
                if [&delta.id, &delta.name, &delta.arguments]
                    .iter()
                    .all(|part| part.as_deref().unwrap_or_default().is_empty())
                {
                    continue;
                }
                self.tools.entry(delta.index).or_default().apply(&delta);
                events.push(ModelEvent::ToolCallDelta(delta));
            }
        }
        self.reason = choice
            .finish_reason
            .as_deref()
            .map(finish_reason)
            .transpose()?;
        Ok(events)
    }

    fn finish(self) -> Result<ModelResponse, ModelError> {
        let finish_reason = self.reason.ok_or(ModelError::Interrupted)?;
        let tool_calls = match finish_reason {
            FinishReason::ToolCalls if !self.tools.is_empty() => {
                let mut ids = HashSet::new();
                let mut tool_calls = Vec::with_capacity(self.tools.len());
                for pending in self.tools.into_values() {
                    let call = pending.finish()?;
                    if !ids.insert(call.id.clone()) {
                        return Err(ModelError::InvalidStream);
                    }
                    tool_calls.push(call);
                }
                tool_calls
            }
            // Усечённые или отфильтрованные аргументы нельзя исполнять.
            FinishReason::Length | FinishReason::ContentFilter => Vec::new(),
            FinishReason::Stop | FinishReason::Other if self.tools.is_empty() => Vec::new(),
            _ => return Err(ModelError::InvalidStream),
        };
        Ok(ModelResponse {
            message: AssistantMessage {
                content: self.text,
                tool_calls,
            },
            finish_reason,
            usage: self.usage,
        })
    }
}

#[derive(Default)]
struct PendingTool {
    id: String,
    name: String,
    arguments: String,
}

impl PendingTool {
    fn apply(&mut self, delta: &ToolCallDelta) {
        self.id.push_str(delta.id.as_deref().unwrap_or_default());
        self.name
            .push_str(delta.name.as_deref().unwrap_or_default());
        self.arguments
            .push_str(delta.arguments.as_deref().unwrap_or_default());
    }

    fn finish(self) -> Result<ToolCall, ModelError> {
        if self.id.trim().is_empty() || self.name.trim().is_empty() {
            return Err(ModelError::InvalidStream);
        }
        let arguments =
            serde_json::from_str(&self.arguments).map_err(|_| ModelError::InvalidStream)?;
        Ok(ToolCall {
            id: self.id,
            name: self.name,
            arguments,
        })
    }
}
