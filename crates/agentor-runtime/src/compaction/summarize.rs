use std::{
    borrow::Cow,
    collections::BTreeMap,
    io::{self, Write},
    num::NonZeroU32,
};

use agentor_core::CompactionCandidate;
use agentor_model::{
    CancellationToken, FinishReason, GenerationOptions, Message, ModelError, ModelProvider,
};
use serde::{Serialize, Serializer};
use thiserror::Error;

use crate::text_generation::{self, TextGenerationError, TextRequest};

#[cfg(test)]
#[path = "summarize_tests.rs"]
mod tests;

const MAX_HISTORY_BYTES: usize = 64 * 1024;
const MAX_SUMMARY_BYTES: usize = 8 * 1024;
/// Bytes kept of each tool argument and result in a digest, most detailed first.
const DIGEST_EXCERPTS: [usize; 3] = [600, 160, 0];
const INSTRUCTIONS: &str = include_str!("../../prompts/tasks/compaction.md").trim_ascii_end();

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SummarizeError {
    #[error("compaction summary request cancelled")]
    Cancelled,
    #[error("compaction history exceeds the summary request size limit")]
    HistoryTooLarge,
    #[error("could not encode compaction history")]
    EncodeHistory,
    #[error("compaction summary request does not fit the configured model window")]
    RequestOverBudget,
    #[error("compaction summary exceeds {MAX_SUMMARY_BYTES} bytes")]
    SummaryTooLarge,
    #[error("compaction summary response contains a tool call")]
    ToolCall,
    #[error("compaction summary stream ended before completion")]
    IncompleteResponse,
    #[error("compaction summary stopped with finish reason {0:?}")]
    UnsuccessfulFinish(FinishReason),
    #[error("compaction summary response is blank")]
    EmptySummary,
    #[error("compaction summary request failed: {0}")]
    Provider(#[source] ModelError),
}

mod chunks;

/// Summarizes the entire candidate in isolated, tool-free requests. A rolling checkpoint
/// is private to this operation; callers receive nothing until every chunk succeeds.
pub(super) async fn summarize(
    provider: &dyn ModelProvider,
    model: &str,
    candidate: &CompactionCandidate,
    window: Option<NonZeroU32>,
    cancellation: CancellationToken,
) -> Result<String, SummarizeError> {
    summarize_bounded(
        provider,
        model,
        candidate,
        window,
        cancellation,
        MAX_HISTORY_BYTES,
    )
    .await
}

/// A single completed turn cannot be divided without breaking tool exchanges.
/// Let it use the source model's larger budget, still validating tokens before sending.
pub(crate) async fn summarize_switch(
    provider: &dyn ModelProvider,
    model: &str,
    candidate: &CompactionCandidate,
    window: Option<NonZeroU32>,
) -> Result<String, SummarizeError> {
    let bytes = match window {
        Some(n) if candidate.groups().len() == 1 => (n.get() as usize)
            .saturating_mul(4)
            .clamp(MAX_HISTORY_BYTES, 4 * 1024 * 1024),
        _ => MAX_HISTORY_BYTES,
    };
    summarize_bounded(
        provider,
        model,
        candidate,
        window,
        CancellationToken::new(),
        bytes,
    )
    .await
}

async fn summarize_bounded(
    provider: &dyn ModelProvider,
    model: &str,
    candidate: &CompactionCandidate,
    window: Option<NonZeroU32>,
    cancellation: CancellationToken,
    bytes: usize,
) -> Result<String, SummarizeError> {
    check_cancellation(&cancellation)?;
    for excerpt in std::iter::once(None).chain(DIGEST_EXCERPTS.map(Some)) {
        match encode_history(candidate, excerpt, bytes) {
            Ok(history) => {
                if let Some(request) = prepare(model, window, history) {
                    return generate(provider, request, &cancellation).await;
                }
            }
            Err(SummarizeError::HistoryTooLarge) => (),
            Err(error) => return Err(error),
        }
    }
    chunks::summarize(provider, model, candidate, window, &cancellation).await
}

fn prepare(
    model: &str,
    window: Option<NonZeroU32>,
    prompt: String,
) -> Option<text_generation::PreparedTextRequest> {
    let mut request = TextRequest {
        model: model.to_owned(),
        instructions: Some(INSTRUCTIONS.to_owned()),
        prompt,
        generation: GenerationOptions {
            max_output_tokens: Some(text_generation::short_answer_output_cap(window)),
            ..GenerationOptions::default()
        },
        max_response_bytes: MAX_SUMMARY_BYTES,
    }
    .prepare();
    request.validate_context(window).ok()?;
    Some(request)
}

async fn generate(
    provider: &dyn ModelProvider,
    request: text_generation::PreparedTextRequest,
    cancellation: &CancellationToken,
) -> Result<String, SummarizeError> {
    check_cancellation(cancellation)?;
    let retry = request.shorter_retry();
    match generate_once(provider, request, cancellation).await {
        Err(SummarizeError::SummaryTooLarge) => {
            check_cancellation(cancellation)?;
            generate_once(provider, retry, cancellation).await
        }
        result => result,
    }
}

async fn generate_once(
    provider: &dyn ModelProvider,
    request: text_generation::PreparedTextRequest,
    cancellation: &CancellationToken,
) -> Result<String, SummarizeError> {
    let started = std::time::Instant::now();
    let result = text_generation::generate_prepared(provider, request, cancellation)
        .await
        .map_err(|error| match error {
            TextGenerationError::Cancelled => SummarizeError::Cancelled,
            TextGenerationError::ResponseTooLarge => SummarizeError::SummaryTooLarge,
            TextGenerationError::ToolCall => SummarizeError::ToolCall,
            TextGenerationError::IncompleteResponse => SummarizeError::IncompleteResponse,
            TextGenerationError::UnsuccessfulFinish(reason) => {
                SummarizeError::UnsuccessfulFinish(reason)
            }
            TextGenerationError::EmptyResponse => SummarizeError::EmptySummary,
            TextGenerationError::Provider(error) => SummarizeError::Provider(error),
        });
    agentor_diagnostics::debug!(
        event = "compaction_generation",
        model_calls = 1,
        success = result.is_ok(),
        elapsed_ms = started.elapsed().as_millis() as u64
    );
    result
}

fn check_cancellation(cancellation: &CancellationToken) -> Result<(), SummarizeError> {
    if cancellation.is_cancelled() {
        return Err(SummarizeError::Cancelled);
    }
    Ok(())
}

/// `excerpt` selects a digest with that much of every tool argument and result.
fn encode_history(
    candidate: &CompactionCandidate,
    excerpt: Option<usize>,
    limit: usize,
) -> Result<String, SummarizeError> {
    let mut history = BoundedHistory(Vec::new(), limit);
    let turns = Turns(candidate);
    let input = match candidate.previous_summary() {
        Some(previous) => SummaryInput::Refresh {
            previous_summary: &previous.summary,
            new_turns: turns,
        },
        None => SummaryInput::Initial(turns),
    };
    match excerpt {
        None => serde_json::to_writer(&mut history, &input),
        Some(excerpt) => serde_json::to_writer(
            &mut history,
            &Digest {
                previous_summary: candidate.previous_summary().map(|s| s.summary.as_str()),
                new_turns: DigestTurns(candidate, excerpt),
                tool_transcript_abbreviated: true,
            },
        ),
    }
    .map_err(encoding_error)?;
    String::from_utf8(history.0).map_err(|_| SummarizeError::EncodeHistory)
}

#[derive(Serialize)]
struct Digest<'a> {
    previous_summary: Option<&'a str>,
    new_turns: DigestTurns<'a>,
    tool_transcript_abbreviated: bool,
}

