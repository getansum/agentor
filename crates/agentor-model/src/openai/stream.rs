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

/// How the stream of one connection is read: the dialect of the server and what the
/// request needs back from the answer.
pub(super) struct Dialect<'a> {
    pub(super) llama_cpp: bool,
    pub(super) zai: bool,
    /// The thinking contract and the model whose reasoning is kept for replay.
    pub(super) thinking: Option<(super::thinking::Mode, &'a str)>,
    /// The model whose OpenRouter reasoning blocks are kept for replay.
    pub(super) details_for: Option<&'a str>,
    /// Messages in the request; makes the IDs given to unnamed tool calls unique.
    pub(super) history_len: usize,
}

/// None denotes provider progress that must not be published as output.
pub(super) fn read<'a>(
    response: impl Future<Output = Result<reqwest::Response, ModelError>> + Send + 'a,
    cancellation: CancellationToken,
    dialect: Dialect<'a>,
    activity: super::retry::Activity,
) -> futures_util::stream::BoxStream<'a, Result<Option<ModelEvent>, ModelError>> {
    let Dialect {
        llama_cpp,
        zai,
        thinking,
        details_for,
        history_len,
    } = dialect;
    let stream = try_stream! {
        let started = std::time::Instant::now();
        let response = tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(ModelError::Cancelled),
            response = response => response,
        }?;
        let mut events = response
            .bytes_stream()
            .inspect(move |chunk| {
                if chunk.is_ok() {
                    activity.touch();
                }
            })
            .eventsource();
        let mut completion = Completion::new(history_len);
        let mut reasoning = String::new();
        let mut plain_field = true;
        let mut details = super::reasoning_details::Details::default();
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
                    delta.reasoning_content.as_deref().filter(|s| !s.is_empty()).or_else(|| delta.reasoning.as_ref().and_then(serde_json::Value::as_str))
                }).filter(|fragment| !fragment.is_empty()).map(str::to_owned);
                // The contracts name `reasoning_content`; other servers may stream `reasoning`.
                if let Some((mode, _)) = thinking && let Some(fragment) = choice.delta.as_ref()
                    .and_then(|d| if mode.is_echo() { thought.as_deref() } else { d.reasoning_content.as_deref() })
                    .filter(|s| !s.is_empty()) {
                    if reasoning.len().saturating_add(fragment.len()) > 1024 * 1024 {
                        Err(ModelError::InvalidStream)?;
                    }
                    reasoning.push_str(fragment);
                    plain_field &= choice.delta.as_ref().is_some_and(|d| d.reasoning_content.as_deref().is_none_or(str::is_empty));
                }
                let mut choice = choice;
                let mut progress = progress;
                if details_for.is_some()
                    && let Some(fragments) = choice.delta.as_mut().and_then(|d| d.reasoning_details.take())
                {
                    // Encrypted blocks come without display text, yet the model is at work.
                    progress |= !fragments.is_empty();
                    details.extend(fragments)?;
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
            // Without a contract, an answer without reasoning leaves nothing to send back.
            if !mode.is_echo() || !reasoning.is_empty() {
                let plain_field = plain_field && !reasoning.is_empty();
                let kept = if mode.is_echo() { super::thinking::echoed(&reasoning) } else { &reasoning };
                yield Some(ModelEvent::Continuation(super::thinking::entry(model, kept, plain_field)));
            }
        }
        if let Some(continuation) = details_for.and_then(|model| details.into_continuation(model)) {
            yield Some(ModelEvent::Continuation(continuation));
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
        // OpenRouter marks a stream its upstream provider failed; the frame
        // normally carries an `error` object that is classified first.
        "error" => return Err(ModelError::Provider),
        _ => FinishReason::Other,
    })
}

struct Completion {
    text: Option<String>,
    tools: BTreeMap<u32, PendingTool>,
    /// The call that fragments without an index continue.
    last_tool: Option<u32>,
    reason: Option<FinishReason>,
    usage: Option<TokenUsage>,
    /// Length of the request history, to name calls the server left without an id.
    history_len: usize,
}

