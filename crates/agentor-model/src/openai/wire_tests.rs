use super::{thinking, wire};
use crate::{
    AssistantMessage, Continuation, Message, ModelError, ModelRequest, ReasoningEffort,
    ToolDefinition,
};
use std::sync::Arc;

fn glm_request(model: &str) -> ModelRequest {
    ModelRequest {
        cache_key: None,
        model: model.into(),
        instructions: None,
        images: Default::default(),
        tools: vec![ToolDefinition {
            name: "read".into(),
            description: None,
            parameters: Default::default(),
        }],
        generation: Default::default(),
        messages: vec![Message::User {
            content: "test".into(),
        }],
    }
}

/// The GLM dialect enables thinking and streams tool arguments for glm-5
/// models. Without a complete set of stored reasoning it asks Z.ai to drop
/// earlier thinking; the DeepSeek dialect stays untouched.
#[test]
fn glm_dialect_enables_thinking_and_streams_tools_for_glm5_only() {
    let encode = |model: &str, thinking| {
        serde_json::to_value(wire::Request::chat(
            &glm_request(model),
            false,
            false,
            thinking,
            true,
            None,
        ))
        .unwrap()
    };
    let glm = encode("glm-5.4", Some(wire::Thinking::Glm));
    assert_eq!(
        glm["thinking"],
        serde_json::json!({"type": "enabled", "clear_thinking": true})
    );
    assert_eq!(glm["tool_stream"], true);
    let flash = encode("glm-5.3-flash", Some(wire::Thinking::Glm));
    assert_eq!(flash["tool_stream"], true);
    // Tool streaming is documented for glm-5 models only.
    let older = encode("glm-4.7", Some(wire::Thinking::Glm));
    assert!(older.get("tool_stream").is_none());
    // The DeepSeek dialect keeps its own parameter and never streams tool calls.
    let deepseek = encode("fixture-model", Some(wire::Thinking::DeepSeek));
    assert_eq!(
        deepseek["thinking"],
        serde_json::json!({"type": "disabled"})
    );
    assert!(deepseek.get("tool_stream").is_none());
    // Effort filtering is unchanged: GLM sends the level, DeepSeek drops `none`.
    let mut request = glm_request("glm-5.4");
    request.generation.reasoning_effort = Some(ReasoningEffort::None);
    let glm_none = serde_json::to_value(wire::Request::chat(
        &request,
        false,
        false,
        Some(wire::Thinking::Glm),
        true,
        None,
    ))
    .unwrap();
    assert_eq!(glm_none["reasoning_effort"], "none");
    let deepseek_none = serde_json::to_value(wire::Request::chat(
        &request,
        false,
        false,
        Some(wire::Thinking::DeepSeek),
        false,
        None,
    ))
    .unwrap();
    assert!(deepseek_none.get("reasoning_effort").is_none());
}

/// Preserved Thinking needs every earlier reasoning block. The adapter sends
/// the stored set only when it covers the whole history and otherwise asks
/// Z.ai to drop earlier thinking instead of sending an incomplete set.
#[test]
fn glm_keeps_earlier_thinking_in_context_only_as_a_complete_set() {
    let answer = |model: &str, reasoning: &str| {
        Message::Assistant(AssistantMessage {
            content: Some("earlier".into()),
            tool_calls: Vec::new(),
            continuation: Some(Arc::new(Continuation {
                kind: thinking::KIND.to_owned(),
                state: serde_json::json!({"model": model, "reasoning": reasoning}),
            })),
        })
    };
    let history = |messages: Vec<Message>| ModelRequest {
        messages,
        ..glm_request("glm-5.4")
    };
    let user = || Message::User {
        content: "start".into(),
    };
    let glm = |request: &ModelRequest| {
        let replay = thinking::Mode::lenient().resolve(request).unwrap();
        serde_json::to_value(wire::Request::chat(
            request,
            false,
            false,
            Some(wire::Thinking::Glm),
            true,
            Some(&replay),
        ))
        .unwrap()
    };

    // A live conversation: every assistant message carries its reasoning.
    let live = history(vec![user(), answer("glm-5.4", "planned")]);
    let kept = glm(&live);
    assert_eq!(kept["thinking"], serde_json::json!({"type": "enabled"}));
    assert_eq!(kept["messages"][1]["reasoning_content"], "planned");

    // Reasoning of another model is not this conversation's: it is neither
    // replayed nor counted toward a complete set.
    let other = history(vec![user(), answer("glm-5.3", "elsewhere")]);
    let replay = thinking::Mode::lenient().resolve(&other).unwrap();
    assert!(!replay.is_complete());
    assert!(replay.get(1).is_none());

    // A history with an answer from elsewhere has no complete set.
    let restored = AssistantMessage {
        content: Some("restored".into()),
        tool_calls: Vec::new(),
        continuation: None,
    };
    let mixed = history(vec![
        user(),
        answer("glm-5.4", "planned"),
        Message::Assistant(restored),
    ]);
    let dropped = glm(&mixed);
    assert_eq!(
        dropped["thinking"],
        serde_json::json!({"type": "enabled", "clear_thinking": true})
    );
    for message in dropped["messages"].as_array().unwrap() {
        assert!(message.get("reasoning_content").is_none());
    }

    // DeepSeek has no such switch and still receives whatever is stored.
    let replay = thinking::Mode::lenient().resolve(&mixed).unwrap();
    let partial = serde_json::to_value(wire::Request::chat(
        &mixed,
        false,
        false,
        Some(wire::Thinking::DeepSeek),
        false,
        Some(&replay),
    ))
    .unwrap();
    assert_eq!(partial["thinking"], serde_json::json!({"type": "enabled"}));
    assert_eq!(partial["messages"][1]["reasoning_content"], "planned");
    assert!(partial["messages"][2].get("reasoning_content").is_none());
}

