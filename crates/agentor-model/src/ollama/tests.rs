#![allow(
    clippy::unwrap_used,
    reason = "fixtures assert known data and local HTTP setup"
)]

use std::{
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    http::{HeaderMap, StatusCode, header},
    routing::{get, post},
};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};

use super::*;
use crate::{FinishReason, GenerationOptions, Message, ModelEvent, ToolDefinition, ToolResult};

const PARALLEL: &str = include_str!("fixtures/parallel.ndjson");

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}

fn request() -> ModelRequest {
    ModelRequest {
        continuations: Vec::new(),
        images: Default::default(),
        model: "family/model:small".into(),
        instructions: Some("system".into()),
        messages: vec![Message::User {
            content: "find cities".into(),
        }],
        tools: vec![ToolDefinition {
            name: "lookup".into(),
            description: None,
            parameters: Default::default(),
        }],
        generation: GenerationOptions {
            max_output_tokens: Some(10),
            temperature: Some(0.5),
            ..GenerationOptions::default()
        },
    }
}

#[tokio::test]
async fn effort_uses_native_think_field_and_rejects_gpt_oss_off() {
    let endpoint = serve(Router::new().route(
        "/api/chat",
        post(|Json(body): Json<Value>| async move {
            match body["model"].as_str().unwrap() {
                "family/model:small" => assert!(body.get("think").is_none()),
                "qwen3" => assert_eq!(body["think"], false),
                "gpt-oss:20b" => assert_eq!(body["think"], "high"),
                _ => panic!("unexpected model"),
            }
            "{\"message\":{\"content\":\"ok\"},\"done\":true,\"done_reason\":\"stop\"}\n"
        }),
    ))
    .await;
    let provider = Ollama::new(&endpoint, None).unwrap();
    for (model, effort) in [
        ("family/model:small", None),
        ("qwen3", Some(ReasoningEffort::None)),
        ("gpt-oss:20b", Some(ReasoningEffort::High)),
    ] {
        let mut req = request();
        req.model = model.into();
        req.generation.reasoning_effort = effort;
        let events: Vec<_> = provider
            .stream(req, CancellationToken::new())
            .collect()
            .await;
        assert!(matches!(events.last(), Some(Ok(ModelEvent::Completed(_)))));
    }
    let mut req = request();
    req.model = "gpt-oss:20b".into();
    req.generation.reasoning_effort = Some(ReasoningEffort::None);
    let events: Vec<_> = provider
        .stream(req, CancellationToken::new())
        .collect()
        .await;
    assert!(matches!(
        events.as_slice(),
        [Err(ModelError::ReasoningEffortUnsupported(
            ReasoningEffort::None
        ))]
    ));
}

#[tokio::test]
async fn thinking_chunks_are_published_for_display_and_not_replayed() {
    let endpoint = serve(Router::new().route(
        "/api/chat",
        post(|| async move {
            concat!(
                "{\"message\":{\"role\":\"assistant\",\"thinking\":\"Consider \"},\"done\":false}\n",
                "{\"message\":{\"role\":\"assistant\",\"thinking\":\"Paris\",\"content\":\"Paris\"},\"done\":false}\n",
                "{\"done\":true,\"done_reason\":\"stop\"}\n",
            )
        }),
    ))
    .await;
    let client = Ollama::new(&endpoint, None).unwrap();
    let events: Vec<_> = client
        .stream(request(), CancellationToken::new())
        .collect()
        .await;
    assert_eq!(events.len(), 4);
    assert!(matches!(&events[0], Ok(ModelEvent::ReasoningDelta(text)) if text == "Consider "));
    assert!(matches!(&events[1], Ok(ModelEvent::ReasoningDelta(text)) if text == "Paris"));
    assert!(matches!(&events[2], Ok(ModelEvent::TextDelta(text)) if text == "Paris"));
    let Some(Ok(ModelEvent::Completed(reply))) = events.last() else {
        panic!("no completion")
    };
    assert_eq!(reply.message.content.as_deref(), Some("Paris"));
    assert!(
        !serde_json::to_string(&Message::Assistant(reply.message.clone()))
            .unwrap()
            .contains("Consider")
    );
}

