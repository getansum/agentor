use super::{responses, wire};
use crate::{Message, ModelProvider, ModelRequest, ReasoningEffort, ToolDefinition};

/// Z.ai accepts only low/high/max on GLM-5.4/5.3 and maps or ignores the rest;
/// `none` must not be offered there, while other compatible hosts keep every level.
#[test]
fn zai_hosts_offer_only_the_reasoning_levels_the_api_accepts() {
    use ReasoningEffort::*;
    let zai = reqwest::Url::parse("https://api.z.ai/api/coding/paas/v4").unwrap();
    let other = reqwest::Url::parse("https://example.invalid/v1").unwrap();
    for effort in [None, Minimal, Low, Medium, High, Xhigh, Max] {
        assert_eq!(
            super::OpenAiCompatible::accepts_reasoning_effort(&zai, false, false, effort),
            matches!(effort, Low | High | Max),
            "{effort:?}"
        );
        assert!(super::OpenAiCompatible::accepts_reasoning_effort(
            &other, false, false, effort
        ));
    }
    // Responses protocol is not Z.ai's path; the restriction is Chat Completions only.
    assert!(super::OpenAiCompatible::accepts_reasoning_effort(
        &zai, true, false, None
    ));
    // A DeepSeek contract configured on a Z.ai host must not re-enable `none`.
    assert!(!super::OpenAiCompatible::accepts_reasoning_effort(
        &zai, false, true, None
    ));
    // Host detection: official hosts only; credentials, ports and look-alikes do not count.
    for (url, expected) in [
        ("https://api.z.ai/api/coding/paas/v4", true),
        ("https://open.bigmodel.cn/api/paas/v4", false),
        ("https://api.z.ai.example.invalid/v1", false),
        ("https://user@api.z.ai:443/v1", true),
        ("not a url", false),
    ] {
        assert_eq!(super::OpenAiCompatible::is_zai(url), expected, "{url}");
    }
}

/// Official DeepSeek hosts replay reasoning automatically; look-alikes do not count.
#[test]
fn deepseek_hosts_are_detected_for_automatic_reasoning_replay() {
    for (url, expected) in [
        ("https://api.deepseek.com/v1", true),
        ("https://api.deepseek.com", true),
        ("https://api.deepseek.com.evil.test/v1", false),
        ("https://deepseek.example.invalid/v1", false),
        ("not a url", false),
    ] {
        assert_eq!(super::OpenAiCompatible::is_deepseek(url), expected, "{url}");
    }
}

#[test]
fn zai_uses_documented_max_tokens_without_changing_effort() {
    let mut request = ModelRequest {
        cache_key: None,
        model: "glm-5.4".into(),
        instructions: None,
        images: Default::default(),
        tools: vec![],
        generation: Default::default(),
        messages: vec![Message::User {
            content: "test".into(),
        }],
    };
    request.generation.max_output_tokens = Some(64);
    request.generation.reasoning_effort = Some(ReasoningEffort::High);
    let zai = serde_json::to_value(wire::Request::chat(
        &request, false, false, None, true, None,
    ))
    .unwrap();
    let other = serde_json::to_value(wire::Request::chat(
        &request, false, false, None, false, None,
    ))
    .unwrap();
    assert_eq!(zai["max_tokens"], 64);
    assert!(zai.get("max_completion_tokens").is_none());
    assert_eq!(other["max_completion_tokens"], 64);
    assert_eq!(zai["reasoning_effort"], "high");
    request.generation.max_output_tokens = None;
    request.generation.reasoning_effort = None;
    let zai = serde_json::to_value(wire::Request::chat(
        &request, false, false, None, true, None,
    ))
    .unwrap();
    assert!(zai.get("max_tokens").is_none());
    assert!(zai.get("reasoning_effort").is_none());
}

