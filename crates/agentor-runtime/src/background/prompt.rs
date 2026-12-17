use std::{path::Path, sync::Arc};

use agentor_model::{
    CancellationToken, FinishReason, GenerationOptions, ModelError, ModelProvider,
};
use agentor_tasks::{TaskHandle, TaskId, TaskInfo, TaskKind, TaskOutcome, TaskOwner, TaskRegistry};
use thiserror::Error;

use crate::text_generation::{self, TextGenerationError, TextRequest};

#[cfg(test)]
#[path = "prompt_tests.rs"]
mod tests;

const MAX_PROMPT_BYTES: usize = 16 * 1024;
const MAX_RESPONSE_BYTES: usize = 8 * 1024;
const MAX_OUTPUT_TOKENS: u32 = 1024;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PromptError {
    #[error("Background prompt must not be blank.")]
    EmptyPrompt,
    #[error("Background prompt exceeds {MAX_PROMPT_BYTES} bytes.")]
    PromptTooLarge,
    #[error("Background prompt response exceeds {MAX_RESPONSE_BYTES} bytes.")]
    ResponseTooLarge,
    #[error("Background prompt response contains a tool call.")]
    ToolCall,
    #[error("Background prompt stream ended before completion.")]
    IncompleteResponse,
    #[error("Background prompt stopped with finish reason {0:?}.")]
    UnsuccessfulFinish(FinishReason),
    #[error("Background prompt response is blank.")]
    EmptyResponse,
    #[error("Background prompt request failed: {0}.")]
    Provider(#[source] ModelError),
}

pub type PromptTaskHandle = TaskHandle<Box<str>, PromptError>;

/// Owns a local prompt ID namespace and its in-memory results.
/// Each accepted start can send a single text request; dropping this controller
/// requests cancellation of all its unfinished tasks.
pub struct BackgroundPrompts {
    info: TaskInfo,
    provider: Arc<dyn ModelProvider>,
    model: String,
    registry: TaskRegistry<Box<str>, PromptError>,
}

impl BackgroundPrompts {
    pub fn new(workspace: &Path, provider: Arc<dyn ModelProvider>, model: &str) -> Self {
        Self {
            info: TaskInfo {
                initiator: "user".to_owned(),
                owner: TaskOwner::Runtime,
                parent: None,
                workspace: workspace.to_owned(),
                kind: TaskKind::Generation,
            },
            provider,
            model: model.to_owned(),
            registry: TaskRegistry::default(),
        }
    }

    /// Starts one isolated, tool-free request. Call from a Tokio runtime.
    /// The handle supports progress subscriptions, cancellation and repeatable waits.
    pub fn start(&mut self, prompt: &str) -> Result<PromptTaskHandle, PromptError> {
        if prompt.len() > MAX_PROMPT_BYTES {
            return Err(PromptError::PromptTooLarge);
        }
        if prompt.trim().is_empty() {
            return Err(PromptError::EmptyPrompt);
        }

        let request = TextRequest {
            model: self.model.clone(),
            instructions: None,
            prompt: prompt.to_owned(),
            generation: GenerationOptions {
                max_output_tokens: Some(MAX_OUTPUT_TOKENS),
                ..GenerationOptions::default()
            },
            max_response_bytes: MAX_RESPONSE_BYTES,
        };
        let provider = Arc::clone(&self.provider);
        let task = self.registry.spawn(self.info.clone(), move |cancellation| {
            run_prompt(provider, request, cancellation)
        });
        Ok(task)
    }

    /// Looks up an ID in this service's local namespace.
    pub fn get_local(&self, id: TaskId) -> Option<PromptTaskHandle> {
        self.registry.get(id)
    }

    /// Returns handles in registration order. Their numeric IDs are local to this service.
    pub fn list(&self) -> Vec<PromptTaskHandle> {
        self.registry.list()
    }
}

impl Drop for BackgroundPrompts {
    fn drop(&mut self) {
        self.registry.cancel_owner(&self.info.owner);
    }
}

async fn run_prompt(
    provider: Arc<dyn ModelProvider>,
    request: TextRequest,
    cancellation: CancellationToken,
) -> TaskOutcome<Box<str>, PromptError> {
    let result = text_generation::generate(provider.as_ref(), request, &cancellation).await;
    match result {
        _ if cancellation.is_cancelled() => TaskOutcome::Cancelled,
        Ok(text) => TaskOutcome::Completed(text.into_boxed_str()),
        Err(TextGenerationError::Cancelled) => TaskOutcome::Cancelled,
        Err(TextGenerationError::ResponseTooLarge) => {
            TaskOutcome::Failed(PromptError::ResponseTooLarge)
        }
        Err(TextGenerationError::ToolCall) => TaskOutcome::Failed(PromptError::ToolCall),
        Err(TextGenerationError::IncompleteResponse) => {
            TaskOutcome::Failed(PromptError::IncompleteResponse)
        }
        Err(TextGenerationError::UnsuccessfulFinish(reason)) => {
            TaskOutcome::Failed(PromptError::UnsuccessfulFinish(reason))
        }
        Err(TextGenerationError::EmptyResponse) => TaskOutcome::Failed(PromptError::EmptyResponse),
        Err(TextGenerationError::Provider(error)) => {
            TaskOutcome::Failed(PromptError::Provider(error))
        }
    }
}