#[tokio::test]
async fn split_ndjson_and_replay_parallel_results_from_serialized_history() {
    let endpoint = serve(Router::new().route("/prefix/api/chat", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
        assert_eq!(headers[header::AUTHORIZATION], "Bearer fake-key");
        assert_eq!(body["stream"], true);
        assert_eq!(body["truncate"], false);
        assert_eq!(body["shift"], false);
        assert_eq!(body["options"], json!({"num_ctx":4096,"num_predict":10,"temperature":0.5}));
        assert_eq!(body["tools"][0], json!({"type":"function","function":{"name":"lookup","parameters":{}}}));
        assert_eq!(body["messages"][0], json!({"role":"system","content":"system"}));
        if body["messages"].as_array().unwrap().len() == 2 {
            // Deliberately split the first multibyte UTF-8 character, mix CRLF and LF,
            // and omit the final newline.
            let line = PARALLEL.trim_end().replacen('\n', "\r\n\r\n", 1);
            let split = line.find('П').unwrap() + 1;
            let bytes = line.into_bytes();
            Body::from_stream(stream::iter([Ok::<_, Infallible>(Bytes::copy_from_slice(&bytes[..split])), Ok(Bytes::copy_from_slice(&bytes[split..]))]))
        } else {
            let msgs = body["messages"].as_array().unwrap();
            assert_eq!(msgs[2]["content"], "Привет !");
            let calls = msgs[2]["tool_calls"].as_array().unwrap();
            assert_eq!(calls[0], json!({"id":"call_native","function":{"index":0,"name":"lookup","arguments":{"city":"Paris"}}}));
            assert_eq!(calls[1]["function"]["index"], 1);
            assert_ne!(calls[0]["id"], calls[1]["id"]);
            // Correlation is by ID, not by name or list position.
            assert_eq!(msgs[3], json!({"role":"tool","tool_name":"lookup","tool_call_id":calls[1]["id"],"content":"second"}));
            assert_eq!(msgs[4], json!({"role":"tool","tool_name":"lookup","tool_call_id":"call_native","content":"first"}));
            Body::from("{\"done\":true,\"done_reason\":\"stop\",\"eval_count\":0}\n")
        }
    }))).await;
    let base = format!("{endpoint}/prefix/");
    let client = Ollama::new(&base, Some("fake-key"))
        .unwrap()
        .with_context_window(NonZeroU32::new(4096));
    let mut conversation = request();
    let mut events = client.stream(conversation.clone(), CancellationToken::new());
    // `thinking` is published for display before the text of the same record.
    assert!(
        matches!(events.next().await, Some(Ok(ModelEvent::ReasoningDelta(s))) if s == "not assistant text")
    );
    assert!(matches!(events.next().await, Some(Ok(ModelEvent::TextDelta(s))) if s == "Привет "));
    assert!(matches!(events.next().await, Some(Ok(ModelEvent::ToolCallDelta(d))) if d.index == 0));
    assert!(matches!(events.next().await, Some(Ok(ModelEvent::TextDelta(s))) if s == "!"));
    assert!(matches!(events.next().await, Some(Ok(ModelEvent::ToolCallDelta(d))) if d.index == 1));
    let Some(Ok(ModelEvent::Completed(reply))) = events.next().await else {
        panic!("no completion")
    };
    assert_eq!(reply.finish_reason, FinishReason::ToolCalls);
    let usage = reply.usage.unwrap();
    assert_eq!(usage.total_tokens, Some(133));
    assert_eq!(usage.cached_input_tokens, Some(0));
    assert_eq!(usage.cost_microusd, None);
    assert!(events.next().await.is_none());
    for (call, content) in reply
        .message
        .tool_calls
        .iter()
        .rev()
        .zip(["second", "first"])
    {
        conversation.messages.push(Message::Tool(ToolResult {
            tool_call_id: call.id.clone(),
            content: content.into(),
            images: vec![],
        }));
    }
    conversation
        .messages
        .insert(1, Message::Assistant(reply.message));
    let conversation =
        serde_json::from_str(&serde_json::to_string(&conversation).unwrap()).unwrap();
    let client = Ollama::new(&base, Some("fake-key"))
        .unwrap()
        .with_context_window(NonZeroU32::new(4096));
    let mut events = client.stream(conversation, CancellationToken::new());
    let Some(Ok(ModelEvent::Completed(reply))) = events.next().await else {
        panic!("no replay completion")
    };
    assert_eq!(reply.finish_reason, FinishReason::Stop);
    assert_eq!(reply.usage.unwrap().total_tokens, None);
    assert_eq!(reply.usage.unwrap().output_tokens, Some(0));
}

