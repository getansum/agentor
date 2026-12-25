use agentor_protocol::ReasoningEffort;
use futures_util::stream::BoxStream;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

/// История, пригодная для сериализации и повторной отправки через другой адаптер.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    System {
        content: String,
    },
    User {
        content: String,
    },
    UserMedia {
        content: String,
        images: Vec<agentor_protocol::ImageRef>,
    },
    /// New user input within a turn, not a new history group.
    Steering {
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<agentor_protocol::ImageRef>,
    },
    Assistant(AssistantMessage),
    Tool(ToolResult),
}

impl Message {
    pub fn image_refs(&self) -> &[crate::ImageRef] {
        match self {
            Self::UserMedia { images, .. } | Self::Steering { images, .. } => images,
            Self::Tool(result) => &result.images,
            _ => &[],
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct AssistantMessage {
    pub content: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    /// State the provider returned with this message and wants back with it. Never
    /// serialized, so it does not count toward the request size; the session records
    /// it next to the message.
    #[serde(skip)]
    pub continuation: Option<std::sync::Arc<Continuation>>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Map<String, Value>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<crate::ImageRef>,
    pub tool_call_id: String,
    pub content: String,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// JSON Schema аргументов функции.
    pub parameters: Map<String, Value>,
}

#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct GenerationOptions {
    pub max_output_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    /// Unset uses the provider default; `Some(ReasoningEffort::None)` explicitly disables reasoning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRequest {
    /// Ephemeral data URLs by projected message index, never serialized into history.
    #[serde(skip)]
    pub images: std::collections::BTreeMap<usize, Vec<String>>,
    /// Routes the requests of one conversation to the same provider prompt cache.
    /// Random and content-free; sent only to hosts known to accept such a key.
    #[serde(skip)]
    pub cache_key: Option<std::sync::Arc<str>>,
    pub model: String,
    pub instructions: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDefinition>,
    pub generation: GenerationOptions,
}

impl ModelRequest {
    pub(crate) fn validate_reasoning_effort(
        &self,
        provider: &dyn ModelProvider,
    ) -> Result<(), ModelError> {
        if let Some(effort) = self.generation.reasoning_effort
            && !provider.supports_reasoning_effort(&self.model, effort)
        {
            return Err(ModelError::ReasoningEffortUnsupported(effort));
        }
        Ok(())
    }
}

pub type ModelStream = BoxStream<'static, Result<ModelEvent, ModelError>>;

pub trait ModelProvider: Send + Sync {
    /// Whether this adapter can encode the effort for this model identifier.
    /// Consult provider metadata for additional model-specific restrictions.
    fn supports_reasoning_effort(&self, _model: &str, _effort: ReasoningEffort) -> bool {
        false
    }

    /// Whether system messages retain their role and position after completed turns.
    fn supports_late_system_messages(&self) -> bool {
        false
    }

    /// Один ответ модели. Успешный поток заканчивается одним `Completed`.
    /// После ошибки поток завершается. Использовать для исполнения можно только
    /// `tool_calls` из `Completed`, предварительно проверив схемы инструментов.
    /// Поток владеет запросом и состоянием ответа; отмена завершает его ошибкой `Cancelled`.
    fn stream(&self, request: ModelRequest, cancellation: CancellationToken) -> ModelStream;
}

pub enum ModelEvent {
    /// Transport status only. Zero clears a previous wait or backoff notice.
    Waiting {
        idle: std::time::Duration,
    },
    /// Transport progress, never part of the assistant message.
    /// Discard any provisional tool deltas; only Completed authorizes execution.
    Retrying {
        error: ModelError,
        delay: std::time::Duration,
    },
    TextDelta(String),
    /// Provider reasoning for display only. Never part of the assistant message
    /// or the portable transcript; may be interleaved with text and tool deltas.
    ReasoningDelta(String),
    /// Provider state of the message in the `Completed` event that follows. Only the
    /// latest one before `Completed` counts: a reconnect may replace it. Never part of
    /// the assistant message or the portable transcript.
    Continuation(Continuation),
    ToolCallDelta(ToolCallDelta),
    Completed(ModelResponse),
}

/// Provider-private state produced with one assistant message, such as the reasoning a
/// provider requires back with later requests. The harness stores and replays it
/// untouched together with the conversation; only an adapter of the same `kind` reads
/// `state`. It never becomes part of a portable transcript.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Continuation {
    /// Adapter and format version that understand `state`.
    pub kind: String,
    /// Opaque to the harness.
    pub state: serde_json::Value,
}

impl Continuation {
    /// Approximate input tokens this state adds when it is replayed to `model`, beyond
    /// the assistant message it belongs to. Zero when the adapters would not replay it.
    pub fn estimated_tokens(&self, model: &str) -> u64 {
        crate::openai::continuation_tokens(self, model)
    }
}

pub struct ToolCallDelta {
    pub index: u32,
    pub id: Option<String>,
    pub name: Option<String>,
    pub arguments: Option<String>,
}

pub struct ModelResponse {
    pub message: AssistantMessage,
    pub finish_reason: FinishReason,
    pub usage: Option<TokenUsage>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
    Other,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub cached_input_tokens: Option<u64>,
    pub cost_microusd: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
}

impl TokenUsage {
    /// Keep unavailable metrics distinct from reported zeroes.
    pub fn record(&mut self, usage: Self) {
        for (total, increment) in [
            (&mut self.input_tokens, usage.input_tokens),
            (&mut self.output_tokens, usage.output_tokens),
            (&mut self.total_tokens, usage.total_tokens),
            (&mut self.cached_input_tokens, usage.cached_input_tokens),
            (&mut self.cost_microusd, usage.cost_microusd),
        ] {
            if let Some(n) = increment {
                *total = Some(total.unwrap_or_default().saturating_add(n));
            }
        }
    }
}

/// В ошибках нет URL, заголовков, содержимого запроса или ответа провайдера.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum ModelError {
    #[error("The model adapter does not support reasoning effort {}.", .0.as_str())]
    ReasoningEffortUnsupported(ReasoningEffort),
    #[error("This model does not support images. Choose a Vision model with /model.")]
    VisionUnsupported,
    #[error("An attached image is missing or corrupt. Restore the project's media store.")]
    MissingImage,
    #[error("model request cancelled")]
    Cancelled,
    #[error("model connection failed")]
    Network,
    #[error("model provider rate limit reached; wait before trying again")]
    RateLimited,
    #[error(
        "model provider subscription usage limit reached; wait for the limit to reset or use another connection"
    )]
    SubscriptionLimitReached,
    #[error("model provider quota exhausted; check the provider's billing and usage limits")]
    QuotaExceeded,
    #[error("model context window exceeded")]
    ContextLengthExceeded,
    #[error("model context window exceeded ({0} tokens)")]
    ContextWindow(std::num::NonZeroU32),
    #[error("model output limit exceeded ({0} tokens)")]
    OutputLimit(std::num::NonZeroU32),
    #[error(
        "model provider refused the request under its content or usage policy; the credential itself is valid"
    )]
    Blocked,
    #[error("invalid model request")]
    InvalidRequest,
    #[error(
        "provider continuation state is unavailable; use a fresh session or explicitly choose a model that can continue from portable history. Do not repeat completed tool actions."
    )]
    ContinuationUnavailable,
    #[error("model authentication failed")]
    Authentication,
    #[error("model server returned HTTP {0}")]
    HttpStatus(u16),
    #[error("model server reported an error")]
    Provider,
    #[error("model stream ended before completion")]
    Interrupted,
    #[error("model stream stalled")]
    Stalled,
    #[error(
        "model recovery budget exhausted; try again when the provider is available (completed tools are not automatically replayed)"
    )]
    RetryExhausted,
    #[error("model response changed after reconnect; partial answer discarded, resume the turn")]
    Diverged,
    #[error("invalid model stream")]
    InvalidStream,
}
