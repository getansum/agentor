use std::convert::Infallible;
use std::time::Duration;

use axum::{
    Json, Router,
    body::{Body, Bytes},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use futures_util::stream;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::{
    CancellationToken, FinishReason, GenerationOptions, Message, ModelError, ModelEvent,
    ModelProvider, ModelRequest, ModelResponse, OpenAiCompatible, ReasoningEffort, StreamExt,
    TokenUsage, ToolDefinition, ToolResult,
};

const KEY: &str = "fixture-private-key";

#[tokio::test]
async fn opencodex_windows_do_not_change_availability_or_output() {
    let url = serve(Router::new().route("/v1/models", axum::routing::get(|uri:axum::http::Uri,headers:HeaderMap|async move {
        assert_eq!(headers[header::AUTHORIZATION],format!("Bearer {KEY}"));
        let body = if let Some(query)=uri.query(){
            assert!(query.starts_with("client_version="));
            json!({"models":[{"slug":"sol","context_window":500000,"max_context_window":872000,"supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}]},{"slug":"hidden","context_window":10}]})
        }else{
            json!({"data":[
                {"id":"sol","owned_by":"openai","context_window":872000,"max_output_tokens":128000},
                {"id":"sol--fast","owned_by":"openai","context_window":872000},
                {"id":"astra","owned_by":"openai","context_window":872000,"pricing":{"overrides":[{"min_prompt_tokens":272000}]}},
                {"id":"vendor/model","context_window":1000000,"pricing":{"overrides":[{"min_prompt_tokens":42000}]}}
            ]})
        };
        ([("x-opencodex-served-by","fixture")], Json(body))
    }))).await;
    let models = OpenAiCompatible::new(&url, Some(KEY))
        .unwrap()
        .list_models()
        .await
        .unwrap();
    assert_eq!(models.len(), 4);
    assert_eq!(models["sol"].output.unwrap().get(), 128000);
    for id in ["sol", "sol--fast"] {
        assert_eq!(models[id].window.unwrap().get(), 500000);
        assert_eq!(models[id].max_window.unwrap().get(), 872000);
        assert_eq!(
            models[id].reasoning_efforts.as_deref(),
            Some(&[ReasoningEffort::Low, ReasoningEffort::High][..])
        );
    }
    assert_eq!(models["astra"].window.unwrap().get(), 272000);
    assert_eq!(models["vendor/model"].window.unwrap().get(), 1000000);
}

#[tokio::test]
async fn models_use_connection_auth_and_keep_partial_metadata() {
    let url=serve(Router::new().route("/v1/models",axum::routing::get(|headers:HeaderMap|async move{
        assert_eq!(headers[header::AUTHORIZATION],format!("Bearer {KEY}"));
        Json(json!({"data":[{"id":"vendor/org/model","context_window":0,"context_length":872000,"capabilities":{"max_output_tokens":128000,"supports_tool_use":true,"input_modalities":["text","image"]},"reasoning_efforts":[{"value":"high"}]},{"id":"minimal"},{"id":"bad\nname"}]}))
    }))).await;
    let models = OpenAiCompatible::new(&url, Some(KEY))
        .unwrap()
        .list_models()
        .await
        .unwrap();
    assert_eq!(models.len(), 2);
    let m = &models["vendor/org/model"];
    assert_eq!(m.window.unwrap().get(), 872000);
    assert_eq!(m.output.unwrap().get(), 128000);
    assert_eq!(
        (m.tools, m.vision, m.stream),
        (Some(true), Some(true), None)
    );
    assert_eq!(
        m.reasoning_efforts.as_deref(),
        Some(&[ReasoningEffort::High][..])
    );
    assert_eq!(models["minimal"], crate::ModelMetadata::default());
}

/// A rejected output cap names the accepted one in several dialects. A message
/// about anything else is not read for numbers.
#[tokio::test]
async fn extracts_the_output_limit_a_provider_names() {
    for (message, limit) in [
        (
            "max_tokens is too large: 100000. This model supports at most 16384 completion tokens, whereas you provided 100000.",
            Some(16384),
        ),
        (
            "Invalid max_tokens value, the valid range of max_tokens is [1, 8192]",
            Some(8192),
        ),
        (
            "max_tokens: 100000 > 64000, which is the maximum allowed number of output tokens for this model",
            Some(64000),
        ),
        ("temperature must be <= 2", None),
    ] {
        let url = serve(Router::new().route(
            "/v1/chat/completions",
            post(move || async move {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"type":"invalid_request_error","message":message}})),
                )
            }),
        ))
        .await;
        let client = OpenAiCompatible::new(&url, None).unwrap();
        match (collect(&client, request()).await.as_slice(), limit) {
            ([Err(ModelError::OutputLimit(found))], Some(limit)) => assert_eq!(found.get(), limit),
            ([Err(ModelError::InvalidRequest)], None) => {}
            (other, _) => panic!("{message}: {}", other.len()),
        }
    }
}

/// HTTP 403 of a valid key: moderation and a spending limit are not a bad credential.
#[tokio::test]
async fn forbidden_distinguishes_policy_and_budget_from_authentication() {
    for (body, expected) in [
        (
            json!({"error":{"code":403,"message":"Input flagged","metadata":{"reasons":["violence"],"flagged_input":"..."}}}),
            "blocked",
        ),
        (
            json!({"error":{"code":403,"message":"Key limit exceeded","metadata":{"limit_usd":5,"limit_source":"key"}}}),
            "quota",
        ),
        (json!({"error":{"code":403,"message":"Forbidden"}}), "auth"),
    ] {
        let url = serve(Router::new().route(
            "/v1/chat/completions",
            post(move || async move { (StatusCode::FORBIDDEN, Json(body)) }),
        ))
        .await;
        let client = OpenAiCompatible::new(&url, None).unwrap();
        let found = match collect(&client, request()).await.as_slice() {
            [Err(ModelError::Blocked)] => "blocked",
            [Err(ModelError::QuotaExceeded)] => "quota",
            [Err(ModelError::Authentication)] => "auth",
            _ => "other",
        };
        assert_eq!(found, expected);
    }
}

#[tokio::test]
async fn extracts_the_window_not_requested_tokens() {
    let url=serve(Router::new().route("/v1/chat/completions",post(||async {
        (StatusCode::BAD_REQUEST,Json(json!({"error":{"code":"context_length_exceeded","message":"This model's maximum context length is 32,768 tokens. You requested 40123 tokens."}})))
    }))).await;
    let client = OpenAiCompatible::new(&url, None).unwrap();
    assert!(
        matches!(collect(&client,request()).await.as_slice(),[Err(ModelError::ContextWindow(n))] if n.get()==32768)
    );
}

