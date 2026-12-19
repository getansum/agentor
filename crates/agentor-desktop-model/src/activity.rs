//! Session-local observations anchored between messages, independent of UI refreshes.
use agentor_protocol::{Progress, ToolSummary};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Running,
    Done,
    Failed,
    Stopped,
    Info,
    Queued,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub after: usize,
    pub label: String,
    pub status: Status,
    id: Option<String>,
    // A background process can outlive the tool call and the turn.
    pub(crate) process: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueId {
    Input(u64),
    Command(agentor_protocol::CommandId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedMessage {
    pub id: QueueId,
    pub text: String,
    pub images: usize,
}

#[derive(Default, Clone)]
pub struct Activity {
    pub steps: Arc<Vec<Step>>,
    pub queued: Vec<QueuedMessage>,
    pub working: bool,
    pub waiting_permission: bool,
    pub agents: crate::agents::Props,
    pub boundaries: Vec<usize>,
    start: usize,
}

impl Activity {
    /// Seed the activity log with committed steps, outside the live turn cursor.
    pub fn from_restored(steps: impl IntoIterator<Item = (usize, String, Option<bool>)>) -> Self {
        let steps: Vec<_> = steps
            .into_iter()
            .map(|(after, mut label, outcome)| {
                let status = match outcome {
                    Some(true) => Status::Done,
                    Some(false) => Status::Failed,
                    None => {
                        label.push_str(" · No recorded result");
                        Status::Info
                    }
                };
                Step {
                    after,
                    label,
                    status,
                    id: None,
                    process: None,
                }
            })
            .collect();
        Self {
            start: steps.len(),
            steps: Arc::new(steps),
            ..Self::default()
        }
    }

    pub fn end_turn(&mut self) {
        if self.start < self.steps.len() {
            for step in &mut Arc::make_mut(&mut self.steps)[self.start..] {
                if step.status == Status::Running {
                    step.status = Status::Stopped;
                }
                step.id = None;
            }
            self.start = self.steps.len();
        }
        self.boundaries.clear();
    }

    fn live_step_mut(&mut self, id: &str) -> Option<&mut Step> {
        let index = self.steps[self.start..]
            .iter()
            .rposition(|step| step.id.as_deref() == Some(id))?;
        Some(&mut Arc::make_mut(&mut self.steps)[self.start + index])
    }
}

/// A fresh cursor for each command. Streaming text is concatenated in the snapshot
/// until commit, when the model steps become individual dialogue messages.
#[derive(Default)]
pub struct Cursor {
    text_bytes: usize,
    base: Option<usize>,
}
impl Cursor {
    pub fn record(
        &mut self,
        log: &mut Activity,
        event: Progress<'_>,
        base: impl FnOnce() -> usize,
        label: impl FnOnce(&str, &str) -> String,
    ) {
        let base = *self.base.get_or_insert_with(|| {
            log.end_turn();
            base()
        });
        let after = base + log.boundaries.len();
        self.record_at(log, event, after, label);
    }

    /// Journal events already have an exact dialogue position, independent of streaming.
    pub fn record_at(
        &mut self,
        log: &mut Activity,
        event: Progress<'_>,
        after: usize,
        label: impl FnOnce(&str, &str) -> String,
    ) {
        let (label, status, id) = match event {
            Progress::TextDelta(text) => {
                self.text_bytes += text.len();
                return;
            }
            Progress::ModelStepEnded => {
                if self.text_bytes > log.boundaries.last().copied().unwrap_or_default() {
                    log.boundaries.push(self.text_bytes);
                }
                return;
            }
            Progress::ToolStarted {
                id,
                name,
                arguments_json,
            } => (
                label(name, arguments_json),
                Status::Running,
                Some(id.to_owned()),
            ),
            Progress::ToolFinished { id, ok, .. } => {
                if let Some(step) = log.live_step_mut(id) {
                    step.status = if ok { Status::Done } else { Status::Failed };
                }
                return;
            }
            Progress::ToolSummary { id, summary, .. } => {
                if let Some(step) = log.live_step_mut(id) {
                    if let ToolSummary::Process {
                        id: Some(number), ..
                    } = summary
                    {
                        step.process = usize::try_from(number).ok();
                        step.label.push_str(&format!(" · Process #{number}"));
                    } else if let Some(detail) = describe(summary) {
                        step.label.push_str(" · ");
                        step.label.extend(detail.chars().take(200));
                    }
                }
                return;
            }
            Progress::Compacting => ("Compacting context".into(), Status::Info, None),
            Progress::McpProgress(text) => (text.chars().take(200).collect(), Status::Info, None),
            Progress::HistoryFailure(text) => (text.to_owned(), Status::Failed, None),
            Progress::Steering(_) => return,
        };
        Arc::make_mut(&mut log.steps).push(Step {
            after,
            label,
            status,
            id,
            process: None,
        });
    }
}

fn describe(summary: ToolSummary<'_>) -> Option<String> {
    Some(match summary {
        ToolSummary::Done => return None,
        ToolSummary::Count { count, unit } => format!("{count} {unit}"),
        ToolSummary::Changes {
            files,
            lines: Some((added, removed)),
        } => format!("{files} files, +{added} −{removed}"),
        ToolSummary::Changes { files, .. } => format!("{files} files"),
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
