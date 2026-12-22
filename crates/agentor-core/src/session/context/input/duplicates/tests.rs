use super::super::Counter;
use super::*;
use agentor_model::{AssistantMessage, ModelRequest, ToolCall, ToolResult};

fn add(messages: &mut Vec<Message>, name: &str, data: Value) {
    let id = format!("call{}", messages.len());
    messages.push(Message::Assistant(AssistantMessage {
        content: None,
        tool_calls: vec![ToolCall {
            id: id.clone(),
            name: name.into(),
            arguments: Default::default(),
        }],
    }));
    messages.push(Message::Tool(ToolResult {
        tool_call_id: id,
        content: data.to_string(),
        images: vec![],
    }));
}

fn command(attempt: u64) -> Value {
    json!({"elapsed_ms":attempt,"diagnostics":{"attempt_id":attempt},"status":"exited","success":false,"exit_code":1,
        "stdout":{"text":"","truncated":false,"reached_eof":true},
        "stderr":{"text":"test failed\n".repeat(128),"truncated":false,"reached_eof":true}})
}

#[test]
fn repeated_outputs_keep_originals_and_last_diagnostics() {
    let envelope = ModelRequest {
        continuations: Vec::new(),
        model: "fixture".into(),
        instructions: None,
        tools: vec![],
        messages: vec![],
        images: Default::default(),
        generation: Default::default(),
    };
    let mut messages = vec![Message::User {
        content: "inspect".into(),
    }];
    for attempt in 1..=3 {
        add(
            &mut messages,
            "grep",
            json!({"lines":[{"text":"match ".repeat(200)}],"truncated":false}),
        );
        add(
            &mut messages,
            "glob",
            json!({"paths":(0..100).map(|i|format!("src/file{i}.rs")).collect::<Vec<_>>(),"truncated":false}),
        );
        add(&mut messages, "shell", command(attempt));
    }
    let original = serde_json::to_vec(&messages).unwrap();
    let counter = Counter::new("fixture");
    let before = counter.required(&envelope, &messages).unwrap();
    let (out, cost) = counter.fit(&envelope, &messages, 128000, 0).unwrap();
    eprintln!("repeat fixture: {before} → {cost} normalized JSON bytes");
    assert!(cost < before / 2);
    assert!(out[13..18] == messages[13..18]);
    let Message::Tool(latest) = &out[18] else {
        panic!("missing latest command result")
    };
    assert!(latest.content.contains(&"test failed\n".repeat(128)));
    assert!(latest.content.contains("\"attempt_id\":3"));
    assert_eq!(messages.len(), out.len());
    for index in [6, 12] {
        let Message::Tool(t) = &out[index] else {
            panic!()
        };
        let v: Value = serde_json::from_str(&t.content).unwrap();
        assert_eq!(v["exit_code"], 1);
        assert_eq!(v["diagnostics"]["attempt_id"], index / 6);
        assert_eq!(v["same_output_as_later_call"], "call17");
    }
    assert_eq!(serde_json::to_vec(&messages).unwrap(), original);
    let restored: Vec<Message> = serde_json::from_slice(&original).unwrap();
    let (again, _) = counter.fit(&envelope, &restored, cost, 0).unwrap();
    assert!(out == again);
    let (small, _) = counter.fit(&envelope, &messages, 512, 0).unwrap();
    assert!(
        !serde_json::to_string(&small)
            .unwrap()
            .contains("same_output_as_later_call")
    );
}

#[test]
fn changed_incomplete_or_unrelated_results_do_not_match() {
    for (field, value) in [
        ("text", json!("other failure".repeat(100))),
        ("truncated", json!(true)),
        ("reached_eof", json!(false)),
    ] {
        let mut messages = vec![];
        let mut changed = command(2);
        changed["stderr"][field] = value;
        add(&mut messages, "exec", command(1));
        add(&mut messages, "exec", changed.clone());
        if field != "text" {
            add(&mut messages, "exec", changed);
        }
        assert!(project(&messages, messages.len() - 2).is_empty());
    }
    let mut messages = vec![];
    add(&mut messages, "exec", command(1));
    add(&mut messages, "exec", command(2));
    assert_eq!(project(&messages, 2).len(), 1);
    let Message::Assistant(a) = &mut messages[2] else {
        panic!()
    };
    a.tool_calls[0]
        .arguments
        .insert("program".into(), json!("other"));
    assert!(project(&messages, 2).is_empty());
}
