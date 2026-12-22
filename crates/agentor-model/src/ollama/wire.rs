use std::{
    collections::{HashMap, HashSet},
    num::NonZeroU32,
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    FinishReason, Message, ModelError, ModelRequest, ReasoningEffort, TokenUsage, ToolDefinition,
};

#[derive(Serialize)]
#[serde(untagged)]
enum Think {
    Enabled(bool),
    Level(&'static str),
}

#[derive(Serialize)]
pub(super) struct Request<'a> {
    model: &'a str,
    stream: bool,
    truncate: bool,
    shift: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    think: Option<Think>,
    options: Options,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<FunctionTool<'a>>,
    messages: Vec<ChatMessage<'a>>,
}

#[derive(Serialize)]
struct Options {
    #[serde(skip_serializing_if = "Option::is_none")]
    num_ctx: Option<NonZeroU32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    num_predict: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f32>,
}

#[derive(Serialize)]
struct FunctionTool<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    function: &'a ToolDefinition,
}

#[derive(Serialize)]
struct ChatMessage<'a> {
    role: &'static str,
    content: &'a str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    images: Vec<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<HistoryCall<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<&'a str>,
}

impl<'a> ChatMessage<'a> {
    fn text(role: &'static str, content: &'a str) -> Self {
        Self {
            role,
            content,
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_name: None,
            tool_call_id: None,
        }
    }
}

#[derive(Serialize)]
struct HistoryCall<'a> {
    id: &'a str,
    function: HistoryFunction<'a>,
}

#[derive(Serialize)]
struct HistoryFunction<'a> {
    index: usize,
    name: &'a str,
    arguments: &'a Map<String, Value>,
}

