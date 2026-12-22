//! Retry unpublished failures. On idle reconnect, verify any visible text
//! against the regenerated prefix and never assemble tools across attempts.
use std::{
    sync::atomic::Ordering,
    time::{Duration, SystemTime},
};

use agentor_diagnostics::{ArtifactKind, capture_json};
use backon::{BackoffBuilder, ExponentialBuilder};
use futures_util::StreamExt;
use reqwest::{StatusCode, header::RETRY_AFTER};
use tokio::time::{Instant, sleep_until};

use super::{OpenAiCompatible, http_error};
use crate::{CancellationToken, ModelError, ModelEvent, ModelRequest, ModelStream};

const NOTICE: Duration = Duration::from_secs(30);
const STALL: Duration = Duration::from_secs(120);
const MAX_RETRIES: usize = 3;
const RECOVERY_WINDOW: Duration = Duration::from_secs(180);

#[derive(Default)]
struct Rejection {
    minimum: Option<Duration>,
    status: Option<StatusCode>,
}

impl Rejection {
    async fn send(
        &mut self,
        adapter: &OpenAiCompatible,
        request: &reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, ModelError> {
        let response = adapter.send(request).await?;
        if response.status().is_success() {
            return Ok(response);
        }
        self.status = Some(response.status());
        self.minimum = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(retry_after);
        Err(http_error(
            response,
            adapter.llama_cpp,
            OpenAiCompatible::is_zai(adapter.base.as_str()),
        )
        .await)
    }

    // A stalled error body must not turn e.g. a known HTTP 403 into a retry.
    fn stalled(&self) -> ModelError {
        match self.status {
            Some(StatusCode::FORBIDDEN) => ModelError::Authentication,
            Some(status) => ModelError::HttpStatus(status.as_u16()),
            None => ModelError::Stalled,
        }
    }
}

/// Re-chunking (including multi-byte UTF-8) must not duplicate visible text.
fn reconcile(
    text: &mut String,
    published: &mut String,
    offset: &mut usize,
) -> Result<(), ModelError> {
    let remaining = &published[*offset..];
    if remaining.starts_with(text.as_str()) {
        *offset += text.len();
        text.clear();
    } else if text.starts_with(remaining) {
        text.drain(..remaining.len());
        published.push_str(text);
        *offset = published.len();
    } else {
        return Err(ModelError::Diverged);
    }
    Ok(())
}

fn retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    httpdate::parse_http_date(value)
        .ok()?
        .duration_since(SystemTime::now())
        .ok()
}