#[tokio::test]
async fn idle_reconnect_ignores_heartbeats_and_reconciles_visible_output() {
    use std::sync::{Arc, Mutex};
    for (prefix, replacement) in [("", "ok"), ("Пр", "Привет"), ("Пр", "Другой ответ")]
    {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let ready = Arc::new(tokio::sync::Notify::new());
        let signal = ready.clone();
        let url = serve(Router::new().route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
            let first = {
                let mut log = seen.lock().unwrap();
                log.push(body);
                log.len() == 1
            };
            let signal = signal.clone();
            async move {
                if first {
                    let start = json!({"choices":[{"index":0,"delta":{"role":"assistant","content":prefix}}]});
                    let body = async_stream::stream! {
                        yield Ok::<_, Infallible>(Bytes::from(format!("data: {start}\n\n")));
                        signal.notify_one();
                        loop {
                            tokio::time::sleep(Duration::from_secs(10)).await;
                            yield Ok(Bytes::from_static(b": heartbeat\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{}}]}\n\n"));
                        }
                    };
                    sse(Body::from_stream(body))
                } else {
                    let last = json!({"choices":[{"index":0,"delta":{"content":replacement},"finish_reason":"stop"}]});
                    sse(Body::from(format!("data: {last}\n\ndata: [DONE]\n\n")))
                }
            }
        }))).await;
        let provider = OpenAiCompatible::new(&url, None).unwrap();
        let mut events = provider.stream(request(), CancellationToken::new());
        if prefix.is_empty() {
            tokio::select! {
                () = ready.notified() => (),
                _ = events.next() => panic!("empty SSE must not publish output"),
            }
        } else {
            assert!(
                matches!(events.next().await, Some(Ok(ModelEvent::TextDelta(s))) if s == prefix)
            );
        }
        tokio::time::pause();
        for seconds in (1..10).map(|notice| notice * 30) {
            assert!(
                matches!(events.next().await, Some(Ok(ModelEvent::Waiting { idle })) if idle.as_secs() == seconds)
            );
        }
        assert!(matches!(
            events.next().await,
            Some(Ok(ModelEvent::Retrying {
                error: ModelError::Stalled,
                ..
            }))
        ));
        assert!(matches!(
            events.next().await,
            Some(Ok(ModelEvent::Waiting {
                idle: Duration::ZERO
            }))
        ));
        tokio::time::resume();
        if let Some(suffix) = replacement.strip_prefix(prefix) {
            assert!(
                matches!(events.next().await, Some(Ok(ModelEvent::TextDelta(s))) if s == suffix)
            );
            assert_eq!(
                completed(events.next().await).message.content.as_deref(),
                Some(replacement)
            );
        } else {
            assert!(matches!(
                events.next().await,
                Some(Err(ModelError::Diverged))
            ));
        }
        assert!(events.next().await.is_none());
        let log = requests.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0], log[1]);
    }
}

/// A connection may opt in to treat keep-alive frames as life: the waiting notice
/// still appears, but the attempt is not abandoned while the gateway keeps talking.
#[tokio::test]
async fn keep_alive_postpones_the_stall_only_when_the_policy_counts_it() {
    let url = serve(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let body = async_stream::stream! {
                for _ in 0..40 {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    yield Ok::<_, Infallible>(Bytes::from_static(b": OPENROUTER PROCESSING\n\n"));
                }
                yield Ok(Bytes::from_static(b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"));
            };
            sse(Body::from_stream(body))
        }),
    ))
    .await;
    let provider = OpenAiCompatible::new(&url, None)
        .unwrap()
        .with_retry_policy(crate::RetryPolicy {
            count_keep_alive: true,
            ..Default::default()
        });
    let mut events = provider.stream(request(), CancellationToken::new());
    tokio::time::pause();
    let mut notices = 0;
    let response = loop {
        match events.next().await {
            Some(Ok(ModelEvent::Waiting { idle })) if !idle.is_zero() => notices += 1,
            Some(Ok(ModelEvent::Waiting { .. } | ModelEvent::TextDelta(_))) => {}
            Some(Ok(ModelEvent::Completed(response))) => break response,
            other => panic!("unexpected {:?}", other.map(|event| event.is_ok())),
        }
    };
    // 400 seconds of keep-alive outlast the 300-second stall without a retry.
    assert!(notices >= 10);
    assert_eq!(response.message.content.as_deref(), Some("ok"));
}

/// Reasoning is display only. A connection lost while the model is still
/// thinking has published no answer, so the request is retried like any failure
/// before output instead of ending the turn.
#[tokio::test]
async fn connection_lost_during_reasoning_is_retried_before_any_answer() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = attempts.clone();
    let url = serve(Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let first = count.fetch_add(1, Ordering::Relaxed) == 0;
            async move {
                if first {
                    // No finish reason and no [DONE]: the stream ends mid-thought.
                    sse(Body::from(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"Let me \"}}]}\n\n",
                    ))
                } else {
                    fixture_response(concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"check\"}}]}\n\n",
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                    ))
                }
            }
        }),
    ))
    .await;
    let provider = OpenAiCompatible::new(&url, None).unwrap();
    let mut events = provider.stream(request(), CancellationToken::new());
    assert!(
        matches!(events.next().await, Some(Ok(ModelEvent::ReasoningDelta(text))) if text == "Let me ")
    );
    // Only the backoff runs on a paused clock; the requests use real time.
    tokio::time::pause();
    assert!(matches!(
        events.next().await,
        Some(Ok(ModelEvent::Retrying {
            error: ModelError::Interrupted,
            ..
        }))
    ));
    assert!(matches!(
        events.next().await,
        Some(Ok(ModelEvent::Waiting {
            idle: Duration::ZERO
        }))
    ));
    tokio::time::resume();
    assert!(
        matches!(events.next().await, Some(Ok(ModelEvent::ReasoningDelta(text))) if text == "check")
    );
    assert!(matches!(events.next().await, Some(Ok(ModelEvent::TextDelta(text))) if text == "ok"));
    assert_eq!(
        completed(events.next().await).message.content.as_deref(),
        Some("ok")
    );
    assert!(events.next().await.is_none());
    assert_eq!(attempts.load(Ordering::Relaxed), 2);
}

/// A reconnect regenerates the reasoning ahead of the text it must reconcile
/// with. Reasoning is published for display and must not report divergence.
#[tokio::test]
async fn idle_reconnect_publishes_regenerated_reasoning_and_reconciles_text() {
    use std::sync::{Arc, Mutex};
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let url = serve(Router::new().route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
        let first = {
            let mut log = seen.lock().unwrap();
            log.push(body);
            log.len() == 1
        };
        async move {
            if first {
                let start = json!({"choices":[{"index":0,"delta":{"content":"Пр"}}]});
                let body = async_stream::stream! {
                    yield Ok::<_, Infallible>(Bytes::from(format!("data: {start}\n\n")));
                    loop {
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        yield Ok(Bytes::from_static(b": heartbeat\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{}}]}\n\n"));
                    }
                };
                sse(Body::from_stream(body))
            } else {
                let thought = json!({"choices":[{"index":0,"delta":{"reasoning_content":"Смотрю"}}]});
                let last = json!({"choices":[{"index":0,"delta":{"content":"Привет"},"finish_reason":"stop"}]});
                sse(Body::from(format!("data: {thought}\n\ndata: {last}\n\ndata: [DONE]\n\n")))
            }
        }
    }))).await;
    let provider = OpenAiCompatible::new(&url, None).unwrap();
    let mut events = provider.stream(request(), CancellationToken::new());
    assert!(matches!(events.next().await, Some(Ok(ModelEvent::TextDelta(s))) if s == "Пр"));
    tokio::time::pause();
    for seconds in (1..10).map(|notice| notice * 30) {
        assert!(
            matches!(events.next().await, Some(Ok(ModelEvent::Waiting { idle })) if idle.as_secs() == seconds)
        );
    }
    assert!(matches!(
        events.next().await,
        Some(Ok(ModelEvent::Retrying {
            error: ModelError::Stalled,
            ..
        }))
    ));
    assert!(matches!(
        events.next().await,
        Some(Ok(ModelEvent::Waiting {
            idle: Duration::ZERO
        }))
    ));
    tokio::time::resume();
    assert!(
        matches!(events.next().await, Some(Ok(ModelEvent::ReasoningDelta(s))) if s == "Смотрю")
    );
    assert!(matches!(events.next().await, Some(Ok(ModelEvent::TextDelta(s))) if s == "ивет"));
    assert_eq!(
        completed(events.next().await).message.content.as_deref(),
        Some("Привет")
    );
    assert!(events.next().await.is_none());
    assert_eq!(requests.lock().unwrap().len(), 2);
}