struct DigestTurns<'a>(&'a CompactionCandidate, usize);

impl Serialize for DigestTurns<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.groups().map(|turn| DigestTurn(turn, self.1)))
    }
}

struct DigestTurn<'a>(&'a [Message], usize);

impl Serialize for DigestTurn<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let excerpt = self.1;
        let mut calls = &[][..];
        serializer.collect_seq(self.0.iter().filter_map(|message| match message {
            Message::User { content }
            | Message::UserMedia { content, .. }
            | Message::Steering { content, .. } => Some(DigestRecord::User { user: content }),
            Message::Assistant(a) => {
                calls = &a.tool_calls;
                let tools: Vec<_> = calls
                    .iter()
                    .map(|call| DigestCall {
                        id: &call.id,
                        name: &call.name,
                        arguments: abbreviate_arguments(&call.arguments, excerpt),
                    })
                    .collect();
                (a.content.is_some() || !tools.is_empty()).then_some(DigestRecord::Assistant {
                    assistant: a.content.as_deref(),
                    tools,
                })
            }
            Message::Tool(t) => match calls.iter().find(|call| call.id == t.tool_call_id) {
                Some(call) if call.name == "question" => Some(DigestRecord::Answer {
                    question: &call.arguments,
                    answer: &t.content,
                }),
                _ if excerpt > 0 => Some(DigestRecord::Result {
                    call: &t.tool_call_id,
                    result: abbreviate(&t.content, excerpt),
                }),
                _ => None,
            },
            _ => None,
        }))
    }
}

fn abbreviate_arguments(
    arguments: &serde_json::Map<String, serde_json::Value>,
    excerpt: usize,
) -> BTreeMap<&str, String> {
    if excerpt == 0 {
        return BTreeMap::new();
    }
    arguments
        .iter()
        .map(|(name, value)| {
            let text = match value {
                serde_json::Value::String(text) => abbreviate(text, excerpt).into_owned(),
                other => abbreviate(&other.to_string(), excerpt).into_owned(),
            };
            (name.as_str(), text)
        })
        .collect()
}

/// Keeps the beginning and the end: commands report their outcome last.
fn abbreviate(text: &str, limit: usize) -> Cow<'_, str> {
    if text.len() <= limit {
        return text.into();
    }
    let head = &text[..text.floor_char_boundary(limit / 2)];
    let tail = &text[text.ceil_char_boundary(text.len() - limit / 2)..];
    let omitted = text.len() - head.len() - tail.len();
    format!("{head}\n[{omitted} bytes omitted]\n{tail}").into()
}

#[derive(Serialize)]
struct DigestCall<'a> {
    id: &'a str,
    name: &'a str,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    arguments: BTreeMap<&'a str, String>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum DigestRecord<'a> {
    User {
        user: &'a str,
    },
    Assistant {
        assistant: Option<&'a str>,
        tools: Vec<DigestCall<'a>>,
    },
    Answer {
        question: &'a serde_json::Map<String, serde_json::Value>,
        answer: &'a str,
    },
    Result {
        call: &'a str,
        result: Cow<'a, str>,
    },
}

fn encoding_error(error: serde_json::Error) -> SummarizeError {
    match error.io_error_kind() {
        Some(io::ErrorKind::FileTooLarge) => SummarizeError::HistoryTooLarge,
        _ => SummarizeError::EncodeHistory,
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum SummaryInput<'a> {
    Initial(Turns<'a>),
    Refresh {
        previous_summary: &'a str,
        new_turns: Turns<'a>,
    },
}

struct Turns<'a>(&'a CompactionCandidate);

impl Serialize for Turns<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.groups())
    }
}

struct BoundedHistory(Vec<u8>, usize);

impl Write for BoundedHistory {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.1 - self.0.len() {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
