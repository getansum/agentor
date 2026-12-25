//! Stateless Responses requests. The opaque reasoning that preceded a tool request
//! travels with the conversation as a [`Continuation`]: the session journals it next
//! to the assistant message and sends it back, so it survives a restart and has no
//! limit of its own. It never becomes part of the portable transcript.
use crate::{
    AssistantMessage, CancellationToken, Continuation, FinishReason, Message, ModelError,
    ModelEvent, ModelRequest, ModelResponse, TokenUsage, ToolCall,
};
use eventsource_stream::Eventsource;
use futures_util::{StreamExt, stream::BoxStream};
use serde_json::{Value, json};
use std::collections::HashSet;

/// Kind of the [`Continuation`] entries written by Responses connections: the output
/// items of one assistant message, reasoning included, as the provider expects them back.
const KIND: &str = "openai-responses/items/v1";

/// The output items stored for `model`, or `None` when the entry belongs to another
/// adapter or model.
fn stored<'a>(entry: &'a Continuation, model: &str) -> Option<&'a [Value]> {
    (entry.kind == KIND && entry.state["model"].as_str() == Some(model))
        .then(|| entry.state["items"].as_array().map(Vec::as_slice))
        .flatten()
}

/// Size of the reasoning among the stored items. Text and calls repeat the message.
pub(super) fn replayed_bytes(entry: &Continuation, model: &str) -> u64 {
    stored(entry, model)
        .into_iter()
        .flatten()
        .filter(|item| item["type"] == "reasoning")
        .map(|item| super::decrypted_bytes(&item["encrypted_content"]))
        .sum()
}

#[derive(Clone, Copy, Default)]
pub(super) struct State {
    /// Fail an unfinished tool chain whose provider state the conversation lost.
    pub(super) require_live: bool,
    /// Ask for reasoning summaries, so a long reasoning phase streams progress.
    pub(super) summaries: bool,
}

#[derive(serde::Serialize)]
pub(super) struct Reasoning {
    effort: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'static str>,
}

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
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<Reasoning>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<&'a str>,
    tools: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<&'a str>,
    input: Vec<Value>,
}

impl<'a> Request<'a> {
    pub(super) fn with_cache_key(mut self, key: Option<&'a str>) -> Self {
        self.prompt_cache_key = key;
        self
    }
}