/// Z.ai ends an abnormal stream with HTTP 200 and names the cause in
/// `finish_reason`. None of these may pass for a completed answer.
#[tokio::test]
async fn abnormal_finish_reasons_never_pass_for_a_completed_answer() {
    for (reason, expected) in [
        ("end_turn", Ok(FinishReason::Other)),
        ("sensitive", Ok(FinishReason::ContentFilter)),
        (
            "model_context_window_exceeded",
            Err(ModelError::ContextLengthExceeded),
        ),
        ("network_error", Err(ModelError::Interrupted)),
    ] {
        let url = serve(Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let text = json!({"choices":[{"index":0,"delta":{"content":"частичный ответ"}}]});
                let end = json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}]});
                async move {
                    sse(Body::from(format!(
                        "data: {text}\n\ndata: {end}\n\ndata: [DONE]\n\n"
                    )))
                }
            }),
        ))
        .await;
        let mut events = collect(&OpenAiCompatible::new(&url, None).unwrap(), request()).await;
        let last = events.pop();
        assert_eq!(events.len(), 1, "{reason}");
        assert!(
            matches!(&events[0], Ok(ModelEvent::TextDelta(text)) if text == "частичный ответ"),
            "{reason}"
        );
        let actual = match last {
            Some(Ok(ModelEvent::Completed(response))) => Ok(response.finish_reason),
            Some(Err(error)) => Err(error),
            _ => panic!("{reason}: the stream ended without a verdict"),
        };
        assert_eq!(actual, expected, "{reason}");
    }
}

#[tokio::test]
async fn stalled_tool_arguments_are_never_mixed_with_the_replacement_call() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let first = Arc::new(AtomicBool::new(true));
    let url = serve(Router::new().route("/v1/chat/completions", post(move || {
        let stalled = first.swap(false, Ordering::Relaxed);
        async move {
            let id = if stalled { "discarded" } else { "final" };
            let args = if stalled { "{" } else { "{}" };
            let chunk = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":id,"function":{"name":"lookup","arguments":args}}]}}]});
            let data = format!("data: {chunk}\n\n");
            if stalled {
                sse(Body::from_stream(stream::iter([Ok::<_, Infallible>(Bytes::from(data))]).chain(stream::pending())))
            } else {
                sse(Body::from(data + "data: {\"choices\":[{\"index\":0,\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n"))
            }
        }
    }))).await;
    let provider = OpenAiCompatible::new(&url, None).unwrap();
    let mut events = provider.stream(request(), CancellationToken::new());
    assert!(matches!(
        events.next().await,
        Some(Ok(ModelEvent::ToolCallDelta(_)))
    ));
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(301)).await;
    assert!(matches!(
        events.next().await,
        Some(Ok(ModelEvent::Retrying {
            error: ModelError::Stalled,
            ..
        }))
    ));
    assert!(matches!(
        events.next().await,
        Some(Ok(ModelEvent::Waiting {
            idle: Duration::ZERO
        }))
    ));
    tokio::time::resume();
    assert!(matches!(
        events.next().await,
        Some(Ok(ModelEvent::ToolCallDelta(_)))
    ));
    let response = completed(events.next().await);
    assert_eq!(response.message.tool_calls.len(), 1);
    assert_eq!(response.message.tool_calls[0].id, "final");
    assert!(response.message.tool_calls[0].arguments.is_empty());
    assert!(events.next().await.is_none());
}

#[tokio::test]
async fn long_stream_with_progress_has_no_total_deadline() {
    let url = serve(Router::new().route("/v1/chat/completions", post(|| async {
        sse(Body::from_stream(async_stream::stream! {
            for _ in 0..9 {
                yield Ok::<_, Infallible>(Bytes::from_static(b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}]}\n\n"));
                tokio::time::sleep(RETRY_SECOND * 20).await;
            }
            yield Ok(Bytes::from_static(b"data: {\"choices\":[{\"index\":0,\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"));
        }))
    }))).await;
    // Nine pauses of 20 policy seconds add up to the whole recovery window,
    // yet no single one reaches the idle notice.
    let provider = OpenAiCompatible::new(&url, None)
        .unwrap()
        .with_retry_second(RETRY_SECOND);
    let mut events = provider.stream(request(), CancellationToken::new());
    assert!(matches!(
        events.next().await,
        Some(Ok(ModelEvent::TextDelta(_)))
    ));
    let mut text = String::new();
    while let Some(event) = events.next().await {
        match event.unwrap() {
            ModelEvent::TextDelta(s) => text.push_str(&s),
            ModelEvent::Waiting { .. } => (),
            ModelEvent::Completed(response) => {
                assert_eq!(response.message.content.as_deref(), Some("aaaaaaaaa"));
                assert_eq!(text, "aaaaaaaa");
                return;
            }
            _ => panic!("unexpected retry or tool call"),
        }
    }
    panic!("missing completion");
}

#[tokio::test]
async fn recovers_before_output_and_cancels_gateway_backoff() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let attempts = std::sync::Arc::new(AtomicUsize::new(0));
    let count = attempts.clone();
    let url = serve(Router::new().route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
        let index = count.fetch_add(1, Ordering::Relaxed);
        async move {
            assert_eq!(body["messages"][1]["content"], "fixture question");
            match index {
                0 => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                1 => sse(Body::from("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")),
                2 => (StatusCode::UNAUTHORIZED, [(header::RETRY_AFTER,"90")]).into_response(),
                _ => (StatusCode::UNAUTHORIZED, Json(json!({"error":{"code":"invalid_api_key"}}))).into_response(),
            }
        }
    }))).await;
    let provider = OpenAiCompatible::new(&url, Some(KEY)).unwrap();
    let events = collect(&provider, request()).await;
    assert!(matches!(
        events.as_slice(),
        [
            Ok(ModelEvent::Retrying {
                error: ModelError::HttpStatus(503),
                ..
            }),
            Ok(ModelEvent::Waiting {
                idle: Duration::ZERO
            }),
            Ok(ModelEvent::TextDelta(_)),
            Ok(ModelEvent::Completed(_))
        ]
    ));
    let token = CancellationToken::new();
    let mut pending = provider.stream(request(), token.clone());
    assert!(
        matches!(pending.next().await, Some(Ok(ModelEvent::Retrying {delay, ..})) if delay >= Duration::from_secs(90))
    );
    token.cancel();
    assert!(matches!(
        pending.next().await,
        Some(Err(ModelError::Cancelled))
    ));
    assert!(matches!(
        collect(&provider, request()).await.as_slice(),
        [Err(ModelError::Authentication)]
    ));
    assert_eq!(attempts.load(Ordering::Relaxed), 4);
}

