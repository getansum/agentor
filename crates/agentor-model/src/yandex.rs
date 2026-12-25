//! Yandex AI Studio inference, catalog and subscription discovery.
use crate::{
    CancellationToken, ModelError, ModelList, ModelProvider, ModelRequest, ModelStream,
    OpenAiCompatible, OpenAiConfigError, ReasoningEffort, catalog::ModelMetadata,
};
use agentor_auth::Account;
use reqwest::{
    Client, StatusCode, Url,
    header::{HeaderMap, HeaderValue},
};
use serde_json::Value;
use std::{sync::Arc, time::Duration};

/// A Yandex AI Studio connection with a fixed folder and OpenAI-compatible transport.
#[derive(Clone)]
pub struct YandexAiStudio {
    transport: OpenAiCompatible,
    folder: Arc<str>,
    folder_header: HeaderValue,
}

impl YandexAiStudio {
    /// `token` is supplied by the caller. Use `with_account` for managed IAM credentials.
    pub fn new(base: &str, token: Option<&str>, folder: &str) -> Result<Self, OpenAiConfigError> {
        if folder.is_empty()
            || !folder
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(OpenAiConfigError::InvalidRoutingScope);
        }
        let folder_header =
            HeaderValue::from_str(folder).map_err(|_| OpenAiConfigError::InvalidRoutingScope)?;
        let mut headers = HeaderMap::new();
        headers.insert("openai-project", folder_header.clone());
        Ok(Self {
            transport: OpenAiCompatible::new(base, token)?.with_inference_headers(headers),
            folder: Arc::from(folder),
            folder_header,
        })
    }

    pub fn with_account(mut self, account: Account) -> Result<Self, OpenAiConfigError> {
        // Paths are appended to this immutable base, and the transport never follows
        // redirects. Validate the outgoing destination before the token can be acquired.
        if account.yandex() {
            agentor_auth::yandex::validate_managed_url(self.transport.base_url().as_str())
                .map_err(|_| OpenAiConfigError::InvalidBaseUrl)?;
        }
        self.transport = self.transport.with_account(account)?;
        Ok(self)
    }

    pub fn with_vision(mut self, vision: Option<bool>) -> Self {
        self.transport = self.transport.with_vision(vision);
        self
    }

    /// Replace the waiting and recovery limits of this connection.
    pub fn with_retry_policy(mut self, policy: crate::RetryPolicy) -> Self {
        self.transport = self.transport.with_retry_policy(policy);
        self
    }

    /// Select the experimental Responses API, where the model URI carries the folder.
    pub fn responses(mut self) -> Self {
        self.transport = self
            .transport
            .responses()
            .with_inference_headers(HeaderMap::new());
        self
    }

    /// AI Studio advertises the Chat Completions efforts in its model catalog.
    /// Effort control on its experimental Responses endpoint is not assumed.
    pub fn accepts_reasoning_effort(responses: bool, _effort: ReasoningEffort) -> bool {
        !responses
    }

    /// Read the Codex-shaped catalog for this connection's folder.
    pub async fn list_models(&self) -> Option<ModelList> {
        let mut headers = HeaderMap::new();
        headers.insert("x-folder-id", self.folder_header.clone());
        let response = self
            .transport
            .get_catalog("models-codex", headers, &[])
            .await?;
        let data = crate::catalog::json(response).await?;
        models(&data, &self.folder)
    }
}

impl ModelProvider for YandexAiStudio {
    fn supports_reasoning_effort(&self, _model: &str, effort: ReasoningEffort) -> bool {
        Self::accepts_reasoning_effort(self.transport.supports_late_system_messages(), effort)
    }

    fn stream(&self, request: ModelRequest, cancellation: CancellationToken) -> ModelStream {
        let model = request.model.trim();
        if model
            .get(..6)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("gpt://"))
            && model[6..].split('/').next() != Some(self.folder.as_ref())
        {
            return Box::pin(futures_util::stream::once(async {
                Err(ModelError::InvalidRequest)
            }));
        }
        if let Err(error) = request.validate_reasoning_effort(self) {
            return Box::pin(futures_util::stream::once(async move { Err(error) }));
        }
        self.transport.stream(request, cancellation)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subscription {
    pub id: String,
    pub cloud_id: String,
    pub folder_id: String,
}

fn endpoint(mut base: Url, segment: &str) -> Option<Url> {
    base.path_segments_mut().ok()?.pop_if_empty().push(segment);
    Some(base)
}

/// Discover subscriptions on the official AI Studio endpoint using an IAM token.
/// The endpoint is flaky upstream, so retry only transient failures.
pub async fn subscriptions(base: &str, token: &str) -> Result<Vec<Subscription>, ModelError> {
    agentor_auth::yandex::validate_managed_url(base).map_err(|_| ModelError::InvalidRequest)?;
    let base = Url::parse(base).map_err(|_| ModelError::InvalidRequest)?;
    let url = endpoint(base, "subscriptions").ok_or(ModelError::InvalidRequest)?;
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| ModelError::Network)?;
    let mut last = ModelError::Network;
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
        }
        let response = match client.get(url.clone()).bearer_auth(token).send().await {
            Ok(response) => response,
            Err(_) => {
                last = ModelError::Network;
                continue;
            }
        };
        if response.status().is_server_error() {
            last = ModelError::HttpStatus(response.status().as_u16());
            continue;
        }
        if !response.status().is_success() {
            return Err(match response.status() {
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ModelError::Authentication,
                StatusCode::TOO_MANY_REQUESTS => ModelError::RateLimited,
                status => ModelError::HttpStatus(status.as_u16()),
            });
        }
        let data = response
            .json::<Value>()
            .await
            .map_err(|_| ModelError::InvalidStream)?;
        let rows = data["subscriptions"]
            .as_array()
            .ok_or(ModelError::InvalidStream)?;
        return Ok(rows
            .iter()
            .filter_map(|row| {
                let field = |name: &str| row[name].as_str().filter(|value| !value.is_empty());
                Some(Subscription {
                    id: field("id")?.to_owned(),
                    cloud_id: field("cloud_id").unwrap_or_default().to_owned(),
                    folder_id: field("folder_id")?.to_owned(),
                })
            })
            .collect());
    }
    Err(last)
}

