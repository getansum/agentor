//! Recoverable live tool overlay for a managed worker. Publication is synchronized
//! with its dialogue snapshot, so a newly opened tab need not replay live events.
use agentor_protocol::Progress;
use std::sync::Arc;

#[derive(Clone, Debug, Default)]
pub struct WorkerActivity {
    pub(crate) restored: Option<Arc<crate::RestoredTranscript>>,
    pub tools: Arc<Vec<WorkerTool>>,
    pub boundaries: Vec<usize>,
    text_bytes: usize,
    turn_start: usize,
}

impl WorkerActivity {
    pub fn restored(&self) -> Option<&crate::RestoredTranscript> {
        self.restored.as_deref()
    }

    pub(super) fn end_turn(&mut self, message_count: usize) {
        if self.turn_start < self.tools.len() {
            for tool in &mut Arc::make_mut(&mut self.tools)[self.turn_start..] {
                tool.stopped = tool.outcome.is_none();
                tool.after = tool.after.min(message_count);
            }
            self.turn_start = self.tools.len();
        }
        self.reset_text();
    }

    pub(super) fn reset_text(&mut self) {
        self.boundaries.clear();
        self.text_bytes = 0;
    }

    pub(super) fn record(&mut self, event: Progress<'_>, message_count: usize) {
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
    pub images: Vec<agentor_protocol::ImageRef>,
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
}
