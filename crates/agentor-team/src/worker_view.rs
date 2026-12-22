//! What a client shows for a managed worker: the live tool overlay of the
//! running turn and the restored projection of its saved dialogue. Both are
//! synchronized with the worker's dialogue snapshot, so a newly opened tab
//! needs no replay of live events.
use std::sync::Arc;

use agentor_protocol::{DialogueMessage, ImageRef, Progress};

/// Live tool overlay for a managed worker. Publication is synchronized with
/// its dialogue snapshot, so a newly opened tab need not replay live events.
#[derive(Clone, Debug, Default)]
pub struct WorkerActivity {
    /// The saved dialogue the live overlay continues, when the host restored one.
    pub restored: Option<Arc<RestoredTranscript>>,
    pub tools: Arc<Vec<WorkerTool>>,
    pub boundaries: Vec<usize>,
    text_bytes: usize,
    turn_start: usize,
}

impl WorkerActivity {
    /// The saved dialogue the live overlay continues, when the host restored one.
    pub fn restored(&self) -> Option<&RestoredTranscript> {
        self.restored.as_deref()
    }

    pub fn end_turn(&mut self, message_count: usize) {
        if self.turn_start < self.tools.len() {
            for tool in &mut Arc::make_mut(&mut self.tools)[self.turn_start..] {
                tool.stopped = tool.outcome.is_none();
                tool.after = tool.after.min(message_count);
            }
            self.turn_start = self.tools.len();
        }
        self.reset_text();
    }

    pub fn reset_text(&mut self) {
        self.boundaries.clear();
        self.text_bytes = 0;
    }

    pub fn record(&mut self, event: Progress<'_>, message_count: usize) {
        match event {
            Progress::TextDelta(text) => self.text_bytes += text.len(),
            Progress::ModelStepEnded => {
                if self.text_bytes > self.boundaries.last().copied().unwrap_or_default() {
                    self.boundaries.push(self.text_bytes);
                }
            }
            Progress::ToolStarted {
                id,
                name,
                arguments_json,
            } => {
                Arc::make_mut(&mut self.tools).push(WorkerTool {
                    after: message_count + self.boundaries.len(),
                    id: id.into(),
                    name: name.into(),
                    arguments: preview(arguments_json),
                    result: None,
                    diff: None,
                    images: Vec::new(),
                    outcome: None,
                    stopped: false,
                });
            }
            Progress::ToolFinished { id, ok, .. } => {
                if let Some(tool) = self.live_tool(id) {
                    tool.outcome = Some(ok);
                }
            }
            Progress::ToolDetail { id, result, diff } => {
                if let Some(tool) = self.live_tool(id) {
                    tool.result = Some(preview(result));
                    tool.diff = diff.map(preview);
                }
            }
            Progress::ToolImages { id, images } => {
                if let Some(tool) = self.live_tool(id) {
                    tool.images = images.to_vec();
                }
            }
            _ => {}
        }
    }

    fn live_tool(&mut self, id: &str) -> Option<&mut WorkerTool> {
        let index = self.tools[self.turn_start..]
            .iter()
            .rposition(|tool| tool.id == id)?;
        Some(&mut Arc::make_mut(&mut self.tools)[self.turn_start + index])
    }
}

#[derive(Clone, Debug)]
pub struct WorkerTool {
    pub after: usize,
    pub id: String,
    pub name: String,
    pub arguments: String,
    pub result: Option<String>,
    pub diff: Option<String>,
    pub images: Vec<ImageRef>,
    pub outcome: Option<bool>,
    pub stopped: bool,
}

fn preview(text: &str) -> String {
    const LIMIT: usize = 32 * 1024;
    if text.len() <= LIMIT {
        text.into()
    } else {
        format!("{}\n… truncated", &text[..text.floor_char_boundary(LIMIT)])
    }
}

/// A recorded tool call as the client lists it: a short label and, for the
/// detail view, bounded previews of the arguments and the result.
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
    pub images: Vec<ImageRef>,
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
/// Live progress, partial replies and questions are handled separately. The
/// host builds it from its saved journal; clients only read it.
#[derive(Debug, Default)]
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
}

/// Appends dialogue and recorded calls in chronological order.
#[derive(Debug, Default)]
pub struct RestoredTranscriptBuilder(Vec<Entry>);

impl RestoredTranscriptBuilder {
    pub fn message(&mut self, message: DialogueMessage) {
        self.0.push(Entry::Message(message));
    }

    pub fn tool(&mut self, tool: RestoredTool) {
        self.0.push(Entry::Tool(tool));
    }

    pub fn finish(self) -> RestoredTranscript {
        RestoredTranscript(self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_details_survive_detach_and_next_turn() {
        let mut activity = WorkerActivity::default();
        activity.record(Progress::TextDelta("привет"), 1);
        activity.record(Progress::ModelStepEnded, 1);
        activity.record(
            Progress::ToolStarted {
                id: "call",
                name: "read",
                arguments_json: "{}",
            },
            1,
        );
        activity.record(
            Progress::ToolDetail {
                id: "call",
                result: "result",
                diff: None,
            },
            1,
        );
        let snapshot = activity.clone();
        assert_eq!(snapshot.boundaries, [12]);
        assert_eq!(snapshot.tools[0].after, 2);
        activity.record(
            Progress::ToolFinished {
                id: "call",
                name: "read",
                ok: true,
            },
            1,
        );
        activity.end_turn(2);
        activity.record(
            Progress::ToolStarted {
                id: "call",
                name: "read",
                arguments_json: "[]",
            },
            3,
        );
        activity.end_turn(3);
        assert_eq!(snapshot.tools[0].outcome, None);
        assert_eq!(activity.tools[0].result.as_deref(), Some("result"));
        assert_eq!(activity.tools[0].outcome, Some(true));
        assert!(activity.tools[1].stopped);
    }

    #[test]
    fn restored_transcript_keeps_order_and_reports_omitted_entries() {
        let mut builder = RestoredTranscriptBuilder::default();
        builder.message(DialogueMessage::User("first".into()));
        builder.tool(RestoredTool {
            after: 1,
            label: "read  a.rs".into(),
            outcome: Some(true),
            details: None,
        });
        builder.message(DialogueMessage::User("second".into()));
        let transcript = builder.finish();
        assert_eq!(transcript.entries().len(), 3);
        let (omitted, tail) = transcript.tail(2);
        assert_eq!(omitted, 1);
        assert!(matches!(tail[0], RestoredEntry::Tool(_)));
    }
}