#[tokio::test]
async fn gateway_recovery_limits_attempts_and_retry_after() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for (retry_after, expected_attempts) in [("1", 4), ("3600", 1)] {
        let attempts = std::sync::Arc::new(AtomicUsize::new(0));
        let count = attempts.clone();
        let url = serve(Router::new().route(
            "/v1/chat/completions",
            post(move || {
                count.fetch_add(1, Ordering::Relaxed);
                async move {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        [(header::RETRY_AFTER, retry_after)],
                    )
                }
            }),
        ))
        .await;
        let provider = OpenAiCompatible::new(&url, None)
            .unwrap()
            .with_retry_second(RETRY_SECOND);
        let events: Vec<_> = provider
            .stream(request(), CancellationToken::new())
            .collect()
            .await;
        assert!(matches!(
            events.last(),
            Some(Err(ModelError::RetryExhausted))
        ));
        assert_eq!(attempts.load(Ordering::Relaxed), expected_attempts);
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Ok(ModelEvent::Retrying { .. })))
                .count(),
            expected_attempts - 1
        );
    }
}

/// One second of the retry policy in tests that run it against a real socket
/// in real time: long enough to absorb scheduling delays of a loaded test run,
/// short enough for a whole recovery window to pass in a couple of seconds.
pub(crate) const RETRY_SECOND: Duration = Duration::from_millis(10);

async fn serve(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}/v1/")
}

fn request() -> ModelRequest {
    ModelRequest {
        cache_key: None,
        images: Default::default(),
        model: "fixture-model".into(),
        instructions: Some("fixture instructions".into()),
        messages: vec![Message::User {
            content: "fixture question".into(),
        }],
        tools: vec![ToolDefinition {
            name: "lookup".into(),
            description: None,
            parameters: serde_json::from_value(json!({"type": "object"})).unwrap(),
        }],
        generation: GenerationOptions {
            max_output_tokens: Some(64),
            ..GenerationOptions::default()
        },
    }
}

fn sse(body: Body) -> Response {
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

fn fixture_response(fixture: &'static str) -> Response {
    let chunks = fixture
        .as_bytes()
        .chunks(7)
        .map(|chunk| Ok::<_, Infallible>(Bytes::from_static(chunk)));
    sse(Body::from_stream(stream::iter(chunks)))
}

async fn collect(
    provider: &OpenAiCompatible,
    request: ModelRequest,
) -> Vec<Result<ModelEvent, ModelError>> {
    tokio::time::timeout(
        Duration::from_secs(5),
        provider.stream(request, CancellationToken::new()).collect(),
    )
    .await
    .unwrap()
}

fn completed(event: Option<Result<ModelEvent, ModelError>>) -> ModelResponse {
    let Some(Ok(ModelEvent::Completed(response))) = event else {
        panic!("expected a completed response")
    };
    response
}

#[tokio::test]
async fn reasoning_effort_is_omitted_by_default_and_encoded_per_openai_protocol() {
    let url = serve(
        Router::new()
            .route(
                "/v1/chat/completions",
                post(|Json(body): Json<Value>| async move {
                    assert!(body.get("reasoning").is_none());
                    match body["model"].as_str().unwrap() {
                        "default" => assert!(body.get("reasoning_effort").is_none()),
                        "off" => assert_eq!(body["reasoning_effort"], "none"),
                        _ => assert_eq!(body["reasoning_effort"], "xhigh"),
                    }
                    StatusCode::BAD_REQUEST
                }),
            )
            .route(
                "/v1/responses",
                post(|Json(body): Json<Value>| async move {
                    assert!(body.get("reasoning_effort").is_none());
                    match body["model"].as_str().unwrap() {
                        "default" => assert!(body.get("reasoning").is_none()),
                        "off" => assert_eq!(body["reasoning"], json!({"effort":"none"})),
                        _ => assert_eq!(body["reasoning"], json!({"effort":"xhigh"})),
                    }
                    StatusCode::BAD_REQUEST
                }),
            ),
    )
    .await;
    let chat = OpenAiCompatible::new(&url, None).unwrap();
    for provider in [chat.clone(), chat.responses()] {
        for (model, effort) in [
            ("default", None),
            ("off", Some(ReasoningEffort::None)),
            ("set", Some(ReasoningEffort::Xhigh)),
        ] {
            let mut req = request();
            req.model = model.into();
            req.generation.reasoning_effort = effort;
            assert!(matches!(
                collect(&provider, req).await.as_slice(),
                [Err(ModelError::InvalidRequest)]
            ));
        }
    }
}

#[tokio::test]
async fn deepseek_effort_can_disable_thinking_and_rejects_unavailable_levels() {
    let url = serve(Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            if body["model"] == "off" {
                assert_eq!(body["thinking"], json!({"type":"disabled"}));
                assert!(body.get("reasoning_effort").is_none());
            } else {
                assert_eq!(body["thinking"], json!({"type":"enabled"}));
                assert_eq!(body["reasoning_effort"], "max");
            }
            assert_eq!(body["max_tokens"], 64);
            StatusCode::BAD_REQUEST
        }),
    ))
    .await;
    let provider = OpenAiCompatible::new(&url, None)
        .unwrap()
        .deepseek_thinking();
    for (model, effort) in [
        ("off", ReasoningEffort::None),
        ("set", ReasoningEffort::Max),
        ("unsupported", ReasoningEffort::Xhigh),
    ] {
        let mut req = request();
        req.model = model.into();
        req.generation.reasoning_effort = Some(effort);
        let expected = if model == "unsupported" {
            ModelError::ReasoningEffortUnsupported(effort)
        } else {
            ModelError::InvalidRequest
        };
        assert!(
            matches!(collect(&provider, req).await.as_slice(), [Err(error)] if *error == expected)
        );
    }
}

#[tokio::test]
async fn responses_images_are_ordered_and_text_only_models_reject_locally() {
    let url=serve(Router::new().route("/v1/responses",post(|Json(body):Json<Value>|async move{
        let parts=&body["input"][0]["content"];
        assert_eq!(parts[0]["text"],"compare");
        assert_eq!(parts[1],json!({"type":"input_image","image_url":"data:image/png;base64,AQ=="}));
        assert_eq!(parts[2]["image_url"],"data:image/png;base64,Ag==");
        fixture_response("data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"text\":\"OK\"}]}]}}\n\n")
    }))).await;
    let provider = OpenAiCompatible::new(&url, None).unwrap().responses();
    let mut req = request();
    req.messages[0] = Message::UserMedia {
        content: "compare".into(),
        images: vec![],
    };
    req.images.insert(
        0,
        vec![
            "data:image/png;base64,AQ==".into(),
            "data:image/png;base64,Ag==".into(),
        ],
    );
    assert!(matches!(
        collect(&provider.clone().with_vision(Some(false)), req.clone())
            .await
            .as_slice(),
        [Err(ModelError::VisionUnsupported)]
    ));
    assert_eq!(
        completed(collect(&provider, req).await.pop())
            .message
            .content
            .as_deref(),
        Some("OK")
    );
}

