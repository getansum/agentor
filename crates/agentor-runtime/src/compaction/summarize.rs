use std::{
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
const MAX_OUTPUT_TOKENS: u32 = 1024;
const INSTRUCTIONS: &str = include_str!("../../prompts/tasks/compaction.md").trim_ascii_end();

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SummarizeError {
    #[error("compaction summary request cancelled")]
    Cancelled,
    #[error("compaction history exceeds {MAX_HISTORY_BYTES} bytes")]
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

/// Requests a summary of the entire candidate from the selected model in one isolated request.
/// Rejects oversized history before sending it, and returns only completed nonblank text.
/// Cancellation drops the stream; neither errors nor streaming fragments expose history or text.
pub(super) async fn summarize(
    provider: &dyn ModelProvider,
    model: &str,
    candidate: &CompactionCandidate,
    window: Option<NonZeroU32>,
    cancellation: CancellationToken,
) -> Result<String, SummarizeError> {
    check_cancellation(&cancellation)?;
    let prepare = |prompt| {
        TextRequest {
            model: model.to_owned(),
            instructions: Some(INSTRUCTIONS.to_owned()),
            prompt,
            generation: GenerationOptions {
                max_output_tokens: Some(MAX_OUTPUT_TOKENS),
                ..GenerationOptions::default()
            },
            max_response_bytes: MAX_SUMMARY_BYTES,
        }
        .prepare()
    };
    let mut request = match encode_history(candidate, false) {
        Ok(history) => prepare(history),
        Err(SummarizeError::HistoryTooLarge) => prepare(encode_history(candidate, true)?),
        Err(error) => return Err(error),
    };
    if request.validate_context(window).is_err() {
        request = prepare(encode_history(candidate, true)?);
        request
            .validate_context(window)
            .map_err(|_| SummarizeError::RequestOverBudget)?;
    }
    check_cancellation(&cancellation)?;
    let started = std::time::Instant::now();
    let result = text_generation::generate_prepared(provider, request, &cancellation)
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
    tracing::debug!(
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

fn encode_history(
    candidate: &CompactionCandidate,
    digest_only: bool,
) -> Result<String, SummarizeError> {
    let mut history = BoundedHistory(Vec::new());
    let turns = Turns(candidate);
    let input = match candidate.previous_summary() {
        Some(previous) => SummaryInput::Refresh {
            previous_summary: &previous.summary,
            new_turns: turns,
        },
        None => SummaryInput::Initial(turns),
    };
    if !digest_only {
        serde_json::to_writer(&mut history, &input).map_err(encoding_error)?;
    } else {
        // Keep human exchanges, narrative and tool identity, never raw tool payloads.
        let turns = candidate
            .groups()
            .map(|group| {
                let mut questions = &[][..];
                group
                    .iter()
                    .filter_map(|message| match message {
                        Message::User { content } | Message::Steering { content } => {
                            Some(serde_json::json!({"user":content}))
                        }
                        Message::Assistant(a) => {
                            questions = &a.tool_calls;
                            let calls: Vec<_> = a
                                .tool_calls
                                .iter()
                                .map(|call| (&call.id, &call.name))
                                .collect();
                            (a.content.is_some() || !calls.is_empty())
                                .then(|| serde_json::json!({"assistant":a.content,"tools": calls}))
                        }
                        Message::Tool(t) => questions
                            .iter()
                            .find(|q| q.name == "question" && q.id == t.tool_call_id)
                            .map(
                                |q| serde_json::json!({"question":q.arguments,"answer":t.content}),
                            ),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let digest = serde_json::json!({"previous_summary": candidate.previous_summary().map(|s| &s.summary), "new_turns":turns, "tool_transcript_omitted":true});
        serde_json::to_writer(&mut history, &digest).map_err(encoding_error)?;
    }
    String::from_utf8(history.0).map_err(|_| SummarizeError::EncodeHistory)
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

struct BoundedHistory(Vec<u8>);

impl Write for BoundedHistory {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_HISTORY_BYTES - self.0.len() {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
