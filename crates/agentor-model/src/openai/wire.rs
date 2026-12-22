use serde::{Deserialize, Serialize, Serializer, ser::Error};
use serde_json::{Map, Value};

use super::thinking::Replay;
use crate::{
    Message, ModelError, ModelRequest, ReasoningEffort, TokenUsage, ToolCall, ToolDefinition,
};

#[derive(Serialize)]
pub(super) struct Reasoning {
    effort: &'static str,
}

impl Reasoning {
    pub(super) fn new(effort: ReasoningEffort) -> Self {
        Self {
            effort: effort.as_str(),
        }
    }
}

/// Wire dialect for connections that replay provider reasoning. The host of the
/// endpoint decides, not the adapter flag: the same stored reasoning is encoded
/// differently for official DeepSeek and Z.ai GLM chat endpoints.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Thinking {
    /// DeepSeek Thinking contract: `thinking.type` toggles reasoning, and tool
    /// chains must replay `reasoning_content`.
    DeepSeek,
    /// Z.ai GLM contract: thinking is forced on, glm-5 models stream tool
    /// arguments, and earlier reasoning is kept in context only as a whole.
    Glm,
}

#[derive(Serialize)]
pub(super) struct Request<'a> {
    model: &'a str,
    stream: bool,
    stream_options: StreamOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_stream: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<FunctionTool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    return_progress: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<Reasoning>,
    // Serialize growing history last, after stable settings and schemas.
    messages: Vec<ChatMessage<'a>>,
}

impl<'a> Request<'a> {
    pub(super) fn chat(
        request: &'a ModelRequest,
        llama_cpp: bool,
        openrouter: bool,
        thinking: Option<Thinking>,
        zai: bool,
        replay: Option<&'a Replay>,
    ) -> Self {
        // Z.ai keeps earlier reasoning in context only as a complete set. A
        // partial set is not sent and comes with `clear_thinking: true`;
        // DeepSeek still receives whatever the conversation holds.
        let replayable =
            replay.filter(|replay| replay.is_complete() || thinking != Some(Thinking::Glm));
        let mut messages: Vec<_> = request
            .instructions
            .as_deref()
            .map(|content| ChatMessage::System { content })
            .into_iter()
            .collect();
        let mut images = Vec::new();
        for (index, message) in request.messages.iter().enumerate() {
            if !matches!(message, Message::Tool(_)) && !images.is_empty() {
                messages.push(ChatMessage::Images {
                    content: std::mem::take(&mut images),
                });
            }
            if let Message::UserMedia { content, .. } = message
                && let Some(urls) = request.images.get(&index)
            {
                let mut parts = vec![serde_json::json!({"type":"text","text":content})];
                parts
                    .extend(urls.iter().map(
                        |url| serde_json::json!({"type":"image_url","image_url":{"url":url}}),
                    ));
                messages.push(ChatMessage::Images { content: parts });
                continue;
            }
            let mut wire = ChatMessage::from(message);
            if let ChatMessage::Assistant {
                reasoning_content, ..
            } = &mut wire
            {
                *reasoning_content = replayable.and_then(|replay| replay.get(index));
            }
            messages.push(wire);
            if let Message::Tool(t) = message
                && let Some(urls) = request.images.get(&index)
            {
                images.push(serde_json::json!({"type":"text","text":format!("Image output of tool call {}",t.tool_call_id)}));
                images
                    .extend(urls.iter().map(
                        |url| serde_json::json!({"type":"image_url","image_url":{"url":url}}),
                    ));
            }
        }
        if !images.is_empty() {
            messages.push(ChatMessage::Images { content: images });
        }
        Self {
            model: &request.model,
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
            // Z.ai documents streamed tool arguments for glm-5 models only.
            tool_stream: (thinking == Some(Thinking::Glm) && request.model.starts_with("glm-5"))
                .then_some(true),
            messages,
            tools: request
                .tools
                .iter()
                .map(|tool| FunctionTool {
                    kind: "function",
                    function: tool,
                })
                .collect(),
            max_completion_tokens: request
                .generation
                .max_output_tokens
                .filter(|_| !llama_cpp && !zai && thinking != Some(Thinking::DeepSeek)),
            max_tokens: request
                .generation
                .max_output_tokens
                .filter(|_| llama_cpp || zai || thinking == Some(Thinking::DeepSeek)),
            thinking: match thinking {
                Some(Thinking::DeepSeek) => Some(serde_json::json!({
                    "type": if replay.is_some() { "enabled" } else { "disabled" }
                })),
                // Preserved Thinking needs every earlier block. The server keeps
                // them by default on GLM-5.4 and later; without the full set, ask
                // it to drop them rather than send an incomplete history.
                Some(Thinking::Glm) => Some(if replay.is_some_and(Replay::is_complete) {
                    serde_json::json!({"type": "enabled"})
                } else {
                    serde_json::json!({"type": "enabled", "clear_thinking": true})
                }),
                None => None,
            },
            reasoning_effort: request
                .generation
                .reasoning_effort
                .filter(|effort| {
                    !openrouter
                        && !(thinking == Some(Thinking::DeepSeek)
                            && *effort == ReasoningEffort::None)
                })
                .map(ReasoningEffort::as_str),
            reasoning: request
                .generation
                .reasoning_effort
                .filter(|_| openrouter)
                .map(Reasoning::new),
            return_progress: llama_cpp.then_some(true),
            temperature: request.generation.temperature,
            top_p: request.generation.top_p,
        }
    }
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Serialize)]
struct FunctionTool<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    function: &'a ToolDefinition,
}

