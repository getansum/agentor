//! Session-local observations anchored between messages, independent of UI refreshes.
use agentor_protocol::{Progress, ToolSummary};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Goal {
    pub outcome: String,
    pub status: GoalStatus,
    pub criteria: Vec<(String, CriterionStatus)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CriterionStatus {
    Pending,
    InProgress,
    Verified,
    Failed,
    Blocked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoalStatus {
    Active,
    Completed,
    Cancelled,
}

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
    pub tool: Option<Arc<ToolDetail>>,
    // A background process can outlive the tool call and the turn.
    pub(crate) process: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolDetail {
    pub key: usize,
    pub id: String,
    pub name: String,
    pub arguments: String,
    pub result: Option<String>,
    pub diff: Option<String>,
    pub summary: Option<crate::tool_detail::Summary>,
    pub images: Vec<agentor_protocol::ImageRef>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueId {
    Input(u64),
    FollowUp(u64),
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
    pub fn from_restored(
        steps: impl IntoIterator<Item = (usize, String, Option<bool>, Option<ToolDetail>)>,
    ) -> Self {
        let steps: Vec<_> = steps
            .into_iter()
            .enumerate()
            .map(|(key, (after, mut label, outcome, tool))| {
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
                    tool: tool.map(|mut tool| {
                        tool.key = key;
                        tool.summary = crate::tool_detail::Summary::for_tool(&tool);
                        Arc::new(tool)
                    }),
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

    /// Finish restoring synthetic gallery activity without live process links.
    pub fn finish_restore(&mut self) {
        for step in Arc::make_mut(&mut self.steps) {
            step.process = None;
            if step.status == Status::Running {
                step.status = Status::Info;
                step.label.push_str(" · No recorded result");
            }
        }
        self.end_turn();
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
/// until the next steering admission or turn completion commits the model steps.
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
        if matches!(event, Progress::Steering(_)) {
            if self.base.is_none() {
                log.end_turn();
            }
            // The runtime committed the streamed prefix and the guidance. Only
            // new text needs splitting; existing tool anchors are already absolute.
            log.boundaries.clear();
            self.text_bytes = 0;
            self.base = Some(base());
            return;
        }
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
        let mut tool = None;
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
            } => {
                tool = Some(Arc::new(ToolDetail {
                    key: log.steps.len(),
                    id: id.to_owned(),
                    name: name.to_owned(),
                    arguments: bounded(arguments_json),
                    result: None,
                    diff: None,
                    summary: None,
                    images: Vec::new(),
                }));
                (
                    label(name, arguments_json),
                    Status::Running,
                    Some(id.to_owned()),
                )
            }
            Progress::ToolDetail { id, result, diff } => {
                if let Some(detail) = log.live_step_mut(id).and_then(|s| s.tool.as_mut()) {
                    let detail = Arc::make_mut(detail);
                    detail.result = Some(bounded(result));
                    detail.diff = diff.map(bounded);
                    detail.summary = crate::tool_detail::Summary::for_tool(detail);
                }
                return;
            }
            Progress::ToolImages { id, images } => {
                if let Some(detail) = log.live_step_mut(id).and_then(|s| s.tool.as_mut()) {
                    Arc::make_mut(detail).images = images.to_vec();
                }
                return;
            }
            Progress::ToolFinished { id, ok, .. } => {
                if let Some(step) = log.live_step_mut(id) {
                    step.status = if ok { Status::Done } else { Status::Failed };
                }
                return;
            }
            Progress::ToolSummary { id, summary, .. } => {
                if let Some(step) = log.live_step_mut(id) {
                    if let Some(tool) = step.tool.as_mut()
                        && let Some(value) = crate::tool_detail::Summary::from_event(&summary)
                    {
                        Arc::make_mut(tool).summary = Some(value);
                    }
                    if let ToolSummary::Process {
                        id: Some(number), ..
                    } = summary
                    {
                        step.process = usize::try_from(number).ok();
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
            tool,
            process: None,
        });
    }
}

fn bounded(text: &str) -> String {
    const LIMIT: usize = 32 * 1024;
    if text.len() <= LIMIT {
        return text.to_owned();
    }
    format!("{}\n… truncated", &text[..text.floor_char_boundary(LIMIT)])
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
