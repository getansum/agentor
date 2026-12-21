//! Read-only projection of saved conversation history for interactive clients.
use std::collections::HashMap;

use agentor_model::Message;
use agentor_protocol::{DialogueMessage, Progress, ToolSummary};
use serde_json::{Map, Value};

use crate::{execution::recorded_result, journal::ExternalActionStatus, runtime::visible_message};

#[derive(Debug)]
pub struct RestoredTool {
    /// Number of visible dialogue messages preceding the call.
    pub after: usize,
    /// Short label and summary, never the complete call arguments or result body.
    pub label: String,
    /// `None` means no terminal outcome was recorded, not that the call is live.
    pub outcome: Option<bool>,
    /// Bounded payload previews, only populated for the Desktop detail view.
    pub details: Option<RestoredToolDetails>,
}

#[derive(Debug)]
pub struct RestoredToolDetails {
    pub id: String,
    pub arguments: String,
    pub result: Option<String>,
    pub images: Vec<agentor_protocol::ImageRef>,
}

fn payload_preview(text: &str) -> String {
    const LIMIT: usize = 32 * 1024;
    if text.len() <= LIMIT {
        text.to_owned()
    } else {
        format!("{}\n… truncated", &text[..text.floor_char_boundary(LIMIT)])
    }
}

#[derive(Debug)]
pub enum RestoredEntry<'a> {
    Message(&'a DialogueMessage),
    Tool(&'a RestoredTool),
}

#[derive(Debug)]
enum Entry {
    Message(DialogueMessage),
    Tool(RestoredTool),
}

impl Entry {
    fn as_ref(&self) -> RestoredEntry<'_> {
        match self {
            Self::Message(message) => RestoredEntry::Message(message),
            Self::Tool(tool) => RestoredEntry::Tool(tool),
        }
    }
}

/// A chronological projection of committed dialogue and recorded tool calls.
/// Live progress, partial replies and questions are handled separately.
#[derive(Debug)]
pub struct RestoredTranscript(Vec<Entry>);

impl RestoredTranscript {
    pub fn entries(&self) -> impl ExactSizeIterator<Item = RestoredEntry<'_>> {
        self.0.iter().map(Entry::as_ref)
    }

    /// Returns the number of hidden entries and the last `limit` entries in order.
    pub fn tail(&self, limit: usize) -> (usize, Vec<RestoredEntry<'_>>) {
        let omitted = self.0.len().saturating_sub(limit);
        (
            omitted,
            self.0[omitted..].iter().map(Entry::as_ref).collect(),
        )
    }

    pub(crate) fn project(
        history: &[Message],
        outcomes: &HashMap<String, Option<ExternalActionStatus>>,
        include_details: bool,
    ) -> Self {
        let mut entries = Vec::new();
        let mut after = 0;
        for (index, message) in history.iter().enumerate() {
            if let Some(message) = visible_message(message) {
                entries.push(Entry::Message(message));
                after += 1;
            }
            let Message::Assistant(assistant) = message else {
                continue;
            };
            if assistant.tool_calls.is_empty() {
                continue;
            }
            let results: HashMap<_, _> = history[index + 1..]
                .iter()
                .map_while(|next| match next {
                    Message::Tool(result) => Some((&result.tool_call_id, result)),
                    _ => None,
                })
                .collect();
            for call in &assistant.tool_calls {
                let mut tool = RestoredTool {
                    after,
                    label: tool_label(&call.name, &call.arguments),
                    outcome: None,
                    details: include_details.then(|| RestoredToolDetails {
                        id: call.id.clone(),
                        arguments: payload_preview(
                            &serde_json::to_string(&call.arguments).unwrap_or_default(),
                        ),
                        result: results
                            .get(&call.id)
                            .map(|result| payload_preview(&result.content)),
                        images: results
                            .get(&call.id)
                            .map_or_else(Vec::new, |result| result.images.clone()),
                    }),
                };
                if let Some(result) = results.get(&call.id) {
                    recorded_result(
                        call,
                        &result.content,
                        outcomes.get(&call.id).copied().flatten(),
                        |event| match event {
                            Progress::ToolFinished { ok, .. } => tool.outcome = Some(ok),
                            Progress::ToolSummary { summary, .. } => {
                                if let Some(detail) = summary_label(summary) {
                                    tool.label.push_str(" · ");
                                    tool.label.push_str(&compact(&detail, 200));
                                }
                            }
                            _ => {}
                        },
                    );
                }
                entries.push(Entry::Tool(tool));
            }
        }
        Self(entries)
    }
}

