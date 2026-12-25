//! Retry unpublished failures. On idle reconnect, verify any visible text
//! against the regenerated prefix and never assemble tools across attempts.
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use agentor_diagnostics::{ArtifactKind, capture_json};
use backon::{BackoffBuilder, ExponentialBuilder};
use futures_util::StreamExt;
use reqwest::{StatusCode, header::RETRY_AFTER};
use tokio::time::{Instant, sleep_until};

use super::{OpenAiCompatible, http_error};
use crate::{CancellationToken, ModelError, ModelEvent, ModelRequest, ModelStream, RetryPolicy};

/// When bytes last arrived on the connection of one attempt. The stream reader
/// marks them; the retry loop reads the mark when the policy counts keep-alive
/// frames, to tell a quiet connection that is kept alive from a dead one.
#[derive(Clone)]
pub(super) struct Activity {
    start: Instant,
    millis: Arc<AtomicU64>,
}

impl Activity {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            millis: Arc::default(),
        }
    }

    pub(super) fn touch(&self) {
        let elapsed = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.millis.store(elapsed, Ordering::Relaxed);
    }

    fn last(&self) -> Instant {
        self.start + Duration::from_millis(self.millis.load(Ordering::Relaxed))
    }
}

/// The clock of the retry policy: how long one policy second lasts. Every
/// interval of the policy is a whole number of these seconds, so a shorter
/// second compresses the whole policy without changing its proportions.
/// Production uses a real second; tests shorten it to run the policy against a
/// real socket in real time.
#[derive(Clone, Copy, Debug)]
pub(super) struct RetryClock {
    second: Duration,
    pub(super) policy: RetryPolicy,
}

impl Default for RetryClock {
    fn default() -> Self {
        Self {
            second: Duration::from_secs(1),
            policy: RetryPolicy::default(),
        }
    }
}

impl RetryClock {
    #[cfg(test)]
    pub(super) fn with_second(self, second: Duration) -> Self {
        Self { second, ..self }
    }

    fn seconds(self, count: u64) -> Duration {
        self.second
            .saturating_mul(u32::try_from(count).unwrap_or(u32::MAX))
    }

    /// Silence after which the caller is told the stream is still waiting.
    fn notice(self) -> Duration {
        self.seconds(30)
    }

    /// Silence after which the attempt is abandoned as stalled.
    fn stall(self) -> Duration {
        self.seconds(self.policy.idle_timeout.as_secs())
    }

    /// Time allowed for recovery, counted from the first failure.
    fn recovery_window(self) -> Duration {
        self.seconds(self.policy.recovery_window.as_secs())
    }

    /// The longest delay between attempts, and the cap on a local server's
    /// `Retry-After`.
    fn longest_delay(self) -> Duration {
        self.seconds(self.policy.max_delay.as_secs())
    }
}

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
            .and_then(|value| retry_after(value, adapter.retry_clock));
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

fn retry_after(value: &str, clock: RetryClock) -> Option<Duration> {
    if let Ok(seconds) = value.parse() {
        return Some(clock.seconds(seconds));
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
        let clock = adapter.retry_clock;
        let delays = ExponentialBuilder::default().with_min_delay(clock.seconds(1))
            .with_max_delay(clock.longest_delay()).with_jitter().without_max_times().build();
        let mut published = String::new();
        // Start the recovery clock on the first failure, not during a healthy generation.
        let mut recovery_deadline = None;
        let mut last_retry_error = ModelError::RetryExhausted;
        for (attempt, backoff) in delays.enumerate() {
            let mut rejection = Rejection::default();
            let response=rejection.send(&adapter,&prepared);
            let activity = Activity::new();
            let mut events = match &adapter.responses {
                Some(state)=>super::responses::read(response,state,&request.model,token.clone(),activity.clone()),
                None=>super::stream::read(response, token.clone(), super::stream::Dialect {
                    llama_cpp: adapter.llama_cpp,
                    zai: OpenAiCompatible::is_zai(adapter.base.as_str()),
                    thinking: adapter.thinking_for(&request).map(|s| (s, request.model.as_str())),
                    details_for: adapter.replays_reasoning_details().then_some(request.model.as_str()),
                    history_len: request.messages.len(),
                }, activity.clone()),
            };
            let mut offset = 0;
            let mut output = false;
            let mut since = Instant::now();
            let mut notice = clock.notice();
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
                        // Time without any sign of life: progress, or with the
                        // policy's consent any bytes at all.
                        let silent = if clock.policy.count_keep_alive {
                            activity.last().max(since).elapsed().min(idle)
                        } else {
                            idle
                        };
                        if silent >= clock.stall() {
                            agentor_diagnostics::warn!(event="model_stream_stalled", idle_ms=idle.as_millis() as u64, attempt=attempt+1, output);
                            break ModelError::Stalled;
                        }
                        agentor_diagnostics::info!(event="model_waiting", idle_seconds=idle.as_secs());
                        notice = (idle + clock.notice()).min(idle - silent + clock.stall());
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
                if notice != clock.notice() {
                    agentor_diagnostics::info!(event="model_stream_resumed", idle_seconds=since.elapsed().as_secs());
                    yield ModelEvent::Waiting { idle: Duration::ZERO };
                }
                since = Instant::now();
                notice = clock.notice();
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
                if output || attempt >= clock.policy.max_retries || !matches!(error,
                    ModelError::Network | ModelError::Interrupted | ModelError::Stalled
                    | ModelError::HttpStatus(502..=504)
                ) {
                    Err(error)?;
                }
                backoff.max(rejection.minimum.unwrap_or_default().min(clock.longest_delay()))
            } else {
                if output && error != ModelError::Stalled { Err(error)?; }
                match error {
                    ModelError::Network | ModelError::Interrupted | ModelError::Stalled | ModelError::RateLimited
                    | ModelError::HttpStatus(408 | 425 | 429 | 500 | 502..=504 | 520..=524 | 529) => backoff,
                    // A gateway can temporarily reject a previously working credential.
                    // Explicit invalid_api_key and forbidden responses never reach this arm.
                    ModelError::HttpStatus(401) if adapter.succeeded.load(Ordering::Relaxed) => backoff.max(clock.seconds(10)),
                    ModelError::HttpStatus(401) => Err(ModelError::Authentication)?,
                    other => Err(other)?,
                }.max(rejection.minimum.unwrap_or_default())
            };
            last_retry_error = if matches!(error, ModelError::RateLimited | ModelError::HttpStatus(429)) {
                ModelError::RateLimited
            } else {
                ModelError::RetryExhausted
            };
            if !adapter.llama_cpp && attempt >= clock.policy.max_retries {
                agentor_diagnostics::warn!(event="model_retry_exhausted", reason=%error, attempts=attempt+1);
                Err(last_retry_error)?;
            }
            if !adapter.llama_cpp && recovery_deadline.is_none() {
                recovery_deadline = Some(Instant::now() + clock.recovery_window());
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