#[tokio::test]
async fn invalid_interrupted_and_unsafe_terminal_frames_do_not_authorize_calls() {
    let call = PARALLEL.lines().nth(1).unwrap();
    let cases = [
        (format!("{call}\n"), Some(ModelError::Interrupted)),
        (
            format!("{call}\n{{\"error\":\"private error\"}}\n"),
            Some(ModelError::Provider),
        ),
        (
            format!("{call}\n{{\"done\":true,\"done_reason\":\"length\"}}\n"),
            None,
        ),
        (
            format!("{call}\n{{\"done\":true,\"done_reason\":\"load\"}}\n"),
            Some(ModelError::InvalidStream),
        ),
        (
            format!("{call}\n{call}\n{{\"done\":true,\"done_reason\":\"stop\"}}"),
            Some(ModelError::InvalidStream),
        ),
        (
            call.replace("{\"city\":\"Paris\"}", "\"not an object\""),
            Some(ModelError::InvalidStream),
        ),
        (
            call.replace("lookup", "not_offered"),
            Some(ModelError::InvalidStream),
        ),
        (
            "x".repeat(4 * 1024 * 1024 + 1),
            Some(ModelError::InvalidStream),
        ),
    ];
    for (body, expected) in cases {
        let endpoint = serve(Router::new().route(
            "/api/chat",
            post(move || {
                let body = body.clone();
                async move { body }
            }),
        ))
        .await;
        let client = Ollama::new(&endpoint, None).unwrap();
        let events = client
            .stream(request(), CancellationToken::new())
            .collect::<Vec<_>>()
            .await;
        match (events.last(), expected) {
            (Some(Err(actual)), Some(expected)) => assert_eq!(*actual, expected),
            (Some(Ok(ModelEvent::Completed(reply))), None) => {
                assert_eq!(reply.finish_reason, FinishReason::Length);
                assert!(reply.message.tool_calls.is_empty());
            }
            _ => panic!("unexpected terminal event"),
        }
        assert!(
            !events[..events.len() - 1]
                .iter()
                .any(|e| matches!(e, Ok(ModelEvent::Completed(_))))
        );
    }
}

#[tokio::test]
async fn cancellation_while_waiting_for_terminal_frame_closes_response() {
    let (dropped, done) = tokio::sync::oneshot::channel::<()>();
    let dropped = Arc::new(std::sync::Mutex::new(Some(dropped)));
    let endpoint = serve(Router::new().route("/api/chat", post(move || {
        let dropped = dropped.lock().unwrap().take().unwrap();
        async move {
            let chunks = async_stream::stream! {
                let _drop_on_disconnect = dropped;
                yield Ok::<_, Infallible>(Bytes::copy_from_slice(format!("{}\n", PARALLEL.lines().nth(1).unwrap()).as_bytes()));
                std::future::pending::<()>().await;
            };
            Body::from_stream(chunks)
        }
    }))).await;
    let client = Ollama::new(&endpoint, None).unwrap();
    let token = CancellationToken::new();
    let mut events = client.stream(request(), token.clone());
    assert!(matches!(
        events.next().await,
        Some(Ok(ModelEvent::ToolCallDelta(_)))
    ));
    token.cancel();
    assert!(matches!(
        events.next().await,
        Some(Err(ModelError::Cancelled))
    ));
    assert!(events.next().await.is_none());
    tokio::time::timeout(Duration::from_secs(2), done)
        .await
        .unwrap()
        .unwrap_err();
}

#[tokio::test]
async fn typed_http_errors_do_not_retain_provider_body() {
    let overflow: Value =
        serde_json::from_str(include_str!("fixtures/context-overflow.json")).unwrap();
    for (status, body, expected) in [
        (
            StatusCode::BAD_REQUEST,
            overflow["error"].as_str().unwrap().to_owned(),
            ModelError::ContextWindow(NonZeroU32::new(2048).unwrap()),
        ),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "the input length exceeds the context length".to_owned(),
            ModelError::ContextLengthExceeded,
        ),
        (
            StatusCode::BAD_REQUEST,
            "model does not support vision".to_owned(),
            ModelError::VisionUnsupported,
        ),
        (
            StatusCode::UNAUTHORIZED,
            "secret provider body".to_owned(),
            ModelError::Authentication,
        ),
        (
            StatusCode::TOO_MANY_REQUESTS,
            "secret provider body".to_owned(),
            ModelError::RateLimited,
        ),
        (
            StatusCode::NOT_FOUND,
            "secret provider body".to_owned(),
            ModelError::HttpStatus(404),
        ),
    ] {
        let endpoint = serve(Router::new().route(
            "/api/chat",
            post(move || {
                let body = body.clone();
                async move { (status, Json(json!({"error":body}))) }
            }),
        ))
        .await;
        let client = Ollama::new(&endpoint, None).unwrap();
        let events = client
            .stream(request(), CancellationToken::new())
            .collect::<Vec<_>>()
            .await;
        assert!(matches!(events.as_slice(), [Err(error)] if *error == expected));
    }
}