/// The Codex catalog returns slugs; the API expects full model URIs.
fn models(value: &Value, folder: &str) -> Option<ModelList> {
    let rows = value["models"].as_array()?;
    let mut models = ModelList::new();
    for row in rows {
        if row["visibility"]
            .as_str()
            .is_some_and(|value| value != "list")
            || row["supported_in_api"] == false
        {
            continue;
        }
        let Some(slug) = row["slug"].as_str().filter(|slug| {
            !slug.is_empty()
                && slug.trim() == *slug
                && !slug.chars().any(char::is_control)
                && !slug.contains('/')
        }) else {
            continue;
        };
        let mut metadata = ModelMetadata::parse(row);
        metadata.alias = Some(slug.to_owned());
        metadata.chat.get_or_insert(true);
        metadata.stream.get_or_insert(true);
        metadata.tools.get_or_insert(true);
        models.insert(format!("gpt://{folder}/{slug}/latest"), metadata);
    }
    (!models.is_empty()).then_some(models)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn catalog_constructs_full_model_ids_and_keeps_metadata() {
        let data = json!({"models": [
            {"slug":"deepseek-v4.1-flash","display_name":"DeepSeek V4.1 Flash","context_window":1048576,"input_modalities":["text","image"],"supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}],"visibility":"list","supported_in_api":true},
            {"slug":"hidden","visibility":"hidden"},
            {"slug":"disabled","supported_in_api":false}
        ]});
        let models = models(&data, "b1gfixture").unwrap();
        assert_eq!(models.len(), 1);
        let model = &models["gpt://b1gfixture/deepseek-v4.1-flash/latest"];
        assert_eq!(model.window.map(|n| n.get()), Some(1048576));
        assert_eq!(model.vision, Some(true));
        assert_eq!(
            model.reasoning_efforts.as_deref(),
            Some(&[crate::ReasoningEffort::Low, crate::ReasoningEffort::High][..])
        );
    }

    #[test]
    fn catalog_preserves_explicit_false_and_alias_round_trips() {
        let data = json!({"models": [{
            "slug": "no-tools",
            "api_types": ["responses"],
            "supports_streaming": false,
            "supports_tool_use": false,
            "supports_vision": false,
            "supports_reasoning": false
        }]});
        let model = &models(&data, "b1gfixture").unwrap()["gpt://b1gfixture/no-tools/latest"];
        assert_eq!(model.alias.as_deref(), Some("no-tools"));
        assert_eq!(model.responses, Some(true));
        for flag in [
            model.chat,
            model.stream,
            model.tools,
            model.vision,
            model.reasoning,
        ] {
            assert_eq!(flag, Some(false));
        }
        let mut serialized = serde_json::to_value(model).unwrap();
        assert_eq!(
            &serde_json::from_value::<ModelMetadata>(serialized.clone()).unwrap(),
            model
        );
        serialized.as_object_mut().unwrap().remove("alias");
        assert_eq!(
            serde_json::from_value::<ModelMetadata>(serialized)
                .unwrap()
                .alias,
            None
        );
    }

    #[test]
    fn managed_account_is_only_accepted_at_the_official_https_base() {
        for base in [
            "http://apps.ai.api.cloud.yandex.net/v1",
            "https://apps.ai.api.cloud.yandex.net.example/v1",
            "https://apps.ai.api.cloud.yandex.net:8443/v1",
            "https://apps.ai.api.cloud.yandex.net/another-path",
            "http://127.0.0.1:8123/v1",
        ] {
            let adapter = YandexAiStudio::new(base, None, "b1gfixture").unwrap();
            let account = Account::new("yandex:test", base).unwrap();
            assert!(matches!(
                adapter.with_account(account),
                Err(OpenAiConfigError::InvalidBaseUrl)
            ));
        }
        let base = "https://apps.ai.api.cloud.yandex.net/v1";
        let adapter = YandexAiStudio::new(base, None, "b1gfixture").unwrap();
        let account = Account::new("yandex:test", base).unwrap();
        assert!(adapter.with_account(account).is_ok());
    }

    #[tokio::test]
    async fn subscription_discovery_rejects_non_official_destination() {
        assert_eq!(
            subscriptions("http://127.0.0.1:8123/v1", "mock-iam-token").await,
            Err(ModelError::InvalidRequest)
        );
    }

    #[tokio::test]
    async fn responses_rejects_model_uri_from_another_folder() {
        use futures_util::StreamExt;

        let adapter = YandexAiStudio::new("http://127.0.0.1:8123/v1", None, "b1gfixture")
            .unwrap()
            .responses();
        let request = ModelRequest {
            cache_key: None,
            images: Default::default(),
            model: "gpt://another-folder/model/latest".into(),
            instructions: None,
            messages: Vec::new(),
            tools: Vec::new(),
            generation: Default::default(),
        };
        let mut events = adapter.stream(request, CancellationToken::new());
        assert!(matches!(
            events.next().await,
            Some(Err(ModelError::InvalidRequest))
        ));
        assert!(events.next().await.is_none());
    }

    #[tokio::test]
    async fn list_models_uses_codex_catalog_and_folder_header() {
        use axum::{Router, http::HeaderMap, routing::get};
        use tokio::net::TcpListener;

        let app = Router::new().route(
            "/v1/models-codex",
            get(|headers: HeaderMap| async move {
                assert_eq!(headers["x-folder-id"], "b1gfixture");
                assert_eq!(headers["authorization"], "Bearer token");
                axum::Json(json!({"models": [{
                    "slug": "deepseek-v4.1-flash",
                    "context_window": 1048576,
                    "visibility": "list",
                    "supported_in_api": true
                }]}))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let provider =
            YandexAiStudio::new(&format!("http://{address}/v1"), Some("token"), "b1gfixture")
                .unwrap();
        let models = provider.list_models().await.unwrap();
        assert!(models.contains_key("gpt://b1gfixture/deepseek-v4.1-flash/latest"));
    }

    #[tokio::test]
    async fn chat_completions_sends_openai_project_and_streams_text() {
        use crate::{
            CancellationToken, GenerationOptions, ModelEvent, ModelProvider, ModelRequest,
        };
        use axum::{Json, Router, http::HeaderMap, routing::post};
        use futures_util::StreamExt;
        use tokio::net::TcpListener;

        let app = Router::new().route(
            "/v1/chat/completions",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers["OpenAI-Project"], "b1gfixture");
                assert_eq!(body["reasoning_effort"], "high");
                assert_eq!(headers["authorization"], "Bearer token");
                (
                    [("content-type", "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let provider =
            YandexAiStudio::new(&format!("http://{address}/v1"), Some("token"), "b1gfixture")
                .unwrap();
        let request = ModelRequest {
            cache_key: None,
            images: Default::default(),
            model: "gpt://b1gfixture/deepseek-v4.1-flash/latest".into(),
            instructions: None,
            messages: Vec::new(),
            tools: Vec::new(),
            generation: GenerationOptions {
                reasoning_effort: Some(ReasoningEffort::High),
                ..GenerationOptions::default()
            },
        };
        let events: Vec<_> = provider
            .stream(request, CancellationToken::new())
            .collect()
            .await;
        assert!(
            events
                .iter()
                .any(|event| { matches!(event, Ok(ModelEvent::TextDelta(text)) if text == "ok") })
        );
    }

    #[tokio::test]
    async fn experimental_responses_routes_by_model_uri_without_project_header() {
        use axum::{Json, Router, http::HeaderMap, routing::post};
        use futures_util::StreamExt;
        use tokio::net::TcpListener;

        const MODEL: &str = "gpt://b1gfixture/deepseek-v4.1-flash/latest";
        let app = Router::new().route(
            "/v1/responses",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert!(!headers.contains_key("openai-project"));
                assert_eq!(headers["authorization"], "Bearer token");
                assert_eq!(body["model"], MODEL);
                (
                    [("content-type", "text/event-stream")],
                    concat!(
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"text\":\"ok\"}]}]}}\n\n"
                    ),
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let provider =
            YandexAiStudio::new(&format!("http://{address}/v1"), Some("token"), "b1gfixture")
                .unwrap()
                .responses();
        let request = ModelRequest {
            cache_key: None,
            images: Default::default(),
            model: MODEL.into(),
            instructions: None,
            messages: Vec::new(),
            tools: Vec::new(),
            generation: Default::default(),
        };
        let events: Vec<_> = provider
            .stream(request, CancellationToken::new())
            .collect()
            .await;
        assert!(matches!(
            events.last(),
            Some(Ok(crate::ModelEvent::Completed(_)))
        ));
    }
}
