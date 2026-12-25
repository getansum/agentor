//! Transcript projection and scroll policy. No window or runtime state.
use crate::activity::{Activity, QueuedMessage, Status};
use agentor_protocol::{
    ExternalActionStatus, RecordSeq, SessionPhase, SessionState, SessionView, TaskState, TaskType,
    ToolEntry, ToolStatus, ToolSummary, TranscriptEntry, TranscriptItem, TurnActivity,
};
use std::{collections::HashMap, ops::Deref, sync::Arc};

/// Rows share the transcript's entries: projecting again copies no text.
#[derive(Clone, Debug, PartialEq)]
pub enum Row {
    /// A message of the user or the agent.
    Message(Arc<TranscriptEntry>),
    /// The provider's reasoning.
    Thinking(Arc<TranscriptEntry>),
    Tool(Status, Tool),
    Reads(Vec<Tool>),
    Progress(Status, String),
    Subagent(Status, String, String),
    Question(String),
    OptionLabel(String),
    Queued(usize, QueuedMessage),
}

/// A transcript entry known to be a tool call.
#[derive(Clone, Debug, PartialEq)]
pub struct Tool(Arc<TranscriptEntry>);

impl Tool {
    pub fn new(entry: &Arc<TranscriptEntry>) -> Option<Self> {
        matches!(entry.item, TranscriptItem::Tool(_)).then(|| Self(entry.clone()))
    }

    /// Stable within the conversation, for what the user expanded.
    pub fn key(&self) -> RecordSeq {
        self.0.seq
    }
}

impl Deref for Tool {
    type Target = ToolEntry;

    fn deref(&self) -> &ToolEntry {
        match &self.0.item {
            TranscriptItem::Tool(tool) => tool,
            _ => unreachable!("checked when the tool was made"),
        }
    }
}

/// Saved attempts observed when the session opened, independent of live activity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecoveryNotice {
    pub interrupted_turns: usize,
    pub unknown_actions: usize,
}

impl RecoveryNotice {
    pub fn summary(self) -> Option<String> {
        let turns = match self.interrupted_turns {
            0 => None,
            1 => Some("1 interrupted turn".into()),
            n => Some(format!("{n} interrupted turns")),
        };
        let actions = match self.unknown_actions {
            0 => None,
            1 => Some("1 action with an unknown outcome".into()),
            n => Some(format!("{n} actions with unknown outcomes")),
        };
        match (turns, actions) {
            (Some(turns), Some(actions)) => Some(format!("{turns} · {actions}")),
            (turns, actions) => turns.or(actions),
        }
    }
}

#[derive(Default)]
pub struct ViewModel {
    pub session: Option<i64>,
    pub rows: Vec<Row>,
    pub activity: Activity,
}

impl ViewModel {
    /// Returns whether to follow the end after updating the transcript.
    pub fn sync(
        &mut self,
        session: Option<i64>,
        view: Option<&SessionView>,
        submitted: bool,
        distance_from_bottom: f32,
    ) -> bool {
        self.sync_window(session, view, submitted, distance_from_bottom, 0)
    }

    /// Projects the entries from `first` on; earlier ones stay hidden.
    pub fn sync_window(
        &mut self,
        session: Option<i64>,
        view: Option<&SessionView>,
        submitted: bool,
        distance_from_bottom: f32,
        first: usize,
    ) -> bool {
        let switched = self.session != session;
        let follow = switched || submitted || Self::near_bottom(distance_from_bottom);
        self.session = session;
        self.rows.clear();
        if let Some(view) = view {
            self.project(view, first);
        }
        follow
    }

    pub fn near_bottom(distance: f32) -> bool {
        distance <= 4.
    }

    fn project(&mut self, view: &SessionView, first: usize) {
        let state = &view.state;
        // A background process shows its status where it was launched, not as
        // a new event at the bottom.
        let mut processes = state
            .tasks
            .iter()
            .filter(|task| task.id.task_type == TaskType::Process)
            .map(|task| (task.id.local_number, task.status))
            .collect();
        let entries = view.transcript.entries();
        for entry in &entries[first.min(entries.len())..] {
            match &entry.item {
                // Providers sometimes write blank text next to tool calls: a
                // bubble of whitespace is noise, not a reply.
                TranscriptItem::Agent { text, .. } if text.trim().is_empty() => {}
                TranscriptItem::User { .. } | TranscriptItem::Agent { .. } => {
                    self.rows.push(Row::Message(entry.clone()));
                }
                TranscriptItem::Reasoning { .. } => self.rows.push(Row::Thinking(entry.clone())),
                TranscriptItem::Tool(tool) => {
                    let status = tool_status(tool, entry.seq > state.opened_at, &mut processes);
                    self.push_tool(status, Tool(entry.clone()));
                }
                TranscriptItem::Compacted => self.rows.push(Row::Progress(
                    Status::Info,
                    "Earlier messages were summarized for the model".into(),
                )),
            }
        }
        self.push_background(state, &processes);
        self.push_turn(state);
        for (index, item) in self.activity.queued.iter().enumerate() {
            self.rows.push(Row::Queued(index + 1, item.clone()));
        }
    }

