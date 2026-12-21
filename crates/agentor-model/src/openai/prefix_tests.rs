use super::{responses, wire};
use crate::{Message, ModelProvider, ModelRequest, ToolDefinition};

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
        }),
    ];
    let mut request = ModelRequest {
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
            serde_json::to_vec(&wire::Request::chat(request, false, false, false, None)).unwrap(),
            serde_json::to_vec(&state.body(request).unwrap()).unwrap(),
        ]
    };
    let mut request = ModelRequest {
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