#[tokio::test]
async fn catalog_uses_local_tags_and_bounds_optional_show() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let endpoint = serve(Router::new().route("/api/tags", get(|headers: HeaderMap| async move {
        assert!(!headers.contains_key(header::AUTHORIZATION));
        let mut tags = vec![json!({"name":"a-model","capabilities":["completion","tools"],"details":{"context_length":65536}}), json!({"model":"bad\nname"})];
        tags.extend((0..40).map(|n| json!({"model":format!("tag{n}")})));
        Json(json!({"models":tags}))
    })).route("/api/show", post(move |Json(body): Json<Value>| { let observed = observed.clone(); async move {
        observed.fetch_add(1, Ordering::Relaxed);
        assert_eq!(body["model"], body["name"]);
        if body["model"] == "a-model" {
            (StatusCode::OK, Json(json!({"capabilities":["completion","tools","vision","thinking"],"serving_context_length":4096,"model_info":{"general.architecture":"qwen","qwen.context_length":32768,"vision.context_length":8}})))
        } else { (StatusCode::NOT_FOUND, Json(json!({"error":"not found"}))) }
    }}))).await;
    let models = Ollama::new(&endpoint, None)
        .unwrap()
        .list_models()
        .await
        .unwrap();
    assert_eq!(attempts.load(Ordering::Relaxed), 32);
    assert_eq!(models.len(), 41);
    let model = &models["a-model"];
    assert_eq!(model.window, NonZeroU32::new(4096));
    assert_eq!(model.max_window, NonZeroU32::new(32768));
    assert_eq!(model.vision, Some(true));
    assert_eq!(model.tools, Some(true));
    assert_eq!(model.reasoning, Some(true));
    assert_eq!(models["tag39"].window, None);
}

#[tokio::test]
async fn media_is_transferred_as_native_base64_and_rejects_remote_urls() {
    let endpoint = serve(Router::new().route(
        "/api/chat",
        post(|Json(body): Json<Value>| async move {
            assert_eq!(
                body["messages"][1],
                json!({"role":"user","content":"image?","images":["AQ=="]})
            );
            "{\"done\":true,\"done_reason\":\"stop\"}\n"
        }),
    ))
    .await;
    let client = Ollama::new(&endpoint, None).unwrap();
    let mut request = request();
    request.messages[0] = Message::UserMedia {
        content: "image?".into(),
        images: vec![],
    };
    request
        .images
        .insert(0, vec!["data:image/png;base64,AQ==".into()]);
    let output = client
        .stream(request.clone(), CancellationToken::new())
        .collect::<Vec<_>>()
        .await;
    assert!(matches!(output.as_slice(), [Ok(ModelEvent::Completed(_))]));
    let output = client
        .clone()
        .with_vision(Some(false))
        .stream(request.clone(), CancellationToken::new())
        .collect::<Vec<_>>()
        .await;
    assert!(matches!(
        output.as_slice(),
        [Err(ModelError::VisionUnsupported)]
    ));
    request
        .images
        .insert(0, vec!["https://example.test/image.png".into()]);
    let output = client
        .stream(request, CancellationToken::new())
        .collect::<Vec<_>>()
        .await;
    assert!(matches!(output.as_slice(), [Err(ModelError::MissingImage)]));
}

#[test]
fn disallows_ambiguous_root_and_malformed_credentials() {
    for url in [
        "file:///local",
        "https://user@example.com",
        "http://localhost?x=y",
        "http://localhost/#f",
    ] {
        assert!(matches!(
            Ollama::new(url, None),
            Err(OpenAiConfigError::InvalidBaseUrl)
        ));
    }
    assert!(matches!(
        Ollama::new("http://localhost", Some("bad\nkey")),
        Err(OpenAiConfigError::InvalidApiKey)
    ));
}
