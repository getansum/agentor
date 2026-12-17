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
    ModelProvider, ModelRequest, ModelResponse, OpenAiCompatible, StreamExt, TokenUsage,
    ToolDefinition, ToolResult,
};

const KEY: &str = "fixture-private-key";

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
        for seconds in [30, 60, 90] {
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
    tokio::time::advance(Duration::from_secs(121)).await;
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
                tokio::time::sleep(Duration::from_secs(20)).await;
            }
            yield Ok(Bytes::from_static(b"data: {\"choices\":[{\"index\":0,\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"));
        }))
    }))).await;
    let provider = OpenAiCompatible::new(&url, None).unwrap();
    let mut events = provider.stream(request(), CancellationToken::new());
    assert!(matches!(
        events.next().await,
        Some(Ok(ModelEvent::TextDelta(_)))
    ));
    tokio::time::pause();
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

async fn serve(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}/v1/")
}

fn request() -> ModelRequest {
    ModelRequest {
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
            temperature: None,
            top_p: None,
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
            tool_call_id: "call_b".into(),
            content: "result B".into(),
        }),
        Message::Tool(ToolResult {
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
