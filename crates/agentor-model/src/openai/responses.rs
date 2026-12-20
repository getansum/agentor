//! Stateless Responses requests. Keep opaque reasoning only on this connection,
//! paired with the tool calls it preceded. Never put it in the portable journal.
use crate::{
    AssistantMessage, CancellationToken, FinishReason, Message, ModelError, ModelEvent,
    ModelRequest, ModelResponse, TokenUsage, ToolCall,
};
use eventsource_stream::Eventsource;
use futures_util::{StreamExt, stream::BoxStream};
use serde_json::{Value, json};
use std::{
    collections::{HashSet, VecDeque},
    sync::{Arc, Mutex},
};

type ReasoningHistory = VecDeque<(String, Vec<Value>)>;
#[derive(Clone, Default)]
pub(super) struct State(Arc<Mutex<ReasoningHistory>>);

// A struct rather than a JSON map keeps growing input last regardless of map ordering.
#[derive(serde::Serialize)]
pub(super) struct Request<'a> {
    model: &'a str,
    stream: bool,
    store: bool,
    include: [&'static str; 1],
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f32>,
    tools: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<&'a str>,
    input: Vec<Value>,
}

impl State {
    pub fn body<'a>(&self, request: &'a ModelRequest) -> Request<'a> {
        let mut input = Vec::new();
        for (index, message) in request.messages.iter().enumerate() {
            match message {
                Message::System { content } => {
                    input.push(json!({"role":"system","content":content}))
                }
                Message::User { content }
                | Message::Steering { content }
                | Message::UserMedia { content, .. } => {
                    if let Some(images) = request.images.get(&index) {
                        let mut parts = vec![json!({"type":"input_text","text":content})];
                        parts.extend(
                            images
                                .iter()
                                .map(|url| json!({"type":"input_image","image_url":url})),
                        );
                        input.push(json!({"role":"user","content":parts}));
                    } else {
                        input.push(json!({"role":"user","content":content}));
                    }
                }
                Message::Tool(result) => {
                    let output = if let Some(images) = request.images.get(&index) {
                        let mut parts = vec![json!({"type":"input_text","text":result.content})];
                        parts.extend(
                            images
                                .iter()
                                .map(|url| json!({"type":"input_image","image_url":url})),
                        );
                        Value::Array(parts)
                    } else {
                        json!(result.content)
                    };
                    input.push(json!({"type":"function_call_output", "call_id":result.tool_call_id, "output":output}));
                }
                Message::Assistant(a) => {
                    if let Some(call) = a.tool_calls.first()
                        && let Ok(history) = self.0.lock()
                        && let Some((_, items)) = history.iter().find(|(id, _)| *id == call.id)
                    {
                        input.extend(items.iter().cloned());
                    }
                    if let Some(text) = &a.content
                        && !text.is_empty()
                    {
                        input.push(json!({"role":"assistant","content":text}));
                    }
                    for call in &a.tool_calls {
                        input.push(json!({
                            "type":"function_call", "call_id":call.id, "name":call.name,
                            "arguments":json!(call.arguments).to_string()
                        }));
                    }
                }
            }
        }
        let tools: Vec<_> = request.tools.iter().map(|t| json!({
            "type":"function", "name":t.name, "description":t.description.as_deref().unwrap_or_default(),
            "parameters":t.parameters, "strict":false
        })).collect();
        Request {
            model: &request.model,
            stream: true,
            store: false,
            include: ["reasoning.encrypted_content"],
            max_output_tokens: request.generation.max_output_tokens,
            temperature: request.generation.temperature,
            top_p: request.generation.top_p,
            tools,
            instructions: request.instructions.as_deref(),
            input,
        }
    }

    fn finish(&self, response: &Value, incomplete: bool) -> Result<ModelResponse, ModelError> {
        let mut calls = Vec::new();
        let mut ids = HashSet::new();
        let mut text = String::new();
        let mut reasoning = Vec::new();
        for item in response["output"]
            .as_array()
            .ok_or(ModelError::InvalidStream)?
        {
            match item["type"].as_str() {
                Some("message") => {
                    for part in item["content"].as_array().ok_or(ModelError::InvalidStream)? {
                        if let Some(s) = part["text"].as_str().or_else(|| part["refusal"].as_str()) {
                            text.push_str(s);
                        }
                    }
                }
                Some("reasoning") if item["encrypted_content"].is_string() => reasoning.push(json!({
                    "type":"reasoning", "encrypted_content":item["encrypted_content"], "summary":[]
                })),
                Some("function_call") if !incomplete => {
                    let field = |k: &str| item[k].as_str().filter(|s| !s.is_empty()).ok_or(ModelError::InvalidStream);
                    let id = field("call_id")?;
                    if !ids.insert(id) || item["status"].as_str().is_some_and(|s| s != "completed") {
                        return Err(ModelError::InvalidStream);
                    }
                    calls.push(ToolCall {
                        id: id.into(), name: field("name")?.into(),
                        arguments: serde_json::from_str(field("arguments")?).map_err(|_| ModelError::InvalidStream)?,
                    });
                }
                _=>{}
            }
        }
        let finish_reason = if incomplete {
            if response["incomplete_details"]["reason"] == "content_filter" {
                FinishReason::ContentFilter
            } else {
                FinishReason::Length
            }
        } else if let Some(call) = calls.first() {
            if !reasoning.is_empty()
                && let Ok(mut history) = self.0.lock()
            {
                history.push_front((call.id.clone(), reasoning));
                history.truncate(16);
            }
            FinishReason::ToolCalls
        } else if text.is_empty() {
            return Err(ModelError::InvalidStream);
        } else {
            FinishReason::Stop
        };
        let u = &response["usage"];
        let usage = u.is_object().then(|| TokenUsage {
            input_tokens: u["input_tokens"].as_u64(),
            output_tokens: u["output_tokens"].as_u64(),
            total_tokens: u["total_tokens"].as_u64(),
            cached_input_tokens: u["input_tokens_details"]["cached_tokens"].as_u64(),
            cost_microusd: None,
        });
        Ok(ModelResponse {
            message: AssistantMessage {
                content: (!text.is_empty()).then_some(text),
                tool_calls: calls,
            },
            finish_reason,
            usage,
        })
    }
}

