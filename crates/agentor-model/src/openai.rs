#[cfg(test)]
mod prefix_tests;
mod reasoning_details;
mod responses;
mod retry;
mod stream;
mod thinking;
mod wire;
#[cfg(test)]
mod wire_tests;

use reqwest::{
    Client, StatusCode, Url,
    header::{HeaderMap, HeaderValue},
    redirect::Policy,
};
use thiserror::Error;

use crate::{CancellationToken, ModelError, ModelProvider, ModelRequest, ModelStream};

/// Tokens the state of one assistant message adds to a request for `model`, estimated
/// from the parts its adapter sends back. The tokenizer of hidden reasoning is unknown,
/// so sizes are converted at four bytes a token.
pub(crate) fn continuation_tokens(entry: &crate::Continuation, model: &str) -> u64 {
    if entry.kind == thinking::KIND {
        thinking::replayed_bytes(entry, model) / 4
    } else {
        responses::replayed_bytes(entry, model)
            .saturating_add(reasoning_details::replayed_bytes(entry, model))
            / 4
    }
}

/// Bytes of reasoning behind one encrypted, base64-encoded field.
fn decrypted_bytes(encoded: &serde_json::Value) -> u64 {
    encoded
        .as_str()
        .map_or(0, |encoded| encoded.len() as u64 / 4 * 3)
}

fn text_bytes(value: &serde_json::Value) -> u64 {
    value.as_str().map_or(0, |text| text.len() as u64)
}

/// HTTP-адаптер Chat Completions. Для чтения потока нужен runtime Tokio.
#[derive(Clone)]
pub struct OpenAiCompatible {
    vision: Option<bool>,
    llama_cpp: bool,
    inference_headers: HeaderMap,
    client: Client,
    endpoint: Url,
    base: Url,
    account: Option<agentor_auth::Account>,
    responses: Option<responses::State>,
    thinking: Option<thinking::Mode>,
    authorization: Option<HeaderValue>,
    succeeded: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// How long one second of the retry policy lasts.
    retry_clock: retry::RetryClock,
    /// Explicit Chat Completions field of the output cap; `None` follows the endpoint.
    output_limit_field: Option<crate::OutputLimitField>,
    /// Whether Chat Completions requests ask for usage in the stream.
    stream_usage: bool,
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum OpenAiConfigError {
    #[error("invalid OpenAI-compatible base URL")]
    InvalidBaseUrl,
    #[error("invalid model API key")]
    InvalidApiKey,
    #[error("invalid model routing scope")]
    InvalidRoutingScope,
    #[error("could not initialize model HTTP client")]
    Client,
}

impl OpenAiCompatible {
    /// `base_url` — адрес API до `/chat/completions`, например `http://localhost:8000/v1`.
    pub fn new(base_url: &str, api_key: Option<&str>) -> Result<Self, OpenAiConfigError> {
        Self::chat(base_url, api_key, false)
    }

    pub(crate) fn llama_cpp(
        base_url: &str,
        api_key: Option<&str>,
    ) -> Result<Self, OpenAiConfigError> {
        Self::chat(base_url, api_key, true)
    }

    fn chat(
        base_url: &str,
        api_key: Option<&str>,
        llama_cpp: bool,
    ) -> Result<Self, OpenAiConfigError> {
        let mut endpoint = Url::parse(base_url).map_err(|_| OpenAiConfigError::InvalidBaseUrl)?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(OpenAiConfigError::InvalidBaseUrl);
        }
        let base = endpoint.clone();
        {
            let mut path = endpoint
                .path_segments_mut()
                .map_err(|_| OpenAiConfigError::InvalidBaseUrl)?;
            path.pop_if_empty();
            if llama_cpp {
                path.push("v1");
            }
            path.extend(["chat", "completions"]);
        }

        let authorization = api_key.map(bearer_header).transpose()?;
        let client = Client::builder()
            .redirect(Policy::none())
            .retry(reqwest::retry::never())
            .tcp_keepalive(std::time::Duration::from_secs(30))
            .build()
            .map_err(|_| OpenAiConfigError::Client)?;

        Ok(Self {
            vision: None,
            llama_cpp,
            inference_headers: HeaderMap::new(),
            base,
            account: None,
            responses: None,
            thinking: None,
            client,
            endpoint,
            authorization,
            succeeded: Default::default(),
            retry_clock: retry::RetryClock::default(),
            output_limit_field: None,
            stream_usage: true,
        })
    }

