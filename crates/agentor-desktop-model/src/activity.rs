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
    /// Recording order shared with reasoning blocks; keeps interleaving exact
    /// when several model steps anchor at the same dialogue index.
    pub(crate) order: usize,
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

/// Provider reasoning shown as a collapsible "Thinking" block before the
/// assistant message it precedes. Display only: never journaled or replayed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reasoning {
    /// Stable identity within one opened session, for the expand toggle.
    pub key: usize,
    /// Dialogue index of the assistant message this reasoning introduces.
    pub after: usize,
    pub text: String,
    /// Still receiving fragments for the current model step.
    pub running: bool,
    /// Recording order shared with steps; keeps interleaving exact when
    /// several model steps anchor at the same dialogue index.
    pub(crate) order: usize,
}

#[derive(Default, Clone)]
pub struct Activity {
    pub steps: Arc<Vec<Step>>,
    pub reasoning: Arc<Vec<Reasoning>>,
    pub queued: Vec<QueuedMessage>,
    pub working: bool,
    pub waiting_permission: bool,
    pub agents: crate::agents::Props,
    /// Byte offsets that split the streamed answer per model step. Only the
    /// streamed view needs them; committed messages are shown as recorded.
    pub boundaries: Vec<usize>,
    start: usize,
    /// Arrival sequence assigned to recorded steps and reasoning blocks.
    order: usize,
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
                    order: key,
                }
            })
            .collect();
        Self {
            start: steps.len(),
            order: steps.len(),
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
        for block in Arc::make_mut(&mut self.reasoning) {
            block.running = false;
        }
        self.boundaries.clear();
    }

    fn live_step_mut(&mut self, id: &str) -> Option<&mut Step> {
        let index = self.steps[self.start..]
            .iter()
            .rposition(|step| step.id.as_deref() == Some(id))?;
        Some(&mut Arc::make_mut(&mut self.steps)[self.start + index])
    }

    /// Append a reasoning fragment. Consecutive fragments of one model step join
    /// the running block; a finished block (or a new anchor) starts another.
    fn push_reasoning(&mut self, fragment: &str, after: usize) {
        let blocks = Arc::make_mut(&mut self.reasoning);
        if let Some(last) = blocks.last_mut()
            && last.running
            && last.after == after
        {
            last.text.push_str(fragment);
            return;
        }
        let order = self.order;
        self.order += 1;
        blocks.push(Reasoning {
            key: blocks.len(),
            after,
            text: fragment.to_owned(),
            running: true,
            order,
        });
    }

    /// The current model step ended; its reasoning block is complete.
    pub fn finish_reasoning(&mut self) {
        if let Some(last) = Arc::make_mut(&mut self.reasoning).last_mut() {
            last.running = false;
        }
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
        // Every entry anchors at the dialogue index of the message its model step
        // is writing; step boundaries only split streamed text. Ties (steps that
        // wrote no text) resolve by arrival order, so the feed stays chronological.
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
            Progress::ReasoningDelta(text) => {
                log.push_reasoning(text, after);
                return;
            }
            Progress::ModelStepEnded => {
                if self.text_bytes > log.boundaries.last().copied().unwrap_or_default() {
                    log.boundaries.push(self.text_bytes);
                }
                log.finish_reasoning();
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
        let order = log.order;
        log.order += 1;
        Arc::make_mut(&mut log.steps).push(Step {
            after,
            label,
            status,
            id,
            tool,
            process: None,
            order,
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
