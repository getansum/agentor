use super::{responses, wire};
use crate::{Message, ModelRequest, ToolDefinition};

#[test]
fn appending_history_keeps_everything_before_the_closing_array() {
    let state = responses::State::default();
    let encode = |request: &ModelRequest| {
        [
            serde_json::to_vec(&wire::Request::chat(request, false)).unwrap(),
            serde_json::to_vec(&state.body(request)).unwrap(),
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