    /// Shortens the second of the retry policy so its waits run in real time.
    #[cfg(test)]
    pub(crate) fn with_retry_second(mut self, second: std::time::Duration) -> Self {
        self.retry_clock = self.retry_clock.with_second(second);
        self
    }

    /// Name the Chat Completions field of the output cap for servers that know
    /// only one of them. `None` keeps the field the endpoint implies.
    pub fn with_output_limit_field(mut self, field: Option<crate::OutputLimitField>) -> Self {
        self.output_limit_field = field;
        self
    }

    /// Whether Chat Completions requests carry `stream_options.include_usage`.
    /// Turn it off for servers that reject the field.
    pub fn with_stream_usage(mut self, usage: bool) -> Self {
        self.stream_usage = usage;
        self
    }

    /// Replace the waiting and recovery limits of this connection.
    pub fn with_retry_policy(mut self, policy: crate::RetryPolicy) -> Self {
        self.retry_clock.policy = policy;
        self
    }

    pub fn with_vision(mut self, vision: Option<bool>) -> Self {
        self.vision = vision;
        self
    }

    pub(crate) fn with_inference_headers(mut self, headers: HeaderMap) -> Self {
        self.inference_headers = headers;
        self
    }

    pub(crate) fn base_url(&self) -> &Url {
        &self.base
    }

    pub fn with_account(
        mut self,
        account: agentor_auth::Account,
    ) -> Result<Self, OpenAiConfigError> {
        if account.resource() != self.base.as_str() {
            return Err(OpenAiConfigError::InvalidBaseUrl);
        }
        self.account = Some(account);
        Ok(self)
    }

    /// Opt in only for endpoints implementing the DeepSeek Thinking wire contract.
    /// Strict: a tool chain without stored reasoning fails before the request.
    pub fn deepseek_thinking(mut self) -> Self {
        if self.responses.is_none() && !self.llama_cpp {
            self.thinking = Some(thinking::Mode::strict());
        }
        self
    }

    /// Replay reasoning on official endpoints whose contract expects it back
    /// (DeepSeek API and Z.ai GLM chat). Lenient: a history restored or compacted
    /// without its reasoning continues without it instead of failing the request.
    pub fn reasoning_replay(mut self) -> Self {
        if self.responses.is_none() && !self.llama_cpp {
            self.thinking = Some(thinking::Mode::lenient());
        }
        self
    }

    /// Send the reasoning a Chat Completions server returned back to it in the same
    /// field, for models whose template expects it within a tool chain. Of long reasoning
    /// only the end goes back. Lenient, and changes nothing else in the request. Does nothing on OpenRouter, whose reasoning blocks are replayed.
    pub fn echo_reasoning(mut self) -> Self {
        if self.responses.is_none() && !self.replays_reasoning_details() {
            self.thinking = Some(thinking::Mode::echo());
        }
        self
    }

    /// Whether this adapter replays the reasoning stored with the conversation.
    pub fn replays_reasoning(&self) -> bool {
        self.thinking.is_some()
    }

    /// Require the provider state of unfinished tool chains: a chain whose stored
    /// Responses items the conversation lost fails before the request.
    pub fn require_responses_state(mut self) -> Self {
        if let Some(state) = self.responses.as_mut() {
            state.require_live = true;
        }
        self
    }

    pub fn responses(mut self) -> Self {
        self.thinking = None;
        self.endpoint = self.base.clone();
        if let Ok(mut path) = self.endpoint.path_segments_mut() {
            path.pop_if_empty().push("responses");
        }
        self.responses = Some(responses::State {
            // The ChatGPT backend serves summaries to every subscription.
            summaries: self
                .account
                .as_ref()
                .is_some_and(agentor_auth::Account::subscription),
            ..Default::default()
        });
        self
    }

    /// Ask a Responses endpoint for reasoning summaries. They are display only, and
    /// keep a long reasoning phase from looking like a stalled connection. Not every
    /// account may request them, so this is opt-in.
    pub fn reasoning_summaries(mut self) -> Self {
        if let Some(state) = self.responses.as_mut() {
            state.summaries = true;
        }
        self
    }

