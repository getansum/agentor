//! Native Ollama HTTP adapter. It only talks to the configured server.

mod discovery;
mod stream;
#[cfg(test)]
mod tests;
mod wire;

use std::{num::NonZeroU32, time::Duration};

use reqwest::{Client, RequestBuilder, Response, Url, header::HeaderValue, redirect::Policy};

use crate::{
    CancellationToken, ModelError, ModelList, ModelProvider, ModelRequest, ModelStream,
    OpenAiConfigError, ReasoningEffort,
};

#[derive(Clone)]
pub struct Ollama {
    base: Url,
    client: Client,
    authorization: Option<HeaderValue>,
    account: Option<agentor_auth::Account>,
    vision: Option<bool>,
    context_window: Option<NonZeroU32>,
    /// Silence after which a request is abandoned as stalled.
    idle_timeout: Duration,
}

impl Ollama {
    /// `base_url` is the root before `/api`, optionally including a reverse-proxy prefix.
    pub fn new(base_url: &str, api_key: Option<&str>) -> Result<Self, OpenAiConfigError> {
        let base = Url::parse(base_url).map_err(|_| OpenAiConfigError::InvalidBaseUrl)?;
        if !matches!(base.scheme(), "http" | "https")
            || base.host_str().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(OpenAiConfigError::InvalidBaseUrl);
        }
        let authorization = api_key.map(bearer_header).transpose()?;
        let client = Client::builder()
            .redirect(Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(10))
            .tcp_keepalive(Duration::from_secs(30))
            .build()
            .map_err(|_| OpenAiConfigError::Client)?;
        Ok(Self {
            base,
            client,
            authorization,
            account: None,
            vision: None,
            context_window: None,
            idle_timeout: crate::RetryPolicy::default().idle_timeout,
        })
    }

    /// Bind an existing stored key to its canonical server root.
    pub fn with_account(
        mut self,
        account: agentor_auth::Account,
    ) -> Result<Self, OpenAiConfigError> {
        if account.resource() != self.base.as_str() || account.subscription() || account.yandex() {
            return Err(OpenAiConfigError::InvalidBaseUrl);
        }
        self.account = Some(account);
        self.authorization = None;
        Ok(self)
    }

    pub fn with_vision(mut self, vision: Option<bool>) -> Self {
        self.vision = vision;
        self
    }

    /// Set `options.num_ctx` explicitly; `None` leaves the serving context to Ollama.
    pub fn with_context_window(mut self, window: Option<NonZeroU32>) -> Self {
        self.context_window = window;
        self
    }

    /// Apply the waiting limit of `policy`. The native adapter never retries: a
    /// local server answers a repeated request no differently.
    pub fn with_retry_policy(mut self, policy: crate::RetryPolicy) -> Self {
        self.idle_timeout = policy.idle_timeout;
        self
    }

    /// Named effort levels require model support. The stock GPT-OSS template only
    /// supports three levels and cannot actually disable thinking.
    pub fn accepts_reasoning_effort(model: &str, effort: ReasoningEffort) -> bool {
        let name = model.rsplit('/').next().unwrap_or(model);
        let name = name.split_once(':').map_or(name, |(name, _)| name);
        !name.eq_ignore_ascii_case("gpt-oss")
            || matches!(
                effort,
                ReasoningEffort::Low | ReasoningEffort::Medium | ReasoningEffort::High
            )
    }

    /// `/api/tags` grants availability; best-effort `/api/show` adds local metadata.
    pub async fn list_models(&self) -> Option<ModelList> {
        discovery::list(self).await
    }

    fn endpoint(&self, action: &str) -> Url {
        let mut url = self.base.clone();
        // A validated HTTP(S) URL always supports path segments.
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty().extend(["api", action]);
        }
        url
    }

    async fn send(&self, request: RequestBuilder) -> Result<Response, ModelError> {
        let auth = if let Some(account) = &self.account {
            let token = account.token(None).await.map_err(|e| match e {
                agentor_auth::AuthError::Network => ModelError::Network,
                _ => ModelError::Authentication,
            })?;
            Some(bearer_header(&token).map_err(|_| ModelError::Authentication)?)
        } else {
            self.authorization.clone()
        };
        let request = match auth {
            Some(value) => request.header(reqwest::header::AUTHORIZATION, value),
            None => request,
        };
        request.send().await.map_err(|e| {
            if e.is_builder() {
                ModelError::InvalidRequest
            } else {
                ModelError::Network
            }
        })
    }
}

impl ModelProvider for Ollama {
    fn supports_reasoning_effort(&self, model: &str, effort: ReasoningEffort) -> bool {
        Self::accepts_reasoning_effort(model, effort)
    }

    fn stream(&self, request: ModelRequest, cancellation: CancellationToken) -> ModelStream {
        stream::chat(self.clone(), request, cancellation)
    }
}

fn bearer_header(key: &str) -> Result<HeaderValue, OpenAiConfigError> {
    if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(OpenAiConfigError::InvalidApiKey);
    }
    let mut value = HeaderValue::from_str(&format!("Bearer {key}"))
        .map_err(|_| OpenAiConfigError::InvalidApiKey)?;
    value.set_sensitive(true);
    Ok(value)
}

async fn read_body(mut response: Response, limit: usize) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > limit - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    Some(bytes)
}
