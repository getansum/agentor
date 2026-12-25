//! Waiting and recovery limits of a model connection.
use std::time::Duration;

/// How long an adapter waits for a provider and how hard it tries to recover.
/// The limits are whole seconds; shorter fractions are ignored.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetryPolicy {
    /// Attempts after the first one. Zero disables recovery.
    pub max_retries: usize,
    /// Time without progress after which an attempt is abandoned as stalled.
    /// Keep-alive frames are not progress: a gateway may send them for a dead upstream.
    pub idle_timeout: Duration,
    /// Time allowed for recovery, counted from the first failure.
    pub recovery_window: Duration,
    /// The longest delay between attempts.
    pub max_delay: Duration,
    /// Whether bytes that carry no progress, such as keep-alive comments, postpone
    /// the stall. Off by default: a gateway may keep sending them for a dead
    /// upstream. Turn it on for a gateway that sends them while a model reasons.
    pub count_keep_alive: bool,
}

/// The Chat Completions field that carries the output cap. Servers disagree on
/// the name, and some reject or silently ignore the one they do not know.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputLimitField {
    /// `max_completion_tokens`, the current OpenAI name.
    MaxCompletionTokens,
    /// `max_tokens`, the original name most compatible servers still read.
    MaxTokens,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            // Reasoning models can stay silent for minutes before the first token.
            idle_timeout: Duration::from_secs(300),
            recovery_window: Duration::from_secs(180),
            max_delay: Duration::from_secs(30),
            count_keep_alive: false,
        }
    }
}