impl State {
    pub fn body<'a>(&self, request: &'a ModelRequest) -> Result<Request<'a>, ModelError> {
        let active_start = request
            .messages
            .iter()
            .rposition(|m| matches!(m, Message::User { .. } | Message::UserMedia { .. }))
            .unwrap_or(0);
        let mut input = Vec::new();
        for (index, message) in request.messages.iter().enumerate() {
            match message {
                Message::System { content } => {
                    input.push(json!({"role":"system","content":content}))
                }
                Message::User { content }
                | Message::Steering { content, .. }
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
                    if !a.tool_calls.is_empty() {
                        if let Some(items) = a
                            .continuation
                            .as_deref()
                            .and_then(|entry| stored(entry, &request.model))
                        {
                            input.extend(items.iter().cloned());
                            continue;
                        }
                        if self.require_live && index >= active_start {
                            return Err(ModelError::ContinuationUnavailable);
                        }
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
        Ok(Request {
            model: &request.model,
            stream: true,
            store: false,
            include: ["reasoning.encrypted_content"],
            max_output_tokens: request.generation.max_output_tokens,
            temperature: request.generation.temperature,
            top_p: request.generation.top_p,
            reasoning: request.generation.reasoning_effort.map(|effort| Reasoning {
                effort: effort.as_str(),
                summary: (self.summaries && effort != crate::ReasoningEffort::None)
                    .then_some("auto"),
            }),
            prompt_cache_key: None,
            tools,
            instructions: request.instructions.as_deref(),
            input,
        })
    }

    fn finish(
        &self,
        response: &Value,
        incomplete: bool,
    ) -> Result<(ModelResponse, Vec<Value>), ModelError> {
        let mut calls = Vec::new();
        let mut ids = HashSet::new();
        let mut text = String::new();
        let mut items = Vec::new();
        let mut missing_reasoning = false;
        for item in response["output"]
            .as_array()
            .ok_or(ModelError::InvalidStream)?
        {
            match item["type"].as_str() {
                Some("message") => {
                    for part in item["content"].as_array().ok_or(ModelError::InvalidStream)? {
                        if let Some(s) = part["text"].as_str().or_else(|| part["refusal"].as_str()) {
                            text.push_str(s);
                            items.push(json!({"role":"assistant","content":s}));
                        }
                    }
                }
                Some("reasoning") if item["encrypted_content"].as_str().is_some_and(|s| !s.is_empty()) => items.push(json!({
                    "type":"reasoning", "encrypted_content":item["encrypted_content"], "summary":[]
                })),
                Some("reasoning") => missing_reasoning = true,
                Some("function_call") if !incomplete => {
                    let field = |k: &str| item[k].as_str().filter(|s| !s.is_empty()).ok_or(ModelError::InvalidStream);
                    let id = field("call_id")?;
                    if !ids.insert(id) || item["status"].as_str().is_some_and(|s| s != "completed") {
                        return Err(ModelError::InvalidStream);
                    }
                    items.push(json!({"type":"function_call", "call_id":id, "name":field("name")?, "arguments":field("arguments")?}));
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
        } else if !calls.is_empty() {
            if self.require_live && missing_reasoning {
                return Err(ModelError::ContinuationUnavailable);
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
        Ok((
            ModelResponse {
                message: AssistantMessage {
                    content: (!text.is_empty()).then_some(text),
                    tool_calls: calls,
                    continuation: None,
                },
                finish_reason,
                usage,
            },
            items,
        ))
    }
}

pub(super) fn read<'a>(
    response: impl Future<Output = Result<reqwest::Response, ModelError>> + Send + 'a,
    state: &'a State,
    model: &'a str,
    token: CancellationToken,
    activity: super::retry::Activity,
) -> BoxStream<'a, Result<Option<ModelEvent>, ModelError>> {
    Box::pin(async_stream::try_stream! {
        let response=tokio::select!{biased;()=token.cancelled()=>Err(ModelError::Cancelled),response=response=>response}?;
        let mut events=response.bytes_stream().inspect(move |chunk| if chunk.is_ok() { activity.touch(); }).eventsource();
        let mut published=String::new();
        loop {
            let frame=tokio::select!{biased;()=token.cancelled()=>Err(ModelError::Cancelled),frame=events.next()=>frame.ok_or(ModelError::Interrupted)}?;
            let frame=frame.map_err(|_|ModelError::Interrupted)?;
            agentor_diagnostics::capture(agentor_diagnostics::ArtifactKind::StreamChunk, || frame.data.as_bytes().to_vec());
            if frame.data.trim().is_empty()||frame.event=="ping"{continue;}
            let data:Value=serde_json::from_str(&frame.data).map_err(|_|ModelError::InvalidStream)?;
            match data["type"].as_str(){
                Some("response.output_text.delta"|"response.refusal.delta")=>{
                    let delta=data["delta"].as_str().ok_or(ModelError::InvalidStream)?;
                    published.push_str(delta);yield Some(ModelEvent::TextDelta(delta.into()));
                },
                // Reasoning summaries are display only; `published` tracks visible text for the prefix check.
                Some("response.reasoning_text.delta"|"response.reasoning_summary_text.delta")=>{
                    let delta=data["delta"].as_str().ok_or(ModelError::InvalidStream)?;
                    yield Some(ModelEvent::ReasoningDelta(delta.into()));
                },
                Some("response.completed"|"response.incomplete")=>{
                    let (response, items)=state.finish(&data["response"],data["type"]=="response.incomplete")?;
                    let suffix=response.message.content.as_deref().unwrap_or_default().strip_prefix(&published).ok_or(ModelError::Diverged)?;
                    if !suffix.is_empty(){yield Some(ModelEvent::TextDelta(suffix.into()));}
                    if !response.message.tool_calls.is_empty() {
                        yield Some(ModelEvent::Continuation(Continuation {
                            kind: KIND.to_owned(),
                            state: json!({ "model": model, "items": items }),
                        }));
                    }
                    yield Some(ModelEvent::Completed(response));return;
                },
                Some("error"|"response.failed")=>{
                    let error=if data["response"]["error"].is_object(){&data["response"]["error"]}else if data["error"].is_object(){&data["error"]}else{&data};
                    Err(serde_json::from_value::<super::wire::ProviderError>(error.clone()).map_or(ModelError::Provider,|e|e.kind(false, false)))?;
                },
                _=>yield None,
            }
        }
    })
}
