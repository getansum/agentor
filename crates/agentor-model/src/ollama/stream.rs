use std::{collections::HashSet, future::Future, num::NonZeroU32, time::Duration};

use agentor_diagnostics::{ArtifactKind, capture, capture_json};
use futures_util::{StreamExt, stream::BoxStream};
use reqwest::{Response, StatusCode};
use serde::Deserialize;
use tokio::time::{Instant, timeout, timeout_at};

use super::{Ollama, read_body, wire};
use crate::{
    AssistantMessage, CancellationToken, FinishReason, ModelError, ModelEvent, ModelRequest,
    ModelResponse, ModelStream, ToolCall, ToolCallDelta,
};

const ERROR_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_RECORD: usize = 4 * 1024 * 1024;
const MAX_OUTPUT: usize = 32 * 1024 * 1024;
const MAX_TOOL_CALLS: usize = 256;

pub(super) fn chat(
    provider: Ollama,
    request: ModelRequest,
    cancellation: CancellationToken,
) -> ModelStream {
    Box::pin(async_stream::try_stream! {
        check_cancel(&cancellation)?;
        request.validate_reasoning_effort(&provider)?;
        if provider.vision == Some(false) && !request.images.is_empty() {
            Err(ModelError::VisionUnsupported)?;
        }
        let body = wire::encode(&request, provider.context_window)?;
        capture_json(ArtifactKind::ModelRequest, &body);
        let outgoing = provider.client.post(provider.endpoint("chat")).json(&body);
        let response = cancellable(&cancellation, async {
            timeout(provider.idle_timeout, provider.send(outgoing)).await.map_err(|_| ModelError::Stalled)?
        }).await?;
        if !response.status().is_success() {
            let error = cancellable(&cancellation, async { Ok(http_error(response).await) }).await?;
            Err(error)?;
            return;
        }

        let mut records = records(response, provider.idle_timeout);
        let mut text = String::new();
        let mut calls = Vec::new();
        let used_ids = wire::history_ids(&request);
        let mut response_ids = HashSet::new();
        let allowed: HashSet<_> = request.tools.iter().map(|tool| tool.name.as_str()).collect();
        let mut output_size = 0;
        loop {
            let chunk = cancellable(&cancellation, async {
                records.next().await.ok_or(ModelError::Interrupted)?
            }).await?;
            capture(ArtifactKind::StreamChunk, || chunk.clone());
            let mut chunk: wire::Chunk = serde_json::from_slice(&chunk).map_err(|_| ModelError::InvalidStream)?;
            if let Some(error) = &chunk.error {
                Err(classify(error))?;
            }
            let done = chunk.done.ok_or(ModelError::InvalidStream)?;
            if chunk.message.is_none() && !done {
                Err(ModelError::InvalidStream)?;
            }
            if let Some(message) = chunk.message.take() {
                if message.role.as_deref().is_some_and(|role| role != "assistant") {
                    Err(ModelError::InvalidStream)?;
                }
                if let Some(thinking) = message.thinking.filter(|text| !text.is_empty()) {
                    add_output(&mut output_size, thinking.len())?;
                    // Display only; never added to `text` or the assistant message.
                    yield ModelEvent::ReasoningDelta(thinking);
                }
                if let Some(content) = message.content.filter(|text| !text.is_empty()) {
                    add_output(&mut output_size, content.len())?;
                    text.push_str(&content);
                    yield ModelEvent::TextDelta(content);
                }
                for tool in message.tool_calls {
                    check_cancel(&cancellation)?;
                    let index = calls.len();
                    if index >= MAX_TOOL_CALLS || !allowed.contains(tool.function.name.as_str()) {
                        Err(ModelError::InvalidStream)?;
                    }
                    let id = match tool.id {
                        Some(id) if !id.is_empty() => {
                            if !wire::valid_atom(&id) || used_ids.contains(id.as_str()) || !response_ids.insert(id.clone()) {
                                Err(ModelError::InvalidStream)?;
                            }
                            id
                        }
                        _ => {
                            let mut suffix = 0_u32;
                            loop {
                                let id = format!("ollama_{}_{index}_{suffix}", request.messages.len());
                                if !used_ids.contains(id.as_str()) && response_ids.insert(id.clone()) {
                                    break id;
                                }
                                suffix = suffix.checked_add(1).ok_or(ModelError::InvalidStream)?;
                            }
                        }
                    };
                    let arguments = serde_json::to_string(&tool.function.arguments).map_err(|_| ModelError::InvalidStream)?;
                    add_output(&mut output_size, arguments.len() + id.len() + tool.function.name.len())?;
                    let delta = ToolCallDelta {
                        index: u32::try_from(index).map_err(|_| ModelError::InvalidStream)?,
                        id: Some(id.clone()),
                        name: Some(tool.function.name.clone()),
                        arguments: Some(arguments),
                    };
                    calls.push(ToolCall { id, name: tool.function.name, arguments: tool.function.arguments });
                    yield ModelEvent::ToolCallDelta(delta);
                }
            }
            if done {
                check_cancel(&cancellation)?;
                let finish_reason = chunk.finish_reason(!calls.is_empty())?;
                let response = ModelResponse {
                    message: AssistantMessage {
                        content: (!text.is_empty()).then_some(text),
                        tool_calls: if finish_reason == FinishReason::ToolCalls { calls } else { Vec::new() }, continuation: None, },
                    finish_reason,
                    usage: chunk.usage(),
                };
                drop(records);
                capture_json(ArtifactKind::AssistantMessage, &response.message);
                yield ModelEvent::Completed(response);
                break;
            }
        }
    })
}