pub(super) fn read<'a>(
    response: impl Future<Output = Result<reqwest::Response, ModelError>> + Send + 'a,
    state: &'a State,
    token: CancellationToken,
) -> BoxStream<'a, Result<Option<ModelEvent>, ModelError>> {
    Box::pin(async_stream::try_stream! {
        let response=tokio::select!{biased;()=token.cancelled()=>Err(ModelError::Cancelled),response=response=>response}?;
        let mut events=response.bytes_stream().eventsource();
        let mut published=String::new();
        loop {
            let frame=tokio::select!{biased;()=token.cancelled()=>Err(ModelError::Cancelled),frame=events.next()=>frame.ok_or(ModelError::Interrupted)}?;
            let frame=frame.map_err(|_|ModelError::Interrupted)?;
            if frame.data.trim().is_empty()||frame.event=="ping"{continue;}
            let data:Value=serde_json::from_str(&frame.data).map_err(|_|ModelError::InvalidStream)?;
            match data["type"].as_str(){
                Some("response.output_text.delta"|"response.refusal.delta")=>{
                    let delta=data["delta"].as_str().ok_or(ModelError::InvalidStream)?;
                    published.push_str(delta);yield Some(ModelEvent::TextDelta(delta.into()));
                },
                Some("response.completed"|"response.incomplete")=>{
                    let response=state.finish(&data["response"],data["type"]=="response.incomplete")?;
                    let suffix=response.message.content.as_deref().unwrap_or_default().strip_prefix(&published).ok_or(ModelError::Diverged)?;
                    if !suffix.is_empty(){yield Some(ModelEvent::TextDelta(suffix.into()));}
                    yield Some(ModelEvent::Completed(response));return;
                },
                Some("error"|"response.failed")=>{
                    let error=if data["response"]["error"].is_object(){&data["response"]["error"]}else if data["error"].is_object(){&data["error"]}else{&data};
                    Err(serde_json::from_value::<super::wire::ProviderError>(error.clone()).map_or(ModelError::Provider,|e|e.kind(false)))?;
                },
                _=>yield None,
            }
        }
    })
}