impl Completion {
    fn new(history_len: usize) -> Self {
        Self {
            text: None,
            tools: BTreeMap::new(),
            last_tool: None,
            reason: None,
            usage: None,
            history_len,
        }
    }

    fn apply(&mut self, choice: wire::Choice) -> Result<Vec<ModelEvent>, ModelError> {
        if choice.index != 0 {
            return Err(ModelError::InvalidStream);
        }
        if self.reason.is_some() {
            // An accounting frame: OpenRouter repeats the finish reason next to
            // `usage` after the answer ended. It may not add to the answer.
            if choice.delta.as_ref().is_some_and(|delta| !delta.is_empty()) {
                return Err(ModelError::InvalidStream);
            }
            if let Some(reason) = choice.finish_reason.as_deref() {
                finish_reason(reason)?;
            }
            return Ok(Vec::new());
        }
        let mut events = Vec::new();
        if let Some(delta) = choice.delta {
            if let Some(text) = delta.content.filter(|text| !text.is_empty()) {
                self.text.get_or_insert_default().push_str(&text);
                events.push(ModelEvent::TextDelta(text));
            }
            for delta in delta.tool_calls.unwrap_or_default() {
                // Without an index, a fragment that names another call starts
                // the next one and any other continues the latest.
                let index = match (delta.index(), self.last_tool) {
                    (Some(index), _) => index,
                    (None, Some(last))
                        if !delta.names_call()
                            || self
                                .tools
                                .get(&last)
                                .is_some_and(|tool| delta.id() == Some(tool.id.as_str())) =>
                    {
                        last
                    }
                    (None, Some(last)) => last.checked_add(1).ok_or(ModelError::InvalidStream)?,
                    (None, None) => 0,
                };
                let delta = delta.into_delta(index)?;
                if [&delta.id, &delta.name, &delta.arguments]
                    .iter()
                    .all(|part| part.as_deref().unwrap_or_default().is_empty())
                {
                    continue;
                }
                self.last_tool = Some(delta.index);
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
        let finish_reason = match self.reason.ok_or(ModelError::Interrupted)? {
            // Several compatible servers end a tool request with `stop`. The
            // complete calls decide; an unknown reason still authorizes nothing.
            FinishReason::Stop if !self.tools.is_empty() => FinishReason::ToolCalls,
            reason => reason,
        };
        let tool_calls = match finish_reason {
            FinishReason::ToolCalls if !self.tools.is_empty() => {
                let mut ids = HashSet::new();
                let mut tool_calls = Vec::with_capacity(self.tools.len());
                for (index, pending) in self.tools {
                    let call = pending.finish(self.history_len, index)?;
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
                continuation: None,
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
        // Identity may arrive in fragments, or whole again with every fragment.
        for (whole, fragment) in [(&mut self.id, &delta.id), (&mut self.name, &delta.name)] {
            let fragment = fragment.as_deref().unwrap_or_default();
            if whole.is_empty() || whole != fragment {
                whole.push_str(fragment);
            }
        }
        self.arguments
            .push_str(delta.arguments.as_deref().unwrap_or_default());
    }

    /// `history_len` and `index` name a call the server left without an id: the
    /// history grows with every step, so the name does not repeat an earlier one.
    fn finish(self, history_len: usize, index: u32) -> Result<ToolCall, ModelError> {
        if self.name.trim().is_empty() {
            return Err(ModelError::InvalidStream);
        }
        let id = if self.id.trim().is_empty() {
            format!("call_{history_len}_{index}")
        } else {
            self.id
        };
        // A call without parameters may carry no arguments at all.
        let arguments = if self.arguments.trim().is_empty() {
            serde_json::Map::new()
        } else {
            serde_json::from_str(&self.arguments).map_err(|_| ModelError::InvalidStream)?
        };
        Ok(ToolCall {
            id,
            name: self.name,
            arguments,
        })
    }
}