#[tokio::test]
async fn responses_stream_round_trips_tool_and_encrypted_reasoning() {
    let url=serve(Router::new().route("/v1/responses",post(|Json(body):Json<Value>|async move{
        assert_eq!(body["store"],false);
        assert_eq!(body["tools"][0]["name"],"lookup");
        let input=body["input"].as_array().unwrap();
        if input.len()==1 {
            fixture_response(concat!(
                "data: {\"type\":\"response.completed\",\"response\":{\"output\":[",
                "{\"type\":\"reasoning\",\"encrypted_content\":\"opaque\"},",
                "{\"type\":\"function_call\",\"name\":\"lookup\",\"call_id\":\"c\",\"arguments\":\"{}\"},",
                "{\"type\":\"reasoning\",\"encrypted_content\":\"opaque-second\"},",
                "{\"type\":\"function_call\",\"name\":\"lookup\",\"call_id\":\"d\",\"arguments\":\"{}\"}]}}\n\n"))
        }else{
            assert_eq!(input[1]["encrypted_content"],"opaque");
            assert_eq!(input[2]["call_id"],"c");
            assert_eq!(input[3]["encrypted_content"], "opaque-second");
            assert_eq!(input[4]["call_id"], "d");
            assert_eq!(input[5],json!({"type":"function_call_output","call_id":"c","output":"ok"}));
            assert_eq!(input[6],json!({"type":"function_call_output","call_id":"d","output":"other"}));
            fixture_response(concat!("data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"Planning\"}\n\n",
              "data: {\"type\":\"response.output_text.delta\",\"delta\":\"O\"}\n\n",
              "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"text\":\"OK\"}]}],\"usage\":{\"input_tokens\":25}}}\n\n"))
        }
    }))).await;
    let provider = OpenAiCompatible::new(&url, None).unwrap().responses();
    let mut req = request();
    let mut events = collect(&provider, req.clone()).await;
    let first = completed(events.pop());
    assert_eq!(first.finish_reason, FinishReason::ToolCalls);
    // The provider state travels with the conversation, not with the adapter.
    let Some(Ok(ModelEvent::Continuation(continuation))) = events.pop() else {
        panic!("expected the provider state of the tool request")
    };
    req.messages
        .push(Message::Assistant(crate::AssistantMessage {
            continuation: Some(std::sync::Arc::new(continuation)),
            ..first.message
        }));
    req.messages.push(Message::Tool(ToolResult {
        images: vec![],
        tool_call_id: "c".into(),
        content: "ok".into(),
    }));
    req.messages.push(Message::Tool(ToolResult {
        images: vec![],
        tool_call_id: "d".into(),
        content: "other".into(),
    }));
    assert!(!serde_json::to_string(&req).unwrap().contains("opaque"));
    let restored = serde_json::from_value(serde_json::to_value(&req).unwrap()).unwrap();
    let fresh = OpenAiCompatible::new("http://127.0.0.1:1/v1", None)
        .unwrap()
        .responses()
        .require_responses_state();
    assert!(matches!(
        collect(&fresh, restored).await.as_slice(),
        [Err(ModelError::ContinuationUnavailable)]
    ));
    // A fresh adapter continues the chain: it holds no state of its own.
    let provider = OpenAiCompatible::new(&url, None)
        .unwrap()
        .responses()
        .require_responses_state();
    let mut events = collect(&provider, req).await;
    let last = completed(events.pop());
    assert_eq!(events.len(), 3);
    assert!(matches!(&events[0], Ok(ModelEvent::ReasoningDelta(text)) if text == "Planning"));
    assert!(matches!(&events[1], Ok(ModelEvent::TextDelta(text)) if text == "O"));
    // The completed response publishes the unpublished suffix as visible text.
    assert!(matches!(&events[2], Ok(ModelEvent::TextDelta(text)) if text == "K"));
    assert_eq!(last.message.content.as_deref(), Some("OK"));
    assert!(
        !serde_json::to_string(&Message::Assistant(last.message.clone()))
            .unwrap()
            .contains("Planning")
    );
    assert_eq!(last.usage.unwrap().input_tokens, Some(25));
}

#[tokio::test]
async fn deepseek_thinking_replays_private_fragments_and_rejects_restored_tool_history() {
    let url = serve(Router::new().route("/v1/chat/completions", post(|Json(body): Json<Value>| async move {
        assert_eq!(body["thinking"], json!({"type":"enabled"}));
        assert_eq!(body["max_tokens"], 64);
        let messages = body["messages"].as_array().unwrap();
        if messages.len() == 2 {
            fixture_response(concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"private-\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"fixture\",\"tool_calls\":[{\"index\":0,\"id\":\"c\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n"
            ))
        } else {
            assert_eq!(messages[2]["reasoning_content"], "private-fixture");
            assert_eq!(messages[2]["tool_calls"][0]["id"], "c");
            assert_eq!(messages[3]["tool_call_id"], "c");
            fixture_response("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
        }
    }))).await;
    let provider = OpenAiCompatible::new(&url, None)
        .unwrap()
        .deepseek_thinking();
    let mut req = request();
    let mut events = collect(&provider, req.clone()).await;
    assert_eq!(events.len(), 5);
    assert!(
        matches!(&events[..3],
            [Ok(ModelEvent::ReasoningDelta(a)), Ok(ModelEvent::ReasoningDelta(b)), Ok(ModelEvent::ToolCallDelta(delta))]
            if a == "private-" && b == "fixture" && delta.id.as_deref() == Some("c") && delta.name.as_deref() == Some("lookup")
        ),
        "reasoning is published for display and never as text"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Ok(ModelEvent::TextDelta(_))))
    );
    // The adapter returns the reasoning with the response instead of keeping it.
    let response = completed(events.pop());
    let Some(Ok(ModelEvent::Continuation(continuation))) = events.pop() else {
        panic!("expected the continuation of the response")
    };
    assert_eq!(continuation.kind, "openai-chat/reasoning/v1");
    assert_eq!(
        continuation.state,
        json!({"model": "fixture-model", "reasoning": "private-fixture"})
    );
    req.messages
        .push(Message::Assistant(crate::AssistantMessage {
            continuation: Some(std::sync::Arc::new(continuation)),
            ..response.message
        }));
    req.messages.push(Message::Tool(ToolResult {
        tool_call_id: "c".into(),
        content: "ok".into(),
        images: vec![],
    }));
    let portable = serde_json::to_string(&req).unwrap();
    assert!(!portable.contains("private-fixture"));
    // A request restored from the portable history carries nothing to replay.
    let restored = serde_json::from_str(&portable).unwrap();
    let fresh = OpenAiCompatible::new("http://127.0.0.1:1/v1", None)
        .unwrap()
        .deepseek_thinking();
    assert!(matches!(
        collect(&fresh, restored).await.as_slice(),
        [Err(ModelError::ContinuationUnavailable)]
    ));
    assert_eq!(
        completed(collect(&provider, req).await.pop())
            .message
            .content
            .as_deref(),
        Some("OK")
    );
}