    async fn authorized(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, ModelError> {
        let send = |req: reqwest::RequestBuilder| async move {
            req.send().await.map_err(|e| {
                if e.is_builder() {
                    ModelError::InvalidRequest
                } else {
                    ModelError::Network
                }
            })
        };
        if let Some(account) = &self.account {
            let auth_error = |e| match e {
                agentor_auth::AuthError::Network => ModelError::Network,
                _ => ModelError::Authentication,
            };
            let token = account.token(None).await.map_err(auth_error)?;
            let response = send(
                request
                    .try_clone()
                    .ok_or(ModelError::InvalidRequest)?
                    .bearer_auth(&token),
            )
            .await?;
            if response.status() != StatusCode::UNAUTHORIZED {
                return Ok(response);
            }
            let fresh = account.token(Some(&token)).await.map_err(auth_error)?;
            let retry = send(request.bearer_auth(fresh)).await?;
            if retry.status() == StatusCode::UNAUTHORIZED {
                return Err(ModelError::Authentication);
            }
            return Ok(retry);
        }
        let request = if let Some(auth) = &self.authorization {
            request.header(reqwest::header::AUTHORIZATION, auth)
        } else {
            request
        };
        send(request).await
    }

    pub(crate) async fn get_json(&self, path: &[&str]) -> Option<serde_json::Value> {
        let response = self.get_at_path(path, HeaderMap::new(), &[]).await?;
        crate::catalog::json(response).await
    }

    /// A failed or malformed response must not replace a previously successful list.
    pub async fn list_models(&self) -> Option<crate::ModelList> {
        let response = self.get_catalog("models", HeaderMap::new(), &[]).await?;
        let opencodex = response.headers().contains_key("x-opencodex-served-by");
        let data = crate::catalog::json(response).await?;
        let mut models = crate::catalog::parse_list(&data)?;
        if opencodex && data["data"].is_array() {
            // opencodex selects the Codex catalog by the presence of client_version.
            let catalog = match self
                .get_catalog(
                    "models",
                    HeaderMap::new(),
                    &[("client_version", env!("CARGO_PKG_VERSION"))],
                )
                .await
            {
                Some(response) => crate::catalog::json(response).await,
                None => None,
            };
            crate::catalog::apply_opencodex_windows(&mut models, &data, catalog.as_ref());
        }
        Some(models)
    }

    pub(crate) async fn get_catalog(
        &self,
        segment: &str,
        headers: HeaderMap,
        query: &[(&str, &str)],
    ) -> Option<reqwest::Response> {
        self.get_at_path(&[segment], headers, query).await
    }

    async fn get_at_path(
        &self,
        path: &[&str],
        headers: HeaderMap,
        query: &[(&str, &str)],
    ) -> Option<reqwest::Response> {
        let mut url = self.base.clone();
        url.path_segments_mut().ok()?.pop_if_empty().extend(path);
        self.authorized(
            self.client
                .get(url)
                .headers(headers)
                .query(query)
                .timeout(std::time::Duration::from_secs(10)),
        )
        .await
        .ok()
    }

    /// Wire support, independent of credentials and model catalog availability.
    pub fn accepts_reasoning_effort(
        base_url: &Url,
        responses: bool,
        deepseek_thinking: bool,
        effort: crate::ReasoningEffort,
    ) -> bool {
        use crate::ReasoningEffort::*;
        // Z.ai (GLM): thinking cannot be switched off for GLM-5.4/5.3 and the API
        // accepts only low/high/max there; other values are mapped or ignored.
        // The host wins even when a DeepSeek contract is also configured.
        if !responses && Self::is_zai(base_url.as_str()) {
            return matches!(effort, Low | High | Max);
        }
        if !responses && deepseek_thinking {
            return matches!(effort, None | Low | High | Max);
        }
        true
    }

    /// Official Z.ai hosts, Coding Plan endpoint included.
    pub fn is_zai(base_url: &str) -> bool {
        Self::url_host(base_url).is_some_and(|host| host == "api.z.ai" || host.ends_with(".z.ai"))
    }

    /// Official DeepSeek API hosts.
    pub fn is_deepseek(base_url: &str) -> bool {
        Self::url_host(base_url)
            .is_some_and(|host| host == "api.deepseek.com" || host.ends_with(".deepseek.com"))
    }

    fn url_host(base_url: &str) -> Option<&str> {
        base_url
            .trim()
            .strip_prefix("https://")
            .or_else(|| base_url.trim().strip_prefix("http://"))
            .and_then(|rest| rest.split(['/', '?', '#']).next())
            .and_then(|authority| authority.rsplit('@').next())
            .and_then(|host| host.split(':').next())
    }

    /// A plain Chat Completions connection to OpenRouter, whose reasoning blocks
    /// are replayed. An explicit DeepSeek contract on the same host takes precedence.
    fn replays_reasoning_details(&self) -> bool {
        self.thinking.is_none()
            && self.responses.is_none()
            && self.base.host_str() == Some("openrouter.ai")
    }

    fn cache_routing<'a>(&self, request: &'a ModelRequest) -> wire::CacheRouting<'a> {
        let key = request.cache_key.as_deref();
        match self.base.host_str() {
            Some("api.openai.com" | "chatgpt.com") => wire::CacheRouting::OpenAi(key),
            Some("openrouter.ai") => wire::CacheRouting::OpenRouter(key),
            _ => wire::CacheRouting::None,
        }
    }

    /// OpenRouter also accepts the OpenAI field in Responses requests.
    fn responses_cache_key<'a>(&self, request: &'a ModelRequest) -> Option<&'a str> {
        match self.cache_routing(request) {
            wire::CacheRouting::OpenAi(key) | wire::CacheRouting::OpenRouter(key) => key,
            wire::CacheRouting::None => None,
        }
    }

    fn thinking_for(&self, request: &ModelRequest) -> Option<thinking::Mode> {
        self.thinking
            .filter(|_| request.generation.reasoning_effort != Some(crate::ReasoningEffort::None))
    }

    fn prepare(&self, request: &ModelRequest) -> Result<reqwest::RequestBuilder, ModelError> {
        request.validate_reasoning_effort(self)?;
        agentor_diagnostics::info!(
            event = "model_http_started",
            model = request.model,
            host = self.endpoint.host_str(),
            messages = request.messages.len(),
            tools = request.tools.len(),
            max_output_tokens = request.generation.max_output_tokens
        );
        let http_request = self
            .client
            .post(self.endpoint.clone())
            .headers(self.inference_headers.clone())
            .header(reqwest::header::ACCEPT, "text/event-stream");
        let http_request = match &self.responses {
            Some(state)
                if self
                    .account
                    .as_ref()
                    .is_some_and(agentor_auth::Account::subscription) =>
            {
                // ChatGPT rejects large uncompressed prompts. Other gateways may not support zstd.
                let json = serde_json::to_vec(
                    &state
                        .body(request)?
                        .with_cache_key(self.responses_cache_key(request)),
                )
                .map_err(|_| ModelError::InvalidRequest)?;
                crate::prefix::capture(request, &json, true);
                agentor_diagnostics::capture(
                    agentor_diagnostics::ArtifactKind::ModelRequest,
                    || json.clone(),
                );
                let payload =
                    zstd::bulk::compress(&json, 1).map_err(|_| ModelError::InvalidRequest)?;
                http_request
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .header(reqwest::header::CONTENT_ENCODING, "zstd")
                    .body(payload)
            }
            state => {
                let json = match state {
                    Some(state) => serde_json::to_vec(
                        &state
                            .body(request)?
                            .with_cache_key(self.responses_cache_key(request)),
                    ),
                    None => {
                        // The dialect follows adapter state, not the request: a
                        // disabled-effort DeepSeek request still declares `disabled`.
                        let replay = self
                            .thinking_for(request)
                            .map(|state| state.resolve(request))
                            .transpose()?;
                        serde_json::to_vec(
                            &wire::Request::chat(
                                request,
                                self.llama_cpp,
                                self.replays_reasoning_details(),
                                self.thinking.as_ref().map(|mode| {
                                    if mode.is_echo() {
                                        wire::Thinking::Echo
                                    } else if Self::is_zai(self.base.as_str()) {
                                        wire::Thinking::Glm
                                    } else {
                                        wire::Thinking::DeepSeek
                                    }
                                }),
                                Self::is_zai(self.base.as_str()),
                                replay.as_ref(),
                            )
                            .with_output_limit_field(self.output_limit_field)
                            .with_stream_usage(self.stream_usage)
                            .with_cache_routing(self.cache_routing(request)),
                        )
                    }
                }
                .map_err(|_| ModelError::InvalidRequest)?;
                crate::prefix::capture(request, &json, state.is_some());
                agentor_diagnostics::capture(
                    agentor_diagnostics::ArtifactKind::ModelRequest,
                    || json.clone(),
                );
                http_request
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(json)
            }
        };
        Ok(http_request)
    }

    async fn send(
        &self,
        request: &reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, ModelError> {
        let started = std::time::Instant::now();
        let response = self
            .authorized(request.try_clone().ok_or(ModelError::InvalidRequest)?)
            .await?;
        agentor_diagnostics::info!(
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
    fn supports_reasoning_effort(&self, _model: &str, effort: crate::ReasoningEffort) -> bool {
        if self.llama_cpp {
            crate::LlamaCpp::accepts_reasoning_effort(effort)
        } else {
            Self::accepts_reasoning_effort(
                &self.base,
                self.responses.is_some(),
                self.thinking.is_some_and(|mode| !mode.is_echo()),
                effort,
            )
        }
    }

    fn supports_late_system_messages(&self) -> bool {
        // Responses supports ordered system items. Chat templates may require
        // a single leading system message (including on local servers).
        self.responses.is_some()
    }

    fn stream(&self, request: ModelRequest, cancellation: CancellationToken) -> ModelStream {
        if self.vision == Some(false) && !request.images.is_empty() {
            return Box::pin(futures_util::stream::once(async {
                Err(ModelError::VisionUnsupported)
            }));
        }
        retry::stream(self.clone(), request, cancellation)
    }
}

async fn http_error(mut response: reqwest::Response, llama_cpp: bool, zai: bool) -> ModelError {
    let status = response.status();
    if llama_cpp && matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return ModelError::Authentication;
    }
    // Ограничиваем объём недоверенного тела, которое читаем для классификации.
    const MAX_ERROR_BYTES: usize = 8 * 1024;
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        if chunk.len() > MAX_ERROR_BYTES - body.len() {
            break;
        }
        body.extend_from_slice(&chunk);
    }
    agentor_diagnostics::capture(agentor_diagnostics::ArtifactKind::ModelResponse, || {
        body.clone()
    });
    let error = serde_json::from_slice::<wire::Chunk>(&body)
        .ok()
        .and_then(|chunk| chunk.error);
    let classified = error
        .as_ref()
        .map_or(ModelError::Provider, |error| error.kind(llama_cpp, zai));
    agentor_diagnostics::warn!(event="model_http_rejected", status=status.as_u16(), classification=?classified);
    match status {
        // A moderated request or a spent budget of a valid key is not a bad credential.
        StatusCode::FORBIDDEN => error
            .as_ref()
            .and_then(wire::ProviderError::forbidden)
            .unwrap_or(ModelError::Authentication),
        _ if classified != ModelError::Provider => classified,
        StatusCode::TOO_MANY_REQUESTS => ModelError::RateLimited,
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => ModelError::InvalidRequest,
        status => ModelError::HttpStatus(status.as_u16()),
    }
}

