//! Yandex AI Studio subscription helpers: catalog shape and folder discovery.
use crate::{ModelError, ModelList, catalog::ModelMetadata};
use reqwest::{Client, StatusCode, Url};
use serde_json::Value;
use std::time::Duration;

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

/// The endpoint is flaky upstream, so retry only transient failures.
pub async fn subscriptions(base: &str, token: &str) -> Result<Vec<Subscription>, ModelError> {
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
pub(crate) fn models(value: &Value, folder: &str) -> Option<ModelList> {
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
        metadata.chat = Some(true);
        metadata.stream = Some(true);
        metadata.tools = Some(true);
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
        assert_eq!(model.efforts, ["low", "high"]);
    }

    #[tokio::test]
    async fn list_models_uses_codex_catalog_and_folder_header() {
        use axum::{Router, http::HeaderMap, routing::get};
        use tokio::net::TcpListener;

        let app = Router::new().route(
            "/v1/models-codex",
            get(|headers: HeaderMap| async move {
                assert_eq!(headers["x-folder-id"], "b1gfixture");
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

        let provider = crate::OpenAiCompatible::new(&format!("http://{address}/v1"), Some("token"))
            .unwrap()
            .with_yandex("b1gfixture")
            .unwrap();
        let models = provider.list_models().await.unwrap();
        assert!(models.contains_key("gpt://b1gfixture/deepseek-v4.1-flash/latest"));
    }

    #[tokio::test]
    async fn chat_completions_sends_openai_project_and_streams_text() {
        use crate::{
            CancellationToken, GenerationOptions, ModelEvent, ModelProvider, ModelRequest,
        };
        use axum::{Router, http::HeaderMap, routing::post};
        use futures_util::StreamExt;
        use tokio::net::TcpListener;

        let app = Router::new().route(
            "/v1/chat/completions",
            post(|headers: HeaderMap| async move {
                assert_eq!(headers["OpenAI-Project"], "b1gfixture");
                (
                    [("content-type", "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let provider = crate::OpenAiCompatible::new(&format!("http://{address}/v1"), Some("token"))
            .unwrap()
            .with_yandex("b1gfixture")
            .unwrap();
        let request = ModelRequest {
            images: Default::default(),
            model: "gpt://b1gfixture/deepseek-v4.1-flash/latest".into(),
            instructions: None,
            messages: Vec::new(),
            tools: Vec::new(),
            generation: GenerationOptions::default(),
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
}
