use std::{
    convert::Infallible,
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Json, Router,
    body::Body,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};

use super::{LlamaCpp, catalog};
use crate::tests::RETRY_SECOND;
use crate::{
    CancellationToken, FinishReason, GenerationOptions, Message, ModelError, ModelEvent,
    ModelProvider, ModelRequest, ToolResult,
};

/// A provider whose retry policy runs on the short test second, so its waits
/// pass in real time against the loopback server.
fn short_second(root: &str) -> LlamaCpp {
    LlamaCpp(
        crate::OpenAiCompatible::llama_cpp(root, None)
            .unwrap()
            .with_retry_second(RETRY_SECOND),
    )
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}/proxy/")
}

fn request() -> ModelRequest {
    ModelRequest {
        cache_key: None,
        model: "local".into(),
        instructions: Some("Use lookup if necessary.".into()),
        messages: vec![Message::User {
            content: "fixture".into(),
        }],
        tools: vec![
            serde_json::from_value(json!({"name":"lookup","parameters":{"type":"object"}}))
                .unwrap(),
        ],
        images: Default::default(),
        generation: GenerationOptions {
            max_output_tokens: Some(64),
            ..GenerationOptions::default()
        },
    }
}

fn sse(body: impl Into<Body>) -> Response {
    ([(header::CONTENT_TYPE, "text/event-stream")], body.into()).into_response()
}

const TOOL_START: &str = concat!(
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":null}}],\"prompt_progress\":{\"total\":42,\"processed\":5}}\n\n",
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_A\",\"type\":\"function\",\"function\":{\"name\":\"lookup\"}}]}}]}\n\n",
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"city\\\":\"}}]}}]}\n\n",
);
const TOOL_END: &str = concat!(
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"Bern\\\"}\"}}]}}]}\n\n",
    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":42,\"completion_tokens\":7,\"total_tokens\":49,\"prompt_tokens_details\":{\"cached_tokens\":0}}}\n\n",
);
const TEXT: &str = concat!(
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"sunny\"}}]}\n\n",
    "data: {\"choices\":[{\"index\":0,\"finish_reason\":\"stop\",\"delta\":{}}]}\n\n",
    "data: [DONE]\n\n",
);

#[tokio::test]
async fn chat_uses_server_root_limit_usage_and_persistable_tool_history() {
    let root = serve(Router::new().route(
        "/proxy/v1/chat/completions",
        post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers[header::AUTHORIZATION], "Bearer local-secret");
            assert_eq!(body["model"], "local");
            assert_eq!(body["stream"], true);
            assert_eq!(body["max_tokens"], 64);
            assert_eq!(body["return_progress"], true);
            assert!(body.get("max_completion_tokens").is_none());
            assert_eq!(body["stream_options"]["include_usage"], true);
            assert_eq!(body["tools"][0]["function"]["name"], "lookup");
            if body["messages"].as_array().unwrap().len() == 2 {
                return sse(format!("{TOOL_START}{TOOL_END}data: [DONE]\n\n"));
            }
            let call = &body["messages"][2]["tool_calls"][0];
            assert_eq!(call["id"], "call_A");
            assert_eq!(call["type"], "function");
            assert_eq!(call["function"]["arguments"], r#"{"city":"Bern"}"#);
            assert_eq!(
                body["messages"][3],
                json!({"role":"tool","tool_call_id":"call_A","content":"sunny"})
            );
            sse(TEXT)
        }),
    ))
    .await;
    let provider = LlamaCpp::new(&root, Some("local-secret")).unwrap();
    let mut request = request();
    let events: Vec<_> = provider
        .stream(request.clone(), CancellationToken::new())
        .collect()
        .await;
    assert_eq!(events.len(), 4);
    assert!(
        events[..3]
            .iter()
            .all(|event| matches!(event, Ok(ModelEvent::ToolCallDelta(_))))
    );
    let Some(Ok(ModelEvent::Completed(response))) = events.into_iter().last() else {
        panic!("expected completion");
    };
    assert_eq!(response.finish_reason, FinishReason::ToolCalls);
    assert_eq!(response.message.tool_calls[0].arguments["city"], "Bern");
    let usage = response.usage.unwrap();
    assert_eq!(
        (
            usage.input_tokens,
            usage.output_tokens,
            usage.total_tokens,
            usage.cached_input_tokens
        ),
        (Some(42), Some(7), Some(49), Some(0))
    );
    assert_eq!(usage.cost_microusd, None);
    request.messages.push(Message::Assistant(response.message));
    request.messages.push(Message::Tool(ToolResult {
        images: vec![],
        tool_call_id: "call_A".into(),
        content: "sunny".into(),
    }));
    let restored = serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
    let events: Vec<_> = provider
        .stream(restored, CancellationToken::new())
        .collect()
        .await;
    assert!(
        matches!(events.as_slice(), [Ok(ModelEvent::TextDelta(text)), Ok(ModelEvent::Completed(response))] if text == "sunny" && response.message.content.as_deref() == Some("sunny"))
    );
}

