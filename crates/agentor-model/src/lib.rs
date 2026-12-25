//! Переносимый контракт моделей и адаптеры облачных и локальных серверов.

mod catalog;
mod contract;
pub use catalog::{ModelList, ModelMetadata, ReferenceCatalog, load_reference};
mod embeddings;
mod llama_cpp;
mod ollama;
mod openai;
mod policy;
mod prefix;
mod repetition;
pub mod yandex;
pub use prefix::PrefixTracker;
pub use repetition::RepetitionDetector;
#[cfg(test)]
mod tests;

pub use agentor_protocol::{ImageRef, ReasoningEffort};
pub use contract::{
    AssistantMessage, Continuation, FinishReason, GenerationOptions, Message, ModelError,
    ModelEvent, ModelProvider, ModelRequest, ModelResponse, ModelStream, TokenUsage, ToolCall,
    ToolCallDelta, ToolDefinition, ToolResult,
};
pub use embeddings::{EmbeddingError, EmbeddingProvider, HttpEmbeddings};
pub use futures_util::StreamExt;
pub use llama_cpp::LlamaCpp;
pub use ollama::Ollama;
pub use openai::{OpenAiCompatible, OpenAiConfigError};
pub use policy::{OutputLimitField, RetryPolicy};
pub use tokio_util::sync::CancellationToken;
pub use yandex::{Subscription, YandexAiStudio};
