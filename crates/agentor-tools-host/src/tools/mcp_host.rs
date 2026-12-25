use super::{Dispatcher, ToolHostError, mcp_available};
use crate::text_generation::{TextRequest, generate};
use agentor_executor::permissions::PermissionRequests;
use agentor_mcp::{Host, McpClient};
use agentor_model::{CancellationToken, GenerationOptions, ModelProvider};
use agentor_protocol::{PermissionOperation, PermissionResponse};
use serde_json::{Value, json};
use std::sync::Arc;

impl Dispatcher {
    pub async fn manage_mcp(&mut self, command: &str) -> Result<Value, ToolHostError> {
        if self.local_only || !mcp_available(self.policy) {
            return Err(ToolHostError::McpUnavailable);
        }
        let client = self.mcp.as_mut().ok_or(ToolHostError::McpUnavailable)?;
        client.set_interactive(self.permissions.is_some());
        Ok(client.manage(command).await?)
    }
}

/// Bind sampling to a single tool-free request, without session history or instructions.
pub(super) async fn answer(
    event: Host,
    progress: &tokio::sync::watch::Sender<String>,
    queue: &PermissionRequests,
    sampling: Option<&(Arc<dyn ModelProvider>, String)>,
    token: &CancellationToken,
) {
    match event {
        Host::Progress(text) => {
            let _ = progress.send(text);
        }
        Host::Sample {
            server,
            request,
            mut reply,
        } => {
            let Some((provider, model)) = sampling else {
                return;
            };
            let op = PermissionOperation::McpSampling {
                server,
                request: request.to_string(),
            };
            let run = async {
                if !matches!(
                    queue.mcp_response(op, token).await,
                    Ok(PermissionResponse::Approve)
                ) {
                    return None;
                }
                let req = TextRequest {
                    model: model.clone(),
                    instructions: request["systemPrompt"].as_str().map(str::to_owned),
                    prompt: request["messages"].to_string(),
                    generation: GenerationOptions {
                        max_output_tokens: request["maxTokens"]
                            .as_u64()
                            .and_then(|v| v.try_into().ok()),
                        temperature: request["temperature"].as_f64().map(|v| v as f32),
                        ..GenerationOptions::default()
                    },
                    max_response_bytes: usize::MAX,
                };
                generate(provider.as_ref(), req, token).await.ok()
            };
            if let Some(text) = tokio::select! {_=reply.closed()=>None,result=run=>result} {
                let _=reply.send(json!({"model":model,"role":"assistant","content":{"type":"text","text":text},"stopReason":"endTurn"}));
            }
        }
        Host::Elicit {
            server,
            request,
            mut reply,
        } => {
            let op = PermissionOperation::McpInput {
                server,
                request: request.to_string(),
            };
            let result = tokio::select! {_=reply.closed()=>return,result=queue.mcp_response(op,token)=>result};
            let response = match result {
                Ok(PermissionResponse::Approve) if request["mode"] == "url" => {
                    json!({"action":"accept"})
                }
                Ok(PermissionResponse::Input(line)) if request["mode"] != "url" => {
                    let Ok(Value::Object(fields)) = serde_json::from_str(&line) else {
                        return;
                    };
                    let schema = &request["requestedSchema"];
                    if fields
                        .keys()
                        .any(|key| schema["properties"].get(key).is_none())
                        || schema["required"].as_array().is_some_and(|keys| {
                            keys.iter()
                                .any(|k| !fields.contains_key(k.as_str().unwrap_or_default()))
                        })
                    {
                        return;
                    }
                    json!({"action":"accept","content":fields})
                }
                _ => json!({"action":"decline"}),
            };
            let _ = reply.send(response);
        }
    }
}

/// Match the server locally first. Ordinary searches never start unrelated processes.
pub(super) async fn search(
    client: &mut McpClient,
    query: &str,
    data: &mut Value,
    names: &mut Vec<String>,
) {
    let query = query.to_lowercase();
    let words = query
        .split([' ', '.', ':'])
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>();
    let servers = client
        .servers()
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let mut found = Vec::new();
    for id in servers {
        let key = id.to_lowercase();
        let matches = |w: &&str| key == *w || key.split(['-', '_']).any(|s| s == *w);
        if !words.iter().any(matches) {
            continue;
        }
        let terms = words
            .iter()
            .filter(|w| !matches(w) && **w != "mcp")
            .collect::<Vec<_>>();
        match client.index(&id).await {
            Ok(entries) => {
                for entry in entries {
                    let tool = entry["tool"].as_str().unwrap_or_default();
                    let haystack = format!("{tool} {}", entry["description"]).to_lowercase();
                    if terms.iter().all(|word| haystack.contains(**word)) {
                        found.push(entry)
                    }
                }
            }
            Err(e) => data["mcp_errors"][&id] = e.diagnostic("mcp_tools"),
        }
    }
    if !found.is_empty() {
        data["mcp"] = Value::Array(found);
        if !names.iter().any(|n| n == "mcp_call") {
            names.push("mcp_call".into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_model::{
        AssistantMessage, FinishReason, ModelEvent, ModelRequest, ModelResponse, ModelStream,
    };

    struct Sampler;
    impl ModelProvider for Sampler {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            assert!(request.tools.is_empty() && request.images.is_empty());
            assert_eq!(request.messages.len(), 1);
            assert_eq!(request.generation.max_output_tokens, Some(17));
            Box::pin(futures_util::stream::once(async {
                Ok(ModelEvent::Completed(ModelResponse {
                    message: AssistantMessage {
                        content: Some("sample".into()),
                        tool_calls: vec![],
                        continuation: None,
                    },
                    finish_reason: FinishReason::Stop,
                    usage: None,
                }))
            }))
        }
    }

    #[tokio::test]
    async fn mcp_sampling_requires_a_fresh_decision_and_does_not_inherit_tools()
    -> Result<(), Box<dyn std::error::Error>> {
        let queue = PermissionRequests::default();
        let token = CancellationToken::new();
        let progress = tokio::sync::watch::channel(String::new()).0;
        let sampler = (
            Arc::new(Sampler) as Arc<dyn ModelProvider>,
            "fixture".to_owned(),
        );
        for approve in [false, true] {
            let mut pending = queue.subscribe();
            let (reply, rx) = tokio::sync::oneshot::channel();
            let event = Host::Sample {
                server: "fixture".into(),
                request: json!({"messages":[],"maxTokens":17}),
                reply,
            };
            let decide = async {
                let requests = pending.changed().await.ok_or("queue closed")?;
                let request = requests.first().ok_or("missing decision")?;
                assert!(matches!(
                    request.operation,
                    PermissionOperation::McpSampling { .. }
                ));
                queue.resolve(
                    request.id,
                    if approve {
                        PermissionResponse::Approve
                    } else {
                        PermissionResponse::Deny
                    },
                )?;
                Ok::<_, Box<dyn std::error::Error>>(())
            };
            let ((), decision) = tokio::join!(
                answer(event, &progress, &queue, Some(&sampler), &token),
                decide
            );
            decision?;
            if approve {
                assert_eq!(rx.await?["content"]["text"], "sample")
            } else {
                assert!(rx.await.is_err())
            }
        }
        Ok(())
    }
}