#[tokio::test]
async fn missing_done_never_authorizes_tools() {
    let root = serve(Router::new().route(
        "/proxy/v1/chat/completions",
        post(|| async { sse(format!("{TOOL_START}{TOOL_END}")) }),
    ))
    .await;
    let provider = LlamaCpp::new(&root, None).unwrap();
    let events: Vec<_> = provider
        .stream(request(), CancellationToken::new())
        .collect()
        .await;
    assert!(matches!(events.last(), Some(Err(ModelError::Interrupted))));
    assert!(
        events[..events.len() - 1]
            .iter()
            .all(|e| matches!(e, Ok(ModelEvent::ToolCallDelta(_))))
    );
}

#[tokio::test]
async fn length_finish_discards_even_complete_looking_calls() {
    let root = serve(Router::new().route(
        "/proxy/v1/chat/completions",
        post(|| async {
            sse(format!(
                "{TOOL_START}{}data: [DONE]\n\n",
                TOOL_END.replace(
                    r#""finish_reason":"tool_calls""#,
                    r#""finish_reason":"length""#
                )
            ))
        }),
    ))
    .await;
    let provider = LlamaCpp::new(&root, None).unwrap();
    let events: Vec<_> = provider
        .stream(request(), CancellationToken::new())
        .collect()
        .await;
    assert!(
        matches!(events.last(), Some(Ok(ModelEvent::Completed(response))) if response.finish_reason == FinishReason::Length && response.message.tool_calls.is_empty())
    );
}

#[tokio::test]
async fn startup_retry_is_bounded_and_cancellable() {
    let root = serve(Router::new().route("/proxy/v1/chat/completions", post(|| async {
        (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "600")], Json(json!({"error":{"type":"unavailable_error","code":503,"message":"Loading model"}})))
    }))).await;
    let provider = short_second(&root);
    let events: Vec<_> = provider
        .stream(request(), CancellationToken::new())
        .collect()
        .await;
    let retries = events.iter().filter(|event| matches!(event, Ok(ModelEvent::Retrying { error: ModelError::HttpStatus(503), delay }) if *delay == RETRY_SECOND * 30)).count();
    assert_eq!(retries, 3);
    assert!(matches!(
        events.last(),
        Some(Err(ModelError::HttpStatus(503)))
    ));
    let token = CancellationToken::new();
    let mut events = provider.stream(request(), token.clone());
    assert!(matches!(
        events.next().await,
        Some(Ok(ModelEvent::Retrying { .. }))
    ));
    token.cancel();
    assert!(matches!(
        events.next().await,
        Some(Err(ModelError::Cancelled))
    ));
    assert!(events.next().await.is_none());
}