pub(super) fn encode(
    request: &ModelRequest,
    num_ctx: Option<NonZeroU32>,
) -> Result<Request<'_>, ModelError> {
    let mut messages = Vec::new();
    if let Some(content) = request.instructions.as_deref() {
        messages.push(ChatMessage::text("system", content));
    }
    let mut outstanding = HashMap::new();
    let mut tool_images = Vec::new();
    for (index, message) in request.messages.iter().enumerate() {
        if !matches!(message, Message::Tool(_)) {
            outstanding.clear();
            messages.append(&mut tool_images);
        }
        let images = request
            .images
            .get(&index)
            .map(|urls| {
                urls.iter()
                    .map(|url| image_data(url))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        if !message.image_refs().is_empty() && message.image_refs().len() != images.len() {
            return Err(ModelError::MissingImage);
        }
        let encoded = match message {
            Message::System { content } => ChatMessage::text("system", content),
            Message::User { content } | Message::Steering { content } => {
                ChatMessage::text("user", content)
            }
            Message::UserMedia { content, .. } => ChatMessage {
                images,
                ..ChatMessage::text("user", content)
            },
            Message::Assistant(message) => {
                let mut tool_calls = Vec::new();
                for (index, call) in message.tool_calls.iter().enumerate() {
                    if !valid_atom(&call.id)
                        || !valid_atom(&call.name)
                        || outstanding
                            .insert(call.id.as_str(), call.name.as_str())
                            .is_some()
                    {
                        return Err(ModelError::InvalidRequest);
                    }
                    tool_calls.push(HistoryCall {
                        id: &call.id,
                        function: HistoryFunction {
                            index,
                            name: &call.name,
                            arguments: &call.arguments,
                        },
                    });
                }
                ChatMessage {
                    tool_calls,
                    ..ChatMessage::text("assistant", message.content.as_deref().unwrap_or_default())
                }
            }
            Message::Tool(result) => {
                let name = outstanding
                    .remove(result.tool_call_id.as_str())
                    .ok_or(ModelError::InvalidRequest)?;
                // Keep parallel tool results together. Vision renderers commonly expect images on user messages.
                if !images.is_empty() {
                    tool_images.push(ChatMessage {
                        images,
                        ..ChatMessage::text(
                            "user",
                            "Image output of the preceding tool call batch.",
                        )
                    });
                }
                ChatMessage {
                    tool_name: Some(name),
                    tool_call_id: Some(&result.tool_call_id),
                    ..ChatMessage::text("tool", &result.content)
                }
            }
        };
        messages.push(encoded);
    }
    messages.append(&mut tool_images);
    Ok(Request {
        model: &request.model,
        stream: true,
        truncate: false,
        shift: false,
        think: request
            .generation
            .reasoning_effort
            .map(|effort| match effort {
                ReasoningEffort::None => Think::Enabled(false),
                effort => Think::Level(effort.as_str()),
            }),
        options: Options {
            num_ctx,
            num_predict: request.generation.max_output_tokens,
            temperature: request.generation.temperature,
            top_p: request.generation.top_p,
        },
        tools: request
            .tools
            .iter()
            .map(|function| FunctionTool {
                kind: "function",
                function,
            })
            .collect(),
        messages,
    })
}

fn image_data(url: &str) -> Result<&str, ModelError> {
    let (mime, payload) = url.split_once(";base64,").ok_or(ModelError::MissingImage)?;
    let Some(mime) = mime.strip_prefix("data:image/") else {
        return Err(ModelError::MissingImage);
    };
    let unpadded = payload.trim_end_matches('=');
    if !valid_atom(mime)
        || unpadded.is_empty()
        || !payload.len().is_multiple_of(4)
        || payload.len() - unpadded.len() > 2
        || !unpadded
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
    {
        return Err(ModelError::MissingImage);
    }
    // Do not decode or fetch images; the portable request only supplies resolved data URLs.
    Ok(payload)
}

pub(super) fn valid_atom(value: &str) -> bool {
    !value.is_empty() && !value.chars().any(|c| c.is_whitespace() || c.is_control())
}

pub(super) fn history_ids(request: &ModelRequest) -> HashSet<&str> {
    request
        .messages
        .iter()
        .filter_map(|message| {
            if let Message::Assistant(assistant) = message {
                Some(&assistant.tool_calls)
            } else {
                None
            }
        })
        .flatten()
        .map(|call| call.id.as_str())
        .collect()
}

#[derive(Deserialize)]
pub(super) struct Chunk {
    pub error: Option<String>,
    pub done: Option<bool>,
    pub done_reason: Option<String>,
    pub message: Option<Reply>,
    prompt_eval_count: Option<u64>,
    prompt_eval_cached_count: Option<u64>,
    eval_count: Option<u64>,
}

impl Chunk {
    pub(super) fn usage(&self) -> Option<TokenUsage> {
        let input_tokens = self.prompt_eval_count;
        let output_tokens = self.eval_count;
        let cached_input_tokens = self.prompt_eval_cached_count;
        if input_tokens.is_none() && output_tokens.is_none() && cached_input_tokens.is_none() {
            return None;
        }
        Some(TokenUsage {
            input_tokens,
            output_tokens,
            cached_input_tokens,
            total_tokens: input_tokens
                .zip(output_tokens)
                .map(|(input, output)| input.saturating_add(output)),
            cost_microusd: None,
        })
    }

    pub(super) fn finish_reason(&self, has_tools: bool) -> Result<FinishReason, ModelError> {
        match self.done_reason.as_deref() {
            Some("stop") if has_tools => Ok(FinishReason::ToolCalls),
            Some("stop") => Ok(FinishReason::Stop),
            Some("tool_calls") if has_tools => Ok(FinishReason::ToolCalls),
            Some("tool_calls") => Err(ModelError::InvalidStream),
            Some("length") => Ok(FinishReason::Length),
            Some("content_filter") => Ok(FinishReason::ContentFilter),
            // Unknown completion must not authorize tool work.
            _ if has_tools => Err(ModelError::InvalidStream),
            _ => Ok(FinishReason::Other),
        }
    }
}

#[derive(Deserialize)]
pub(super) struct Reply {
    pub role: Option<String>,
    pub content: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<IncomingCall>,
    // Display only. Ollama's `thinking` is not portable assistant text and is
    // never replayed in history.
    pub thinking: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct IncomingCall {
    pub id: Option<String>,
    pub function: IncomingFunction,
}

#[derive(Deserialize)]
pub(super) struct IncomingFunction {
    // Native Ollama emits parsed call objects, not incremental deltas. Some versions
    // repeat `function.index: 0`, so order of arrival, not index, is authoritative.
    pub name: String,
    pub arguments: Map<String, Value>,
}