/// A plain gateway gets back the reasoning it sent, in either field, and nothing else.
#[tokio::test]
async fn echoed_reasoning_is_the_only_change_to_a_plain_request() {
    for field in ["reasoning_content", "reasoning"] {
        let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let seen = bodies.clone();
        let url = serve(Router::new().route("/v1/chat/completions", post(move |Json(body): Json<Value>| async move {
            let step = body["messages"].as_array().unwrap().len();
            seen.lock().unwrap().push(body);
            // The second answer comes without reasoning.
            let thought = if step == 2 { format!("\"{field}\":\"plan\",") } else { String::new() };
            fixture_response(format!(
                "data: {{\"choices\":[{{\"index\":0,\"delta\":{{{thought}\"tool_calls\":[{{\"index\":0,\"id\":\"c{step}\",\"type\":\"function\",\"function\":{{\"name\":\"lookup\",\"arguments\":\"{{}}\"}}}}]}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
            ).leak())
        }))).await;
        let plain = OpenAiCompatible::new(&url, None).unwrap();
        let echo = plain.clone().echo_reasoning();
        let mut req = request();
        for _ in 0..2 {
            let mut events = collect(&echo, req.clone()).await;
            let response = completed(events.pop());
            let continuation = events.into_iter().find_map(|event| match event {
                Ok(ModelEvent::Continuation(entry)) => Some(std::sync::Arc::new(entry)),
                _ => None,
            });
            let id = response.message.tool_calls[0].id.clone();
            req.messages
                .push(Message::Assistant(crate::AssistantMessage {
                    continuation,
                    ..response.message
                }));
            req.messages.push(Message::Tool(ToolResult {
                tool_call_id: id,
                content: "ok".into(),
                images: vec![],
            }));
        }
        collect(&echo, req.clone()).await;
        collect(&plain, req).await;
        let mut bodies = bodies.lock().unwrap();
        let plain = bodies.pop().unwrap();
        let mut echoed = bodies.pop().unwrap();
        assert_eq!(echoed["messages"][2][field], "plan");
        assert!(echoed["messages"][4].get(field).is_none());
        echoed["messages"][2].as_object_mut().unwrap().remove(field);
        assert_eq!(echoed, plain, "{field}");
    }
    let openrouter = OpenAiCompatible::new("https://openrouter.ai/api/v1", None).unwrap();
    assert!(!openrouter.echo_reasoning().replays_reasoning());
}

/// Official DeepSeek and Z.ai hosts enable reasoning replay automatically and
/// leniently: a restored tool chain continues without reasoning instead of
/// failing, while streamed tool arguments assemble into executable calls.
#[tokio::test]
async fn automatic_replay_continues_restored_history_and_assembles_streamed_calls() {
    let url = serve(Router::new().route("/v1/chat/completions", post(|Json(body): Json<Value>| async move {
        let messages = body["messages"].as_array().unwrap();
        if messages.len() == 2 {
            assert!(!body["thinking"].is_null());
            fixture_response(concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c\",\"type\":\"function\",\"function\":{\"name\":\"patch\",\"arguments\":\"\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"file\\\":\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"main.rs\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n"
            ))
        } else {
            // The restored request carries no continuation for the assistant message.
            assert!(messages[2].get("reasoning_content").is_none());
            assert_eq!(messages[2]["tool_calls"][0]["id"], "c");
            fixture_response("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
        }
    }))).await;
    let provider = OpenAiCompatible::new(&url, None)
        .unwrap()
        .reasoning_replay();
    assert!(provider.replays_reasoning());
    let mut req = request();
    let mut events = collect(&provider, req.clone()).await;
    let response = completed(events.pop());
    assert_eq!(response.finish_reason, FinishReason::ToolCalls);
    assert_eq!(response.message.tool_calls[0].name, "patch");
    assert_eq!(
        response.message.tool_calls[0].arguments,
        serde_json::from_value::<serde_json::Map<String, Value>>(json!({"file": "main.rs"}))
            .unwrap()
    );
    // A tool chain without reasoning completes in lenient mode and publishes
    // no reasoning for display; the answer is still recorded, as reasoning-less.
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Ok(ModelEvent::ReasoningDelta(_))))
    );
    assert!(
        matches!(events.pop(), Some(Ok(ModelEvent::Continuation(crate::Continuation { state, .. }))) if state["reasoning"] == "")
    );
    req.messages.push(Message::Assistant(response.message));
    req.messages.push(Message::Tool(ToolResult {
        tool_call_id: "c".into(),
        content: "ok".into(),
        images: vec![],
    }));
    let portable = serde_json::to_string(&req).unwrap();
    let restored: ModelRequest = serde_json::from_str(&portable).unwrap();
    let fresh = OpenAiCompatible::new(&url, None)
        .unwrap()
        .reasoning_replay();
    assert_eq!(
        completed(collect(&fresh, restored).await.pop())
            .message
            .content
            .as_deref(),
        Some("OK")
    );
}

/// When the conversation holds the reasoning of a tool chain, lenient replay
/// returns it to the provider with the next request.
#[tokio::test]
async fn automatic_replay_returns_observed_reasoning_to_the_provider() {
    let url = serve(Router::new().route("/v1/chat/completions", post(|Json(body): Json<Value>| async move {
        let messages = body["messages"].as_array().unwrap();
        if messages.len() == 2 {
            fixture_response(concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"planned\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n"
            ))
        } else {
            assert_eq!(body["thinking"], serde_json::json!({"type": "enabled"}));
            assert_eq!(messages[2]["reasoning_content"], "planned");
            fixture_response("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
        }
    }))).await;
    let provider = OpenAiCompatible::new(&url, None)
        .unwrap()
        .reasoning_replay();
    let mut req = request();
    let mut events = collect(&provider, req.clone()).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Ok(ModelEvent::ReasoningDelta(text)) if text == "planned"))
    );
    let response = completed(events.pop());
    let Some(Ok(ModelEvent::Continuation(continuation))) = events.pop() else {
        panic!("expected the continuation of the response")
    };
    req.messages
        .push(Message::Assistant(crate::AssistantMessage {
            continuation: Some(std::sync::Arc::new(continuation)),
            ..response.message
        }));
    req.messages.push(Message::Tool(ToolResult {
        tool_call_id: "c".into(),
        content: "ok".into(),
        images: vec![],
    }));
    // A fresh adapter replays it as long as the request carries it.
    assert_eq!(
        completed(
            collect(
                &OpenAiCompatible::new(&url, None)
                    .unwrap()
                    .reasoning_replay(),
                req
            )
            .await
            .pop()
        )
        .message
        .content
        .as_deref(),
        Some("OK")
    );
}