#[derive(Serialize)]
#[serde(tag = "role", rename_all = "snake_case")]
enum ChatMessage<'a> {
    #[serde(rename = "user")]
    Images {
        content: Vec<Value>,
    },
    System {
        content: &'a str,
    },
    User {
        content: &'a str,
    },
    Assistant {
        content: Option<&'a str>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ChatToolCall<'a>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<&'a str>,
    },
    Tool {
        tool_call_id: &'a str,
        content: &'a str,
    },
}

impl<'a> From<&'a Message> for ChatMessage<'a> {
    fn from(message: &'a Message) -> Self {
        match message {
            Message::System { content } => Self::System { content },
            Message::User { content }
            | Message::UserMedia { content, .. }
            | Message::Steering { content } => Self::User { content },
            Message::Assistant(message) => Self::Assistant {
                content: message.content.as_deref(),
                reasoning_content: None,
                tool_calls: message.tool_calls.iter().map(ChatToolCall::from).collect(),
            },
            Message::Tool(result) => Self::Tool {
                tool_call_id: &result.tool_call_id,
                content: &result.content,
            },
        }
    }
}

#[derive(Serialize)]
struct ChatToolCall<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    function: FunctionCall<'a>,
}

impl<'a> From<&'a ToolCall> for ChatToolCall<'a> {
    fn from(call: &'a ToolCall) -> Self {
        Self {
            id: &call.id,
            kind: "function",
            function: FunctionCall {
                name: &call.name,
                arguments: &call.arguments,
            },
        }
    }
}

#[derive(Serialize)]
struct FunctionCall<'a> {
    name: &'a str,
    #[serde(serialize_with = "arguments_as_string")]
    arguments: &'a Map<String, Value>,
}

fn arguments_as_string<S: Serializer>(
    arguments: &Map<String, Value>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let json = serde_json::to_string(arguments).map_err(S::Error::custom)?;
    serializer.serialize_str(&json)
}

#[derive(Deserialize)]
pub(super) struct Chunk {
    #[serde(default)]
    pub(super) choices: Vec<Choice>,
    pub(super) usage: Option<Usage>,
    pub(super) prompt_progress: Option<Value>,
    pub(super) error: Option<ProviderError>,
}

#[derive(Deserialize)]
pub(super) struct Choice {
    pub(super) index: u32,
    pub(super) delta: Option<Delta>,
    pub(super) finish_reason: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct Delta {
    pub(super) reasoning_content: Option<String>,
    pub(super) reasoning: Option<serde_json::Value>,
    pub(super) content: Option<String>,
    pub(super) tool_calls: Option<Vec<ToolDelta>>,
}

#[derive(Deserialize)]
pub(super) struct ToolDelta {
    index: u32,
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    function: Option<FunctionDelta>,
}

#[derive(Default, Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

impl TryFrom<ToolDelta> for crate::ToolCallDelta {
    type Error = ModelError;