#[test]
fn responses_keeps_history_prefix_when_late_system_state_changes() {
    let adapter = super::OpenAiCompatible::new("https://fixture.invalid/v1", None).unwrap();
    assert!(!adapter.supports_late_system_messages());
    assert!(adapter.responses().supports_late_system_messages());
    let state = responses::State::default();
    let history = vec![
        Message::User {
            content: "Earlier request".into(),
        },
        Message::Assistant(crate::AssistantMessage {
            content: Some("Earlier answer".into()),
            tool_calls: vec![],
            continuation: None,
        }),
    ];
    let mut request = ModelRequest {
        cache_key: None,
        model: "fixture".into(),
        instructions: Some("Trusted baseline".into()),
        images: Default::default(),
        tools: vec![],
        generation: Default::default(),
        messages: history.clone(),
    };
    let baseline = serde_json::to_vec(&state.body(&request).unwrap()).unwrap();
    let prefix = baseline.strip_suffix(b"]}").unwrap();
    for status in [
        Some("Team inbox: 1 unread"),
        Some("Team inbox: 2 unread"),
        None,
    ] {
        request.messages.clone_from(&history);
        if let Some(content) = status {
            request.messages.push(Message::System {
                content: content.into(),
            });
        }
        request.messages.push(Message::User {
            content: "Current request".into(),
        });
        let encoded = serde_json::to_vec(&state.body(&request).unwrap()).unwrap();
        assert!(encoded.starts_with(prefix));
        let body: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(body["instructions"], "Trusted baseline");
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.last().unwrap()["role"], "user");
        if let Some(content) = status {
            assert_eq!(
                input[2],
                serde_json::json!({"role":"system","content": content})
            );
        } else {
            assert_eq!(input.len(), 3);
        }
    }
}

#[test]
fn appending_history_keeps_everything_before_the_closing_array() {
    let state = responses::State::default();
    let encode = |request: &ModelRequest| {
        [
            serde_json::to_vec(&wire::Request::chat(
                request, false, false, None, false, None,
            ))
            .unwrap(),
            serde_json::to_vec(&state.body(request).unwrap()).unwrap(),
        ]
    };
    let mut request = ModelRequest {
        cache_key: None,
        model: "fixture".into(),
        instructions: Some("rules".into()),
        images: Default::default(),
        tools: vec![ToolDefinition {
            name: "read".into(),
            description: None,
            parameters: Default::default(),
        }],
        generation: Default::default(),
        messages: vec![Message::User {
            content: "first".into(),
        }],
    };
    let before = encode(&request);
    request.messages.push(Message::User {
        content: "next".into(),
    });
    for (first, next) in before.iter().zip(encode(&request)) {
        assert!(next.starts_with(first.strip_suffix(b"]}").unwrap()));
    }
}

/// The body `base` receives for `request`.
fn body(base: &str, responses: bool, request: &ModelRequest) -> serde_json::Value {
    let mut adapter = super::OpenAiCompatible::new(base, Some("key")).unwrap();
    if responses {
        adapter = adapter.responses();
    }
    let request = adapter.prepare(request).unwrap().build().unwrap();
    serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap()
}

#[test]
fn cache_routing_fields_reach_only_hosts_that_document_them() {
    let user = |content: &str| Message::User {
        content: content.into(),
    };
    let mut request = ModelRequest {
        cache_key: Some("conversation".into()),
        model: "anthropic/claude-sonnet-5.6".into(),
        instructions: Some("rules".into()),
        images: Default::default(),
        tools: vec![],
        generation: Default::default(),
        messages: vec![user("first"), user("second"), user("third"), user("last")],
    };
    let openai = "https://api.openai.com/v1";
    let openrouter = "https://openrouter.ai/api/v1";
    for (base, responses, field) in [
        (openai, false, Some("prompt_cache_key")),
        (openai, true, Some("prompt_cache_key")),
        (openrouter, false, Some("session_id")),
        (openrouter, true, Some("prompt_cache_key")),
        ("https://fixture.invalid/v1", false, None),
        ("https://fixture.invalid/v1", true, None),
    ] {
        let body = body(base, responses, &request);
        for name in ["prompt_cache_key", "session_id"] {
            let expected = (field == Some(name)).then_some("conversation");
            assert_eq!(
                body.get(name).and_then(|key| key.as_str()),
                expected,
                "{base} responses: {responses} {name}"
            );
        }
    }

    // Claude caches only marked prefixes: the rules and two messages before the last.
    let marked = |request: &ModelRequest| -> Vec<bool> {
        body(openrouter, false, request)["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| message["content"][0]["cache_control"]["type"] == "ephemeral")
            .collect()
    };
    assert_eq!(marked(&request), [true, false, true, true, false]);
    request.model = "openai/gpt-5.6".into();
    assert_eq!(marked(&request), [false; 5]);
}