#[tokio::test]
async fn reasoning_string_deltas_are_published_for_display_but_never_stored() {
    // OpenRouter-style `reasoning` strings, interleaved with visible text.
    let url = serve(Router::new().route("/v1/chat/completions", post(|| async move {
        fixture_response(concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"Think\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"ing\",\"content\":\"Hello\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\" world\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        ))
    })))
    .await;
    let provider = OpenAiCompatible::new(&url, None).unwrap();
    let mut events = collect(&provider, request()).await;
    let response = completed(events.pop());
    assert_eq!(events.len(), 4);
    assert!(matches!(&events[0], Ok(ModelEvent::ReasoningDelta(text)) if text == "Think"));
    // Within one chunk the reasoning fragment precedes the text it accompanies.
    assert!(matches!(&events[1], Ok(ModelEvent::ReasoningDelta(text)) if text == "ing"));
    assert!(matches!(&events[2], Ok(ModelEvent::TextDelta(text)) if text == "Hello"));
    assert!(matches!(&events[3], Ok(ModelEvent::TextDelta(text)) if text == " world"));
    assert_eq!(response.message.content.as_deref(), Some("Hello world"));
    let message = Message::Assistant(response.message);
    assert!(!serde_json::to_string(&message).unwrap().contains("Think"));
}

#[tokio::test]
async fn streams_interleaved_calls_and_replays_saved_history() {
    const CALLS: &str = concat!(
        ": keepalive\r\n\r\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Ищу\"}}]}\r\n\r\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[\n",
        "data: {\"index\":0,\"id\":\"call_\",\"type\":\"function\",\"function\":{\"name\":\"look\",\"arguments\":\"{\\\"item\\\":\"}},\n",
        "data: {\"index\":1,\"id\":\"call_b\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{\\\"item\\\":\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[",
        "{\"index\":1,\"function\":{\"arguments\":\"2}\"}},",
        "{\"index\":0,\"id\":\"a\",\"function\":{\"name\":\"up\",\"arguments\":\"1}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"prompt_tokens_details\":{\"cached_tokens\":7},\"cost\":0.0012,\"completion_tokens\":8}}\n\n",
        "data: [DONE]\n\n",
    );
    const STOP: &str = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Готово\",\"tool_calls\":null},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let url = serve(Router::new().route(
        "/v1/chat/completions",
        post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers[header::AUTHORIZATION], format!("Bearer {KEY}"));
            assert_eq!(headers[header::ACCEPT], "text/event-stream");
            assert_eq!(body["model"], "fixture-model");
            assert_eq!(body["stream"], true);
            assert_eq!(body["stream_options"], json!({"include_usage": true}));
            assert_eq!(body["max_completion_tokens"], 64);
            assert!(body.get("temperature").is_none());
            assert_eq!(
                body["tools"],
                json!([{"type":"function", "function":{"name":"lookup", "parameters":{"type":"object"}}}])
            );
            let messages = body["messages"].as_array().unwrap();
            assert_eq!(messages[0], json!({"role":"system", "content":"fixture instructions"}));
            assert_eq!(messages[1], json!({"role":"user", "content":"fixture question"}));
            if messages.len() == 2 {
                return fixture_response(CALLS);
            }
            assert_eq!(messages.len(), 5);
            assert_eq!(messages[2], json!({
                "role":"assistant", "content":"Ищу", "tool_calls":[
                    {"id":"call_a", "type":"function", "function":{"name":"lookup", "arguments":"{\"item\":1}"}},
                    {"id":"call_b", "type":"function", "function":{"name":"lookup", "arguments":"{\"item\":2}"}}
                ]
            }));
            assert_eq!(messages[3], json!({"role":"tool", "tool_call_id":"call_b", "content":"result B"}));
            assert_eq!(messages[4], json!({"role":"tool", "tool_call_id":"call_a", "content":"result A"}));
            fixture_response(STOP)
        }),
    ))
    .await;

    let provider = OpenAiCompatible::new(&url, Some(KEY)).unwrap();
    let mut request = request();
    let mut events = collect(&provider, request.clone()).await;
    let response = completed(events.pop());
    assert_eq!(events.len(), 5);
    assert!(matches!(&events[0], Ok(ModelEvent::TextDelta(text)) if text == "Ищу"));
    for (event, expected_index) in events[1..].iter().zip([0, 1, 1, 0]) {
        assert!(
            matches!(event, Ok(ModelEvent::ToolCallDelta(delta)) if delta.index == expected_index)
        );
    }
    assert_eq!(response.finish_reason, FinishReason::ToolCalls);
    assert_eq!(
        response.usage,
        Some(TokenUsage {
            cached_input_tokens: Some(7),
            cost_microusd: Some(1200),
            input_tokens: Some(12),
            output_tokens: Some(8),
            total_tokens: None,
        })
    );
    assert_eq!(response.message.tool_calls[0].arguments["item"], 1);
    assert_eq!(response.message.tool_calls[1].arguments["item"], 2);

    request.messages.push(Message::Assistant(response.message));
    request.messages.extend([
        Message::Tool(ToolResult {
            images: vec![],
            tool_call_id: "call_b".into(),
            content: "result B".into(),
        }),
        Message::Tool(ToolResult {
            images: vec![],
            tool_call_id: "call_a".into(),
            content: "result A".into(),
        }),
    ]);
    let stored = serde_json::to_string(&request).unwrap();
    let restored = serde_json::from_str(&stored).unwrap();
    drop(provider);
    let new_provider = OpenAiCompatible::new(&url, Some(KEY)).unwrap();
    let replay = completed(collect(&new_provider, restored).await.pop());
    assert_eq!(replay.message.content.as_deref(), Some("Готово"));
    assert_eq!(replay.finish_reason, FinishReason::Stop);
    assert_eq!(replay.usage, None);
}

#[tokio::test]
async fn sends_partial_text_before_completion_and_cancels_a_waiting_stream() {
    let url = serve(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let first = Bytes::from_static(
                b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n",
            );
            sse(Body::from_stream(
                stream::iter([Ok::<_, Infallible>(first)]).chain(stream::pending()),
            ))
        }),
    ))
    .await;
    let provider = OpenAiCompatible::new(&url, None).unwrap();
    let cancellation = CancellationToken::new();
    let mut events = provider.stream(request(), cancellation.clone());
    let first = tokio::time::timeout(Duration::from_secs(5), events.next())
        .await
        .unwrap();
    assert!(matches!(first, Some(Ok(ModelEvent::TextDelta(text))) if text == "partial"));
    tokio::spawn(async move {
        tokio::task::yield_now().await;
        cancellation.cancel();
    });
    let cancelled = tokio::time::timeout(Duration::from_secs(5), events.next())
        .await
        .unwrap();
    assert!(matches!(cancelled, Some(Err(ModelError::Cancelled))));
    assert!(events.next().await.is_none());
}

/// OpenRouter repeats the finish reason next to `usage` in a frame after the
/// answer ended. That frame is accounting, not a second answer.
#[tokio::test]
async fn usage_frame_after_the_finish_reason_completes_the_answer() {
    const BODY: &str = concat!(
        ": OPENROUTER PROCESSING\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":\"stop\",\"native_finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":\"stop\",\"native_finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":1,\"total_tokens\":6,\"cost\":0.000002}}\n\n",
        "data: [DONE]\n\n",
    );
    let url = serve(Router::new().route(
        "/v1/chat/completions",
        post(|| async { sse(Body::from(BODY)) }),
    ))
    .await;
    let response = completed(
        collect(&OpenAiCompatible::new(&url, None).unwrap(), request())
            .await
            .pop(),
    );
    assert_eq!(response.finish_reason, FinishReason::Stop);
    assert_eq!(response.message.content.as_deref(), Some("ok"));
    assert_eq!(response.usage.unwrap().cost_microusd, Some(2));

    // A frame that adds to the answer after it ended is still a broken stream.
    let late = BODY.replace(
        "\"content\":\"\"},\"finish_reason\":\"stop\",\"native_finish_reason\":\"stop\"}],\"usage\"",
        "\"content\":\"late\"},\"finish_reason\":\"stop\",\"native_finish_reason\":\"stop\"}],\"usage\"",
    );
    let url = serve(Router::new().route(
        "/v1/chat/completions",
        post(move || async move { sse(Body::from(late)) }),
    ))
    .await;
    let events = collect(&OpenAiCompatible::new(&url, None).unwrap(), request()).await;
    assert!(matches!(
        events.last(),
        Some(Err(ModelError::InvalidStream))
    ));
}