#[tokio::test]
async fn idle_retries_only_before_publication_and_drops_http_stream() {
    let count = Arc::new(AtomicUsize::new(0));
    let root = serve(Router::new().route(
        "/proxy/v1/chat/completions",
        post({
            let count = count.clone();
            move || {
                let n = count.fetch_add(1, Ordering::Relaxed);
                async move {
                    let data = if n == 0 { "" } else { TOOL_START };
                    let body = stream::once(async move { Ok::<_, Infallible>(data) })
                        .chain(stream::pending());
                    sse(Body::from_stream(body))
                }
            }
        }),
    ))
    .await;
    let provider = short_second(&root);
    let events: Vec<_> = provider
        .stream(request(), CancellationToken::new())
        .collect()
        .await;
    assert!(events.iter().any(|event| matches!(
        event,
        Ok(ModelEvent::Retrying {
            error: ModelError::Stalled,
            ..
        })
    )));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Ok(ModelEvent::ToolCallDelta(_))))
    );
    assert!(matches!(events.last(), Some(Err(ModelError::Stalled))));
    assert_eq!(count.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn normalizes_context_errors_and_rejects_auth_even_after_success() {
    let root = serve(Router::new().route("/proxy/v1/chat/completions", post(|Json(body): Json<Value>| async move {
        let overflow = json!({"error":{"type":"exceed_context_size_error","code":400,"message":"request exceeds the available context size","n_ctx":4096}});
        match body["model"].as_str().unwrap() {
            "ok" => sse(TEXT),
            "auth" => StatusCode::UNAUTHORIZED.into_response(),
            "http_context" => (StatusCode::BAD_REQUEST, Json(overflow)).into_response(),
            _ => sse(format!("data: {overflow}\n\n")),
        }
    }))).await;
    let provider = LlamaCpp::new(&root, None).unwrap();
    for (model, expected) in [
        ("ok", None),
        ("auth", Some(ModelError::Authentication)),
        (
            "http_context",
            Some(ModelError::ContextWindow(NonZeroU32::new(4096).unwrap())),
        ),
        (
            "stream_context",
            Some(ModelError::ContextWindow(NonZeroU32::new(4096).unwrap())),
        ),
    ] {
        let mut request = request();
        request.model = model.into();
        let events: Vec<_> = provider
            .stream(request, CancellationToken::new())
            .collect()
            .await;
        match expected {
            Some(expected) => {
                assert!(matches!(events.as_slice(), [Err(actual)] if *actual == expected))
            }
            None => assert!(matches!(events.last(), Some(Ok(ModelEvent::Completed(_))))),
        }
    }
}

#[tokio::test]
async fn discovery_uses_only_local_catalog_and_exact_props_identity() {
    let root = serve(Router::new()
        .route("/proxy/v1/models", get(|headers: HeaderMap| async move {
            assert_eq!(headers[header::AUTHORIZATION], "Bearer local-secret");
            // A cloud enrichment marker must have no effect on a local list.
            ([("x-opencodex-served-by", "proxy")], Json(json!({"models":[{"id":"shim"}],"data":[
                {"id":"local","meta":{"n_ctx_train":32768}},
                {"id":"org/sibling","meta":{"n_ctx":8192},"architecture":{"input_modalities":["text","image"],"output_modalities":["text"]}},
            ]})))
        }))
        .route("/proxy/props", get(|headers: HeaderMap, uri: axum::http::Uri| async move {
            assert!(uri.query().is_none());
            assert_eq!(headers[header::AUTHORIZATION], "Bearer local-secret");
            Json(json!({"model_alias":"local","default_generation_settings":{"n_ctx":4096,"params":{"max_tokens":35}},"modalities":{"vision":false},"chat_template_caps":{"supports_tool_calls":true,"supports_tools":true}}))
        }))
    ).await;
    let provider = LlamaCpp::new(&root, Some("local-secret")).unwrap();
    let mut models = provider.list_models().await.unwrap();
    assert_eq!(models.len(), 2);
    let local = &models["local"];
    assert_eq!(local.window.map(NonZeroU32::get), Some(4096));
    assert_eq!(local.max_window, None);
    assert_eq!(local.output, None);
    assert_eq!(local.vision, Some(false));
    assert_eq!(local.tools, Some(true));
    let sibling = &models["org/sibling"];
    assert_eq!(sibling.window.map(NonZeroU32::get), Some(8192));
    assert_eq!(sibling.vision, Some(true));
    assert_eq!(sibling.tools, None);
    let before = models.clone();
    catalog::apply_props(
        &mut models,
        &json!({"role":"router","model_alias":"org/sibling","chat_template_caps":{"supports_tool_calls":true,"supports_tools":true}}),
    );
    catalog::apply_props(
        &mut models,
        &json!({"model_alias":"nonmatching","modalities":{"vision":true}}),
    );
    assert_eq!(models, before);
}

#[test]
fn invalid_config_and_malformed_catalog_are_not_accepted() {
    assert!(LlamaCpp::new("http://user:pass@localhost:8080/", None).is_err());
    assert!(LlamaCpp::new("http://localhost:8080/prefix?key=1", None).is_err());
    assert!(LlamaCpp::new("http://localhost:8080/", Some("two words")).is_err());
    assert!(catalog::parse_models(&json!({"models":[]})).is_none());
    assert!(catalog::parse_models(&json!({"data":[{}, {"id":"bad/"}]})).is_none());
    assert!(
        catalog::parse_models(&json!({"data":[]}))
            .unwrap()
            .is_empty()
    );
}