fn compact(text: &str, limit: usize) -> String {
    text.chars()
        .filter(|ch| !ch.is_control() || ch.is_whitespace())
        .take(limit)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn tool_label(name: &str, arguments: &Map<String, Value>) -> String {
    let name = compact(name, 140);
    let target = [
        "path",
        "paths",
        "pattern",
        "script",
        "program",
        "query",
        "id",
        "directory",
    ]
    .into_iter()
    .find_map(|key| {
        let field = arguments.get(key)?;
        field
            .as_str()
            .or_else(|| field.as_array()?.first()?.as_str())
    })
    .map(|target| compact(target, 140));
    match target.as_deref() {
        Some(target) if !target.is_empty() => format!("{name}  {target}"),
        _ => name,
    }
}

fn summary_label(summary: ToolSummary<'_>) -> Option<String> {
    Some(match summary {
        ToolSummary::Done => return None,
        ToolSummary::Count { count, unit } => format!("{count} {unit}"),
        ToolSummary::Changes {
            files,
            lines: Some((added, removed)),
        } => {
            format!("{files} files, +{added} −{removed}")
        }
        ToolSummary::Changes { files, .. } => format!("{files} files"),
        ToolSummary::Process {
            id: Some(number), ..
        } => format!("Process #{number}"),
        ToolSummary::Process { elapsed_ms, .. } => format!("{elapsed_ms} ms"),
        ToolSummary::ProcessFailed {
            status,
            exit_code: Some(code),
        } => format!("{status} ({code})"),
        ToolSummary::ProcessFailed { status, .. } => status.to_owned(),
        ToolSummary::File { status, path } => format!("{status} {path}"),
        ToolSummary::Error(error) => error.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_model::{AssistantMessage, ToolCall, ToolResult};
    use serde_json::json;

    fn call(id: &str, name: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: json!({"path": "src/lib.rs", "other": "not for display"})
                .as_object()
                .unwrap()
                .clone(),
        }
    }

    fn result(id: &str, content: Value) -> Message {
        Message::Tool(ToolResult {
            images: vec![],
            tool_call_id: id.into(),
            content: content.to_string(),
        })
    }

    #[test]
    fn combines_messages_and_one_row_per_call_before_taking_tail() {
        let history = [
            Message::User {
                content: "Prompt".into(),
            },
            Message::Assistant(AssistantMessage {
                content: Some("Checking".into()),
                tool_calls: vec![call("a", "read"), call("b", "read"), call("c", "question")],
            }),
            result("a", json!({"content": "raw output"})),
            result("b", json!({"error": "missing\nfile"})),
        ];
        let transcript = RestoredTranscript::project(&history, &HashMap::new(), true);
        let (omitted, tail) = transcript.tail(4);
        assert_eq!(omitted, 1);
        let [
            RestoredEntry::Message(DialogueMessage::Agent(text)),
            RestoredEntry::Tool(first),
            RestoredEntry::Tool(second),
            RestoredEntry::Tool(third),
        ] = tail.as_slice()
        else {
            panic!("unexpected transcript: {tail:?}");
        };
        assert_eq!(text, "Checking");
        assert_eq!([first.after, second.after, third.after], [2; 3]);
        assert_eq!(
            [first.outcome, second.outcome, third.outcome],
            [Some(true), Some(false), None]
        );
        assert_eq!(first.label, "read  src/lib.rs");
        assert!(
            first
                .details
                .as_ref()
                .unwrap()
                .result
                .as_ref()
                .unwrap()
                .contains("raw output")
        );
        assert_eq!(second.label, "read  src/lib.rs · missing file");
        assert_eq!(transcript.tail(0).0, 5);
    }

    #[test]
    fn long_tool_batch_is_bounded_and_background_launch_is_not_a_success() {
        let calls: Vec<_> = (0..80)
            .map(|index| call(&index.to_string(), "shell"))
            .collect();
        let mut history = vec![Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: calls,
        })];
        history.extend((0..80).map(|index| {
            result(
                &index.to_string(),
                json!({"id": index, "status": "running"}),
            )
        }));
        let outcomes = HashMap::from([("79".to_owned(), Some(ExternalActionStatus::Completed))]);
        let transcript = RestoredTranscript::project(&history, &outcomes, false);
        let (omitted, tail) = transcript.tail(40);
        assert_eq!(omitted, 40);
        assert_eq!(tail.len(), 40);
        assert!(
            matches!(&tail[0], RestoredEntry::Tool(tool) if tool.outcome.is_none() && tool.label.ends_with("#40"))
        );
        assert!(
            matches!(&tail[39], RestoredEntry::Tool(tool) if tool.outcome == Some(true) && tool.label.ends_with("#79"))
        );
    }
}