/// Compatible servers differ in how they frame a tool request: `stop` instead of
/// `tool_calls`, no call index, no call id, the id repeated with every fragment,
/// or no arguments for a call without parameters.
#[tokio::test]
async fn tolerates_tool_call_framing_of_compatible_servers() {
    const BODY: &str = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"id\":\"call_a\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{\\\"item\\\":\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"id\":\"call_a\",\"function\":{\"arguments\":\"1}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"id\":\"\",\"function\":{\"name\":\"lookup\",\"arguments\":\"\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let url = serve(Router::new().route(
        "/v1/chat/completions",
        post(|| async { sse(Body::from(BODY)) }),
    ))
    .await;
    let response = completed(
        collect(&OpenAiCompatible::new(&url, None).unwrap(), request())
            .await
            .pop(),
    );
    assert_eq!(response.finish_reason, FinishReason::ToolCalls);
    let calls = &response.message.tool_calls;
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].id, "call_a");
    assert_eq!(calls[0].arguments["item"], 1);
    // Named after the request history length and the call position.
    assert_eq!(calls[1].id, "call_1_1");
    assert_eq!(calls[1].name, "lookup");
    assert!(calls[1].arguments.is_empty());
}

/// A gateway reports an upstream failure inside a 200 stream with the HTTP
/// status as a number. Before any output it is retried like the status itself.
#[tokio::test]
async fn numeric_error_code_in_the_stream_is_retried_before_output() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let count = std::sync::Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let url = serve(Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let first = seen.fetch_add(1, Ordering::Relaxed) == 0;
            async move {
                sse(Body::from(if first {
                    "data: {\"error\":{\"code\":502,\"message\":\"Provider disconnected unexpectedly\"},\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\"},\"finish_reason\":\"error\"}]}\n\n"
                } else {
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                }))
            }
        }),
    ))
    .await;
    let provider = OpenAiCompatible::new(&url, None)
        .unwrap()
        .with_retry_second(Duration::from_millis(1));
    let mut events = collect(&provider, request()).await;
    assert_eq!(
        completed(events.pop()).message.content.as_deref(),
        Some("ok")
    );
    assert!(events.iter().any(|event| matches!(
        event,
        Ok(ModelEvent::Retrying {
            error: ModelError::HttpStatus(502),
            ..
        })
    )));
    assert_eq!(count.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn incomplete_and_invalid_tool_batches_never_complete() {
    const TOOL: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{\"}}]}}]}\n\n";
    const FINISH: &str = "data: {\"choices\":[{\"index\":0,\"finish_reason\":\"tool_calls\"}]}\n\n";
    const DONE: &str = "data: [DONE]\n\n";
    for (body, error) in [
        (format!("{TOOL}{FINISH}"), ModelError::Interrupted),
        (format!("{TOOL}{DONE}"), ModelError::Interrupted),
        (format!("{TOOL}{FINISH}{DONE}"), ModelError::InvalidStream),
    ] {
        let url = serve(Router::new().route(
            "/v1/chat/completions",
            post(move || async move { sse(Body::from(body)) }),
        ))
        .await;
        let provider = OpenAiCompatible::new(&url, None).unwrap();
        let events = collect(&provider, request()).await;
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], Ok(ModelEvent::ToolCallDelta(_))));
        assert!(matches!(events[1], Err(actual) if actual == error));
    }

    let body = format!(
        "{TOOL}data: {{\"choices\":[{{\"index\":0,\"finish_reason\":\"length\"}}]}}\n\n{DONE}"
    );
    let url = serve(Router::new().route(
        "/v1/chat/completions",
        post(move || async move { sse(Body::from(body)) }),
    ))
    .await;
    let provider = OpenAiCompatible::new(&url, None).unwrap();
    let result = completed(collect(&provider, request()).await.pop());
    assert_eq!(result.finish_reason, FinishReason::Length);
    assert!(result.message.tool_calls.is_empty());
}

#[tokio::test]
async fn classifies_errors_without_exposing_provider_details() {
    for (status, code, expected) in [
        (
            StatusCode::TOO_MANY_REQUESTS,
            "insufficient_quota",
            ModelError::QuotaExceeded,
        ),
        (
            StatusCode::TOO_MANY_REQUESTS,
            "subscription_sharing_usage_limit_exceeded",
            ModelError::SubscriptionLimitReached,
        ),
        (
            StatusCode::BAD_REQUEST,
            "context_length_exceeded",
            ModelError::ContextLengthExceeded,
        ),
        (StatusCode::BAD_REQUEST, KEY, ModelError::InvalidRequest),
        (StatusCode::UNAUTHORIZED, KEY, ModelError::Authentication),
        (StatusCode::OK, KEY, ModelError::Provider),
    ] {
        let url = serve(Router::new().route(
            "/v1/chat/completions",
            post(move || async move {
                let error = json!({"error":{"code":code, "message":format!("Bearer {KEY}")}});
                if status.is_success() {
                    sse(Body::from(format!("data: {error}\n\n")))
                } else {
                    (status, Json(error)).into_response()
                }
            }),
        ))
        .await;
        let provider = OpenAiCompatible::new(&url, Some(KEY)).unwrap();
        let events = collect(&provider, request()).await;
        let [Err(error)] = events.as_slice() else {
            panic!("expected exactly one error")
        };
        assert_eq!(*error, expected);
        let diagnostic = format!("{error} {error:?}");
        assert!(!diagnostic.contains(KEY));
        assert!(!diagnostic.contains(&url));
        assert!(std::error::Error::source(error).is_none());
    }
}

#[tokio::test]
async fn responses_stream_reports_subscription_limit_without_retrying() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = attempts.clone();
    let url = serve(Router::new().route(
        "/v1/responses",
        post(move || {
            count.fetch_add(1, Ordering::Relaxed);
            async move {
                let error = json!({"type":"error", "error": {
                    "message": format!("Bearer {KEY}"),
                    "type":"invalid_request_error",
                    "code":"subscription_sharing_usage_limit_exceeded"
                }});
                sse(Body::from(format!(
                    "data: {{\"type\":\"response.created\"}}\n\ndata: {error}\n\n"
                )))
            }
        }),
    ))
    .await;
    let provider = OpenAiCompatible::new(&url, Some(KEY)).unwrap().responses();
    let events = collect(&provider, request()).await;
    assert!(matches!(
        events.as_slice(),
        [Err(ModelError::SubscriptionLimitReached)]
    ));
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    let message = ModelError::SubscriptionLimitReached.to_string();
    assert!(message.contains("subscription usage limit"));
    assert!(!message.contains(KEY));
}

#[tokio::test]
async fn exhausted_rate_limit_retries_preserve_the_reason() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    for (retry_after, expected_attempts) in [("1", 4), ("3600", 1)] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = attempts.clone();
        let url = serve(Router::new().route(
            "/v1/chat/completions",
            post(move || {
                count.fetch_add(1, Ordering::Relaxed);
                async move {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [(header::RETRY_AFTER, retry_after)],
                        Json(json!({"error":{"type":"rate_limit_exceeded", "message": KEY}})),
                    )
                }
            }),
        ))
        .await;
        let provider = OpenAiCompatible::new(&url, None)
            .unwrap()
            .with_retry_second(RETRY_SECOND);
        let events: Vec<_> = provider
            .stream(request(), CancellationToken::new())
            .collect()
            .await;
        assert!(matches!(events.last(), Some(Err(ModelError::RateLimited))));
        assert_eq!(attempts.load(Ordering::Relaxed), expected_attempts);
        assert!(ModelError::RateLimited.to_string().contains("rate limit"));
    }
}