pub(super) fn stream(
    adapter: OpenAiCompatible,
    request: ModelRequest,
    token: CancellationToken,
) -> ModelStream {
    Box::pin(async_stream::try_stream! {
        if token.is_cancelled() { Err(ModelError::Cancelled)?; }
        let prepared = adapter.prepare(&request)?;
        let delays = ExponentialBuilder::default().with_min_delay(Duration::from_secs(1))
            .with_max_delay(Duration::from_secs(30)).with_jitter().without_max_times().build();
        let mut published = String::new();
        // Start the recovery clock on the first failure, not during a healthy generation.
        let mut recovery_deadline = None;
        let mut last_retry_error = ModelError::RetryExhausted;
        for (attempt, backoff) in delays.enumerate() {
            let mut rejection = Rejection::default();
            let response=rejection.send(&adapter,&prepared);
            let mut events = match &adapter.responses {
                Some(state)=>super::responses::read(response,state,&request.model,token.clone()),
                None=>super::stream::read(response, token.clone(), adapter.llama_cpp, OpenAiCompatible::is_zai(adapter.base.as_str()), adapter.thinking_for(&request).map(|s| (s, request.model.as_str()))),
            };
            let mut offset = 0;
            let mut output = false;
            let mut since = Instant::now();
            let mut notice = NOTICE;
            let mut recovering = recovery_deadline.is_some();
            let error = loop {
                let next = tokio::select! {
                    biased;
                    () = token.cancelled() => break ModelError::Cancelled,
                    () = sleep_until(recovery_deadline.unwrap_or(since)), if recovering => {
                        break last_retry_error;
                    }
                    () = sleep_until(since + notice) => {
                        let idle = since.elapsed();
                        if idle >= STALL {
                            agentor_diagnostics::warn!(event="model_stream_stalled", idle_ms=idle.as_millis() as u64, attempt=attempt+1, output);
                            break ModelError::Stalled;
                        }
                        agentor_diagnostics::info!(event="model_waiting", idle_seconds=idle.as_secs());
                        notice = (idle + NOTICE).min(STALL);
                        yield ModelEvent::Waiting { idle };
                        continue;
                    }
                    next = events.next() => next,
                };
                let event = match next {
                    Some(Ok(event)) => event,
                    Some(Err(error)) => break error,
                    None => break ModelError::Interrupted,
                };
                recovering = false;
                if notice != NOTICE {
                    agentor_diagnostics::info!(event="model_stream_resumed", idle_seconds=since.elapsed().as_secs());
                    yield ModelEvent::Waiting { idle: Duration::ZERO };
                }
                since = Instant::now();
                notice = NOTICE;
                let Some(mut event) = event else { continue; };
                adapter.succeeded.store(true, Ordering::Relaxed);
                // Reasoning is display only and never becomes the assistant
                // message. A regenerated attempt may differ, so it is neither
                // published output nor subject to the text prefix check.
                if matches!(&event, ModelEvent::ReasoningDelta(_)) {
                    yield event;
                    continue;
                }
                output = true;
                if let ModelEvent::TextDelta(text) = &mut event {
                    reconcile(text, &mut published, &mut offset)?;
                    if text.is_empty() { continue; }
                } else if offset != published.len() {
                    Err(ModelError::Diverged)?;
                }
                if let ModelEvent::Completed(response) = &event {
                    capture_json(ArtifactKind::AssistantMessage, &response.message);
                    yield event;
                    return;
                }
                yield event;
            };
            drop(events);
            let error = if error == ModelError::Stalled { rejection.stalled() } else { error };
            let delay = if adapter.llama_cpp {
                // Local servers can be loading or waking up. Bound retries, and never
                // regenerate after emitting text or even provisional tool deltas.
                if output || attempt >= MAX_RETRIES || !matches!(error,
                    ModelError::Network | ModelError::Interrupted | ModelError::Stalled
                    | ModelError::HttpStatus(502..=504)
                ) {
                    Err(error)?;
                }
                backoff.max(rejection.minimum.unwrap_or_default().min(Duration::from_secs(30)))
            } else {
                if output && error != ModelError::Stalled { Err(error)?; }
                match error {
                    ModelError::Network | ModelError::Interrupted | ModelError::Stalled | ModelError::RateLimited
                    | ModelError::HttpStatus(408 | 425 | 429 | 500 | 502..=504 | 520..=524) => backoff,
                    // A gateway can temporarily reject a previously working credential.
                    // Explicit invalid_api_key and forbidden responses never reach this arm.
                    ModelError::HttpStatus(401) if adapter.succeeded.load(Ordering::Relaxed) => backoff.max(Duration::from_secs(10)),
                    ModelError::HttpStatus(401) => Err(ModelError::Authentication)?,
                    other => Err(other)?,
                }.max(rejection.minimum.unwrap_or_default())
            };
            last_retry_error = if matches!(error, ModelError::RateLimited | ModelError::HttpStatus(429)) {
                ModelError::RateLimited
            } else {
                ModelError::RetryExhausted
            };
            if !adapter.llama_cpp && attempt >= MAX_RETRIES {
                agentor_diagnostics::warn!(event="model_retry_exhausted", reason=%error, attempts=attempt+1);
                Err(last_retry_error)?;
            }
            if !adapter.llama_cpp && recovery_deadline.is_none() {
                recovery_deadline = Some(Instant::now() + RECOVERY_WINDOW);
            }
            // Do not retry earlier than a remote Retry-After, or sleep past the budget.
            if recovery_deadline.is_some_and(|deadline| delay >= deadline.saturating_duration_since(Instant::now())) {
                agentor_diagnostics::warn!(event="model_retry_exhausted", reason=%error, attempts=attempt+1);
                Err(last_retry_error)?;
            }
            agentor_diagnostics::warn!(event="model_retry", attempt=attempt+1, reason=%error, delay_ms=delay.as_millis() as u64);
            yield ModelEvent::Retrying { error, delay };
            tokio::select! {
                biased;
                () = token.cancelled() => Err(ModelError::Cancelled),
                () = sleep_until(recovery_deadline.unwrap_or_else(Instant::now)), if recovery_deadline.is_some() => Err(last_retry_error),
                () = tokio::time::sleep(delay) => Ok(()),
            }?;
            yield ModelEvent::Waiting { idle: Duration::ZERO };
        }
    })
}