    fn try_from(delta: ToolDelta) -> Result<Self, Self::Error> {
        if delta.kind.as_deref().is_some_and(|kind| kind != "function") {
            return Err(ModelError::InvalidStream);
        }
        let function = delta.function.unwrap_or_default();
        Ok(Self {
            index: delta.index,
            id: delta.id,
            name: function.name,
            arguments: function.arguments,
        })
    }
}

#[derive(Deserialize)]
struct PromptDetails {
    cached_tokens: Option<u64>,
}

#[derive(Deserialize)]
pub(super) struct Usage {
    prompt_tokens_details: Option<PromptDetails>,
    cost: Option<Value>,
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    total_tokens: Option<u64>,
}

impl From<Usage> for TokenUsage {
    fn from(usage: Usage) -> Self {
        Self {
            cached_input_tokens: usage.prompt_tokens_details.and_then(|d| d.cached_tokens),
            cost_microusd: usage
                .cost
                .and_then(|v| v.as_f64())
                .filter(|v| *v >= 0.0)
                .map(|v| (v * 1_000_000.0).round() as u64),
            input_tokens: usage.prompt_tokens,
            output_tokens: usage.completion_tokens,
            total_tokens: usage.total_tokens,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct ProviderError {
    message: Option<Value>,
    max_context_length: Option<Value>,
    n_ctx: Option<Value>,
    context_window: Option<Value>,
    code: Option<Value>,
    #[serde(rename = "type")]
    kind: Option<String>,
}

impl ProviderError {
    fn window(&self) -> Option<std::num::NonZeroU32> {
        for v in [&self.max_context_length, &self.context_window]
            .into_iter()
            .flatten()
        {
            if let Some(n) = v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .and_then(std::num::NonZeroU32::new)
            {
                return Some(n);
            }
        }
        let text = self.message.as_ref()?.as_str()?.to_ascii_lowercase();
        [
            "maximum context length is ",
            "maximum context length of ",
            "maximum context length: ",
            "context window is ",
        ]
        .iter()
        .find_map(|prefix| {
            let tail = text.split_once(prefix)?.1;
            let (number, unit) = tail.split_once(' ')?;
            unit.starts_with("token")
                .then(|| number.replace(',', "").parse().ok())
                .flatten()
        })
    }
    pub(super) fn kind(&self, llama_cpp: bool, zai: bool) -> ModelError {
        if llama_cpp {
            let message = self
                .message
                .as_ref()
                .and_then(Value::as_str)
                .unwrap_or_default();
            match self.kind.as_deref() {
                Some("exceed_context_size_error") => {
                    return self
                        .n_ctx
                        .as_ref()
                        .and_then(Value::as_u64)
                        .and_then(|n| u32::try_from(n).ok())
                        .and_then(std::num::NonZeroU32::new)
                        .map_or(ModelError::ContextLengthExceeded, ModelError::ContextWindow);
                }
                Some("invalid_request_error" | "server_error" | "not_supported_error")
                    if message.starts_with("image input is not supported")
                        || message
                            == "Multimodal data provided, but model does not support multimodal requests." =>
                {
                    return ModelError::VisionUnsupported;
                }
                _ => {}
            }
        }
        // The business code names the failure where the status alone misreads it.
        if zai
            && let Some(error) = self
                .code
                .as_ref()
                .and_then(Value::as_str)
                .and_then(zai_code)
        {
            return error;
        }
        for code in [
            self.code.as_ref().and_then(Value::as_str),
            self.kind.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            match code {
                "context_length_exceeded" => {
                    return self
                        .window()
                        .map_or(ModelError::ContextLengthExceeded, ModelError::ContextWindow);
                }
                "rate_limit_exceeded" => return ModelError::RateLimited,
                "subscription_sharing_usage_limit_exceeded" => {
                    return ModelError::SubscriptionLimitReached;
                }
                "insufficient_quota" | "billing_hard_limit_reached" => {
                    return ModelError::QuotaExceeded;
                }
                "invalid_api_key" | "authentication_error" => return ModelError::Authentication,
                "invalid_request_error" => {
                    return self
                        .window()
                        .map_or(ModelError::InvalidRequest, ModelError::ContextWindow);
                }
                _ => {}
            }
        }
        self.window()
            .map_or(ModelError::Provider, ModelError::ContextWindow)
    }
}

/// Z.ai business codes: strings in `error.code` next to the HTTP status. The
/// codes the status already reads correctly are left to it: 1302 and 1305 are
/// ordinary rate limits and stay retriable, 5xx transient.
fn zai_code(code: &str) -> Option<ModelError> {
    Some(match code.parse::<u16>().ok()? {
        1000 | 1001 | 1003 | 1005 => ModelError::Authentication,
        1113 => ModelError::QuotaExceeded,
        1261 => ModelError::ContextLengthExceeded,
        // Usage limits, an expired plan or a model outside the subscription.
        1308..=1321 => ModelError::SubscriptionLimitReached,
        _ => return None,
    })
}