/// Z.ai sends a business code as a string next to the HTTP status, and the
/// status alone misreads it: the code wins. Other hosts keep the status verdict.
#[tokio::test]
async fn zai_business_codes_win_over_the_http_status() {
    use axum::http::StatusCode;
    let error = |status: StatusCode, code: &str, zai: bool| {
        let body = format!(r#"{{"error":{{"code":"{code}","message":"fixture"}}}}"#);
        let response = axum::http::Response::builder()
            .status(status)
            .body(body)
            .unwrap();
        super::http_error(reqwest::Response::from(response), false, zai)
    };
    for (status, code, expected) in [
        (
            StatusCode::BAD_REQUEST,
            "1261",
            ModelError::ContextLengthExceeded,
        ),
        (
            StatusCode::TOO_MANY_REQUESTS,
            "1113",
            ModelError::QuotaExceeded,
        ),
        (
            StatusCode::TOO_MANY_REQUESTS,
            "1308",
            ModelError::SubscriptionLimitReached,
        ),
        (
            StatusCode::TOO_MANY_REQUESTS,
            "1310",
            ModelError::SubscriptionLimitReached,
        ),
        (
            StatusCode::TOO_MANY_REQUESTS,
            "1321",
            ModelError::SubscriptionLimitReached,
        ),
        (StatusCode::UNAUTHORIZED, "1000", ModelError::Authentication),
        (StatusCode::UNAUTHORIZED, "1003", ModelError::Authentication),
    ] {
        assert_eq!(error(status, code, true).await, expected, "{code}");
        // Elsewhere the same body is read by its HTTP status.
        let by_status = match status {
            StatusCode::BAD_REQUEST => ModelError::InvalidRequest,
            StatusCode::TOO_MANY_REQUESTS => ModelError::RateLimited,
            _ => ModelError::HttpStatus(status.as_u16()),
        };
        assert_eq!(error(status, code, false).await, by_status, "{code}");
    }
    // Ordinary rate limits and overload keep the retriable 429 verdict.
    for code in ["1302", "1305"] {
        assert_eq!(
            error(StatusCode::TOO_MANY_REQUESTS, code, true).await,
            ModelError::RateLimited,
            "{code}"
        );
    }
}

/// A connection may name the field of the output cap and drop `stream_options`
/// for servers that know only one field or reject unknown ones.
#[test]
fn connection_overrides_the_output_limit_field_and_stream_usage() {
    let mut request = glm_request("fixture");
    request.generation.max_output_tokens = Some(64);
    let encode = |field, usage| {
        serde_json::to_value(
            wire::Request::chat(&request, false, false, None, false, None)
                .with_output_limit_field(field)
                .with_stream_usage(usage),
        )
        .unwrap()
    };
    let default = encode(None, true);
    assert_eq!(default["max_completion_tokens"], 64);
    assert!(default.get("max_tokens").is_none());
    assert_eq!(default["stream_options"]["include_usage"], true);

    let legacy = encode(Some(crate::OutputLimitField::MaxTokens), false);
    assert_eq!(legacy["max_tokens"], 64);
    assert!(legacy.get("max_completion_tokens").is_none());
    assert!(legacy.get("stream_options").is_none());
}

/// OpenRouter receives the reasoning blocks of an earlier answer back with the
/// assistant message they came with; other endpoints never see them.
#[test]
fn openrouter_replays_stored_reasoning_details() {
    let mut details = super::reasoning_details::Details::default();
    details
        .extend(vec![
            serde_json::json!({"type":"reasoning.encrypted","index":0,"data":"opaque"}),
        ])
        .unwrap();
    let mut request = glm_request("vendor/model");
    request.messages.push(Message::Assistant(AssistantMessage {
        content: Some("answer".into()),
        tool_calls: Vec::new(),
        continuation: details.into_continuation("vendor/model").map(Arc::new),
    }));
    let encode = |request: &ModelRequest, openrouter| {
        serde_json::to_value(wire::Request::chat(
            request, false, openrouter, None, false, None,
        ))
        .unwrap()
    };
    assert_eq!(
        encode(&request, true)["messages"][1]["reasoning_details"],
        serde_json::json!([{"type":"reasoning.encrypted","index":0,"data":"opaque"}])
    );
    assert!(
        encode(&request, false)["messages"][1]
            .get("reasoning_details")
            .is_none()
    );
    // Blocks of another model stay behind.
    request.model = "vendor/other".into();
    assert!(
        encode(&request, true)["messages"][1]
            .get("reasoning_details")
            .is_none()
    );
}