    fn push_tool(&mut self, status: Status, tool: Tool) {
        // Keep groups bounded: each group occupies a single virtual list row.
        let readable = |tool: &Tool| tool.name == "read" && tool.images().is_empty();
        if status == Status::Done && readable(&tool) {
            match self.rows.last_mut() {
                Some(Row::Reads(group)) if group.len() < 12 => return group.push(tool),
                Some(last) => {
                    if let Row::Tool(Status::Done, previous) = last
                        && readable(previous)
                    {
                        *last = Row::Reads(vec![previous.clone(), tool]);
                        return;
                    }
                }
                None => {}
            }
        }
        self.rows.push(Row::Tool(status, tool));
    }

    /// Workers and tasks that run now without a visible launch.
    fn push_background(&mut self, state: &SessionState, processes: &HashMap<usize, TaskState>) {
        for agent in &self.activity.agents.agents {
            let status = match agent.phase {
                SessionPhase::Running => Status::Running,
                SessionPhase::Idle | SessionPhase::Failed => continue,
                _ => Status::Info,
            };
            let label = format!(
                "Agent {} · {} · {}",
                agent.id,
                agent.profile,
                agent.status()
            );
            self.rows
                .push(Row::Subagent(status, agent.id.clone(), label));
        }
        for task in &state.tasks {
            if task.id.task_type == TaskType::Turn
                || task.status.is_terminal()
                || (task.id.task_type == TaskType::Process
                    && !processes.contains_key(&task.id.local_number))
            {
                continue;
            }
            self.rows.push(Row::Progress(
                task_status(task.status),
                format!("{} · {:?}", crate::tasks::title(task.id), task.status),
            ));
        }
    }

    fn push_turn(&mut self, state: &SessionState) {
        match &state.activity {
            Some(TurnActivity::Compacting) => self
                .rows
                .push(Row::Progress(Status::Running, "Compacting context…".into())),
            Some(TurnActivity::McpProgress { message }) => self.rows.push(Row::Progress(
                Status::Info,
                message.chars().take(200).collect(),
            )),
            None => {}
        }
        if let SessionPhase::WaitingForAnswer(question) = &state.phase {
            self.rows.push(Row::Question(question.text.clone()));
            self.rows.extend(
                question
                    .options
                    .iter()
                    .map(|option| Row::OptionLabel(option.label.clone())),
            );
        } else if self.activity.waiting_permission {
            self.rows
                .push(Row::Progress(Status::Info, "Waiting for permission".into()));
        } else if self.activity.working || state.phase == SessionPhase::Running {
            self.rows
                .push(Row::Progress(Status::Running, "Agentor is working…".into()));
        }
    }
}

/// The status of a call, or of the background process it left running. Only a
/// process launched since this opening (`live`) is one of the session's tasks.
fn tool_status(tool: &ToolEntry, live: bool, processes: &mut HashMap<usize, TaskState>) -> Status {
    if let Some(ToolSummary::Process { id: Some(id), .. }) = tool.summary() {
        let task = usize::try_from(*id)
            .ok()
            .filter(|_| live)
            .and_then(|id| processes.remove(&id));
        return match (tool.process, task) {
            (Some(ended), _) => process_status(ended),
            (None, Some(task)) => task_status(task),
            (None, None) => Status::Info,
        };
    }
    match tool.status {
        ToolStatus::Running => Status::Running,
        ToolStatus::Done => Status::Done,
        ToolStatus::Failed => Status::Failed,
        ToolStatus::Stopped => Status::Stopped,
        ToolStatus::Unknown => Status::Info,
    }
}

fn process_status(status: ExternalActionStatus) -> Status {
    match status {
        ExternalActionStatus::Completed | ExternalActionStatus::Exited { success: true, .. } => {
            Status::Done
        }
        ExternalActionStatus::Failed
        | ExternalActionStatus::TimedOut
        | ExternalActionStatus::Exited { success: false, .. } => Status::Failed,
        ExternalActionStatus::Cancelled => Status::Stopped,
        ExternalActionStatus::OutcomeUnknown
        | ExternalActionStatus::EffectsUnconfirmed
        | ExternalActionStatus::NeedsInput => Status::Info,
    }
}

fn task_status(state: TaskState) -> Status {
    match state {
        TaskState::Queued => Status::Queued,
        TaskState::Running | TaskState::Cancelling => Status::Running,
        TaskState::Completed => Status::Done,
        TaskState::Failed | TaskState::Interrupted => Status::Failed,
        TaskState::Cancelled => Status::Stopped,
    }
}

#[cfg(test)]
mod tests;
