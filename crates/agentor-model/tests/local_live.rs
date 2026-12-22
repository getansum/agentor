//! Opt-in contract smoke test against two preconfigured local servers (see docs/providers.md).
#![allow(clippy::unwrap_used, clippy::expect_used)]
use std::{env, num::NonZeroU32, time::Duration};

use agentor_model::{
    CancellationToken, FinishReason, GenerationOptions, LlamaCpp, Message, ModelError, ModelEvent,
    ModelProvider, ModelRequest, ModelResponse, Ollama, StreamExt, ToolDefinition, ToolResult,
};
use serde_json::json;

fn request(model: &str) -> ModelRequest {
    ModelRequest {
        continuations: Vec::new(),
        images: Default::default(),
        model: model.into(),
        instructions: None,
        messages: vec![Message::User {
            content: "Call lookup for alpha and beta as two separate function calls now. Once you get both results, report their values.".into(),
        }],
        tools: vec![ToolDefinition {
            name: "lookup".into(),
            description: Some("Get a value".into()),
            parameters: json!({"type":"object","properties":{"label":{"type":"string"}},"required":["label"]}).as_object().unwrap().clone(),
        }],
        generation: GenerationOptions {
            max_output_tokens: Some(256),
            temperature: Some(0.0),
            ..GenerationOptions::default()
        },
    }
}

async fn complete(provider: &dyn ModelProvider, request: ModelRequest) -> ModelResponse {
    let mut stream = provider.stream(request, CancellationToken::new());
    let mut text = String::new();
    let mut response = None;
    while let Some(event) = stream.next().await {
        assert!(response.is_none(), "event after completion");
        match event.unwrap() {
            ModelEvent::TextDelta(delta) => text.push_str(&delta),
            ModelEvent::Completed(result) => response = Some(result),
            _ => {}
        }
    }
    let response = response.expect("terminal Completed event");
    assert_eq!(
        response.message.content.as_deref().unwrap_or_default(),
        text
    );
    let usage = response.usage.expect("server usage");
    assert!(usage.input_tokens.unwrap_or_default() > 0);
    assert!(usage.output_tokens.unwrap_or_default() > 0);
    response
}

async fn verify(provider: &dyn ModelProvider, restored_provider: &dyn ModelProvider, model: &str) {
    let mut request = request(model);
    let result = complete(provider, request.clone()).await;
    assert_eq!(result.finish_reason, FinishReason::ToolCalls);
    let calls = &result.message.tool_calls;
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0].id, calls[1].id);
    assert_eq!(calls[0].name, "lookup");
    assert_eq!(calls[1].name, "lookup");
    request
        .messages
        .push(Message::Assistant(result.message.clone()));
    for call in calls {
        let text = match call.arguments["label"].as_str().unwrap() {
            "alpha" => "alpha = sapphire",
            "beta" => "beta = copper",
            other => panic!("unexpected label: {other}"),
        };
        request.messages.push(Message::Tool(ToolResult {
            images: vec![],
            tool_call_id: call.id.clone(),
            content: text.into(),
        }));
    }
    request.messages =
        serde_json::from_slice(&serde_json::to_vec(&request.messages).unwrap()).unwrap();
    let result = complete(restored_provider, request.clone()).await;
    let text = result.message.content.unwrap_or_default().to_lowercase();
    assert!(
        text.contains("sapphire") && text.contains("copper"),
        "{text}"
    );
    assert!(result.message.tool_calls.is_empty());

    let token = CancellationToken::new();
    let mut stream = restored_provider.stream(request.clone(), token.clone());
    loop {
        match stream.next().await.expect("response event").unwrap() {
            ModelEvent::TextDelta(_) => break,
            ModelEvent::Completed(_) => panic!("no text delta before completion"),
            _ => {}
        }
    }
    token.cancel();
    assert!(matches!(
        stream.next().await,
        Some(Err(ModelError::Cancelled))
    ));
    assert!(stream.next().await.is_none());

    request.messages = vec![Message::User {
        content: " alpha".repeat(5000),
    }];
    request.tools.clear();
    let mut stream = restored_provider.stream(request, CancellationToken::new());
    loop {
        match stream.next().await.expect("context error") {
            Err(ModelError::ContextWindow(_)) | Err(ModelError::ContextLengthExceeded) => break,
            Ok(ModelEvent::Waiting { .. }) => {}
            Err(other) => panic!("expected context error, got {other}"),
            Ok(_) => panic!("server accepted an oversized prompt"),
        }
    }
    assert!(stream.next().await.is_none());
}

#[tokio::test]
#[ignore = "requires local Ollama and llama-server with tool-capable models"]
async fn local_servers() {
    tokio::time::timeout(Duration::from_secs(180), async {
        let ollama_url = env::var("AGENTOR_TEST_OLLAMA_URL").unwrap();
        let ollama_model =
            env::var("AGENTOR_TEST_OLLAMA_MODEL").unwrap_or_else(|_| "qwen2.5:7b".into());
        let llama_url = env::var("AGENTOR_TEST_LLAMA_URL").unwrap();
        let llama_model = env::var("AGENTOR_TEST_LLAMA_MODEL").unwrap_or_else(|_| "local".into());
        let ollama = || {
            Ollama::new(&ollama_url, None)
                .unwrap()
                .with_context_window(NonZeroU32::new(2048))
        };
        let llama = || LlamaCpp::new(&llama_url, None).unwrap();
        assert!(
            ollama()
                .list_models()
                .await
                .unwrap()
                .contains_key(&ollama_model)
        );
        verify(&ollama(), &ollama(), &ollama_model).await;
        assert!(
            llama()
                .list_models()
                .await
                .unwrap()
                .contains_key(&llama_model)
        );
        verify(&llama(), &llama(), &llama_model).await;
    })
    .await
    .unwrap();
}
