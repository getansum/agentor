mod retry;
mod stream;
mod wire;

use reqwest::{Client, StatusCode, Url, header::HeaderValue, redirect::Policy};
use thiserror::Error;

use crate::{CancellationToken, ModelError, ModelProvider, ModelRequest, ModelStream};

/// HTTP-адаптер Chat Completions. Для чтения потока нужен runtime Tokio.
#[derive(Clone)]
pub struct OpenAiCompatible {
    client: Client,
    endpoint: Url,
    authorization: Option<HeaderValue>,
    succeeded: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum OpenAiConfigError {
    #[error("invalid OpenAI-compatible base URL")]
    InvalidBaseUrl,
    #[error("invalid model API key")]
    InvalidApiKey,
    #[error("could not initialize model HTTP client")]
    Client,
}

impl OpenAiCompatible {
    /// `base_url` — адрес API до `/chat/completions`, например `http://localhost:8000/v1`.
    pub fn new(base_url: &str, api_key: Option<&str>) -> Result<Self, OpenAiConfigError> {
        let mut endpoint = Url::parse(base_url).map_err(|_| OpenAiConfigError::InvalidBaseUrl)?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(OpenAiConfigError::InvalidBaseUrl);
        }
        endpoint
            .path_segments_mut()
            .map_err(|_| OpenAiConfigError::InvalidBaseUrl)?
            .pop_if_empty()
            .extend(["chat", "completions"]);

        let authorization = api_key.map(bearer_header).transpose()?;
        let client = Client::builder()
            .redirect(Policy::none())
            .retry(reqwest::retry::never())
            .tcp_keepalive(std::time::Duration::from_secs(30))
            .build()
            .map_err(|_| OpenAiConfigError::Client)?;

        Ok(Self {
            client,
            endpoint,
            authorization,
            succeeded: Default::default(),
        })
    }

    async fn send(&self, request: &ModelRequest) -> Result<reqwest::Response, ModelError> {
        let started = std::time::Instant::now();
        tracing::info!(
            event = "model_http_started",
            model = request.model,
            host = self.endpoint.host_str(),
            messages = request.messages.len(),
            tools = request.tools.len(),
            max_output_tokens = request.generation.max_output_tokens
        );
        let mut http_request = self
            .client
            .post(self.endpoint.clone())
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(&wire::Request::from(request));
        if let Some(authorization) = &self.authorization {
            http_request = http_request.header(reqwest::header::AUTHORIZATION, authorization);
        }
        let response = http_request.send().await.map_err(|error| {
            tracing::warn!(
                event = "model_http_failed",
                builder = error.is_builder(),
                timeout = error.is_timeout(),
                connect = error.is_connect(),
                elapsed_ms = started.elapsed().as_millis() as u64
            );
            if error.is_builder() {
                ModelError::InvalidRequest
            } else {
                ModelError::Network
            }
        })?;
        tracing::info!(
            event = "model_http_response",
            status = response.status().as_u16(),
            elapsed_ms = started.elapsed().as_millis() as u64
        );
        Ok(response)
    }
}

fn bearer_header(api_key: &str) -> Result<HeaderValue, OpenAiConfigError> {
    if api_key.is_empty() || !api_key.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(OpenAiConfigError::InvalidApiKey);
    }
    let mut value = HeaderValue::from_str(&format!("Bearer {api_key}"))
        .map_err(|_| OpenAiConfigError::InvalidApiKey)?;
    value.set_sensitive(true);
    Ok(value)
}

impl ModelProvider for OpenAiCompatible {
    fn stream(&self, request: ModelRequest, cancellation: CancellationToken) -> ModelStream {
        retry::stream(self.clone(), request, cancellation)
    }
}

async fn http_error(mut response: reqwest::Response) -> ModelError {
    let status = response.status();
    // Ограничиваем объём недоверенного тела, которое читаем для классификации.
    const MAX_ERROR_BYTES: usize = 8 * 1024;
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        if chunk.len() > MAX_ERROR_BYTES - body.len() {
            break;
        }
        body.extend_from_slice(&chunk);
    }
    let classified = serde_json::from_slice::<wire::Chunk>(&body)
        .ok()
        .and_then(|chunk| chunk.error)
        .map(|error| error.kind())
        .unwrap_or(ModelError::Provider);
    tracing::warn!(event="model_http_rejected", status=status.as_u16(), classification=?classified);
    match status {
        StatusCode::FORBIDDEN => ModelError::Authentication,
        _ if classified != ModelError::Provider => classified,
        StatusCode::TOO_MANY_REQUESTS => ModelError::RateLimited,
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => ModelError::InvalidRequest,
        status => ModelError::HttpStatus(status.as_u16()),
    }
}