#[cfg(test)]
mod continuation_tests {
    use crate::Continuation;
    use serde_json::json;

    #[test]
    fn replayed_reasoning_is_estimated_without_the_parts_already_in_the_message() {
        let entry = |kind: &str, state| Continuation {
            kind: kind.into(),
            state,
        };
        let text = "r".repeat(400);
        let chat = entry(super::thinking::KIND, json!({"model":"m","reasoning":text}));
        assert_eq!(chat.estimated_tokens("m"), 100);
        assert_eq!(chat.estimated_tokens("other"), 0);
        // The call and the encryption framing are not reasoning.
        let responses = entry(
            "openai-responses/items/v1",
            json!({"model":"m","items":[
                {"type":"reasoning","encrypted_content":text,"summary":[{"text":"shown"}]},
                {"type":"function_call","arguments":"x".repeat(4000)},
            ]}),
        );
        assert_eq!(responses.estimated_tokens("m"), 75);
        let details = entry(
            "openrouter/reasoning-details/v1",
            json!({"model":"m","details":[
                {"type":"reasoning.text","text":text,"signature":"s".repeat(4000)},
                {"type":"reasoning.encrypted","data":text},
            ]}),
        );
        assert_eq!(details.estimated_tokens("m"), 175);
        assert_eq!(
            entry("unknown", json!({"model":"m"})).estimated_tokens("m"),
            0
        );
    }
}
