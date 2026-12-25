//! Client for an independently configured llama-server.

use crate::openai::{OpenAiCompatible, OpenAiConfigError};
use crate::{CancellationToken, ModelList, ModelProvider, ModelRequest, ModelStream};

mod catalog;
#[cfg(test)]
mod tests;

#[derive(Clone)]
pub struct LlamaCpp(OpenAiCompatible);

impl LlamaCpp {
    /// `base_url` is the server root, optionally including a reverse-proxy prefix.
    pub fn new(base_url: &str, api_key: Option<&str>) -> Result<Self, OpenAiConfigError> {
        OpenAiCompatible::llama_cpp(base_url, api_key).map(Self)
    }

    pub fn with_vision(self, vision: Option<bool>) -> Self {
        Self(self.0.with_vision(vision))
    }

    /// Replace the waiting and recovery limits of this connection.
    pub fn with_retry_policy(self, policy: crate::RetryPolicy) -> Self {
        Self(self.0.with_retry_policy(policy))
    }

    /// Send the reasoning of earlier steps back, see [`OpenAiCompatible::echo_reasoning`].
    pub fn echo_reasoning(self) -> Self {
        Self(self.0.echo_reasoning())
    }

    /// Whether this adapter replays the reasoning stored with the conversation.
    pub fn replays_reasoning(&self) -> bool {
        self.0.replays_reasoning()
    }

    /// Use a stored static key scoped to this server root, not to `/v1`.
    pub fn with_account(self, account: agentor_auth::Account) -> Result<Self, OpenAiConfigError> {
        if account.subscription() || account.yandex() {
            return Err(OpenAiConfigError::InvalidApiKey);
        }
        self.0.with_account(account).map(Self)
    }

    /// Supported by the llama-server wire format. Template levels may vary.
    pub fn accepts_reasoning_effort(_effort: crate::ReasoningEffort) -> bool {
        true
    }

    /// Discover advertised models without waking router children or managing weights.
    pub async fn list_models(&self) -> Option<ModelList> {
        let rows = self.0.get_json(&["v1", "models"]).await?;
        let mut models = catalog::parse_models(&rows)?;
        if !models.is_empty()
            && let Some(props) = self.0.get_json(&["props"]).await
        {
            catalog::apply_props(&mut models, &props);
        }
        Some(models)
    }
}

impl ModelProvider for LlamaCpp {
    fn supports_reasoning_effort(&self, model: &str, effort: crate::ReasoningEffort) -> bool {
        self.0.supports_reasoning_effort(model, effort)
    }

    fn stream(&self, request: ModelRequest, cancellation: CancellationToken) -> ModelStream {
        self.0.stream(request, cancellation)
    }
}
