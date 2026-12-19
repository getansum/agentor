//! Переносимый контракт моделей и адаптеры OpenAI и Yandex AI Studio.

mod catalog;
mod contract;
pub use catalog::{ModelList, ModelMetadata, load_reference};
mod embeddings;
mod openai;
mod prefix;
pub mod yandex;
pub use prefix::PrefixTracker;
#[cfg(test)]
mod tests;

pub use agentor_protocol::ImageRef;
pub use contract::{
    AssistantMessage, FinishReason, GenerationOptions, Message, ModelError, ModelEvent,
    ModelProvider, ModelRequest, ModelResponse, ModelStream, TokenUsage, ToolCall, ToolCallDelta,
    ToolDefinition, ToolResult,
};
pub use embeddings::{EmbeddingError, EmbeddingProvider, HttpEmbeddings};
pub use futures_util::StreamExt;
pub use openai::{OpenAiCompatible, OpenAiConfigError};
pub use tokio_util::sync::CancellationToken;
pub use yandex::Subscription;