fn check_cancel(cancellation: &CancellationToken) -> Result<(), ModelError> {
    if cancellation.is_cancelled() {
        Err(ModelError::Cancelled)
    } else {
        Ok(())
    }
}

async fn cancellable<T>(
    cancellation: &CancellationToken,
    future: impl Future<Output = Result<T, ModelError>>,
) -> Result<T, ModelError> {
    tokio::select! { biased;
        () = cancellation.cancelled() => Err(ModelError::Cancelled),
        result = future => result,
    }
}

fn add_output(size: &mut usize, additional: usize) -> Result<(), ModelError> {
    *size = size
        .checked_add(additional)
        .filter(|size| *size <= MAX_OUTPUT)
        .ok_or(ModelError::InvalidStream)?;
    Ok(())
}

// Byte framing before deserialization keeps multi-byte UTF-8 split across TCP chunks intact.
fn records(
    mut response: Response,
    idle: Duration,
) -> BoxStream<'static, Result<Vec<u8>, ModelError>> {
    Box::pin(async_stream::try_stream! {
        let mut pending = Vec::new();
        let mut deadline = Instant::now() + idle;
        while let Some(chunk) = timeout_at(deadline, response.chunk()).await
            .map_err(|_| ModelError::Stalled)?.map_err(|_| ModelError::Interrupted)?
        {
            let mut parts = chunk.split(|&byte| byte == b'\n').peekable();
            while let Some(part) = parts.next() {
                if part.len() > MAX_RECORD - pending.len() {
                    Err(ModelError::InvalidStream)?;
                }
                pending.extend_from_slice(part);
                if parts.peek().is_some() {
                    if pending.iter().all(u8::is_ascii_whitespace) {
                        pending.clear();
                    } else {
                        yield std::mem::take(&mut pending);
                        // Time the wait for the next record, not consumer processing time.
                        deadline = Instant::now() + idle;
                    }
                }
            }
        }
        if !pending.iter().all(u8::is_ascii_whitespace) {
            yield pending;
        }
    })
}

#[derive(Deserialize)]
struct ErrorFrame {
    error: String,
}

async fn http_error(response: Response) -> ModelError {
    let status = response.status();
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return ModelError::Authentication,
        StatusCode::TOO_MANY_REQUESTS => return ModelError::RateLimited,
        _ => (),
    }
    let error = timeout(ERROR_TIMEOUT, read_body(response, 8 * 1024))
        .await
        .ok()
        .flatten()
        .inspect(|bytes| {
            capture(ArtifactKind::ModelResponse, || bytes.to_vec());
        })
        .and_then(|bytes| serde_json::from_slice::<ErrorFrame>(&bytes).ok())
        .map(|frame| classify(&frame.error));
    match error {
        Some(classified) if classified != ModelError::Provider => classified,
        _ if status == StatusCode::BAD_REQUEST || status == StatusCode::UNPROCESSABLE_ENTITY => {
            ModelError::InvalidRequest
        }
        _ => ModelError::HttpStatus(status.as_u16()),
    }
}

fn classify(message: &str) -> ModelError {
    let message = message.to_ascii_lowercase();
    // Ollama does not expose a structured error code. Recognize its explicit
    // context diagnostics, rather than picking arbitrary numbers from the body.
    if let Some((_, limit)) = message.split_once("exceeds the available context size (") {
        if let Some(size) = limit
            .split_once(" tokens)")
            .and_then(|(n, _)| n.parse().ok())
            .and_then(NonZeroU32::new)
        {
            return ModelError::ContextWindow(size);
        }
        return ModelError::ContextLengthExceeded;
    }
    if message.contains("input length exceeds the context length")
        || message.contains("exceeds the context window")
        || message.contains("context length exceeded")
    {
        return ModelError::ContextLengthExceeded;
    }
    if message.contains("does not support images")
        || message.contains("does not support vision")
        || message.contains("doesn't support images")
        || message.contains("doesn't support vision")
    {
        return ModelError::VisionUnsupported;
    }
    ModelError::Provider
}
