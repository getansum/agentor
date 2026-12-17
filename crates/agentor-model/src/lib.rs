//! Переносимый контракт моделей и адаптер OpenAI Chat Completions.

mod contract;
mod embeddings;
mod openai;
#[cfg(test)]
mod tests;

pub use contract::{
    AssistantMessage, FinishReason, GenerationOptions, Message, ModelError, ModelEvent,
    ModelProvider, ModelRequest, ModelResponse, ModelStream, TokenUsage, ToolCall, ToolCallDelta,
    ToolDefinition, ToolResult,
};
pub use embeddings::{EmbeddingError, EmbeddingProvider, HttpEmbeddings};
pub use futures_util::StreamExt;
pub use openai::{OpenAiCompatible, OpenAiConfigError};
pub use tokio_util::sync::CancellationToken;
