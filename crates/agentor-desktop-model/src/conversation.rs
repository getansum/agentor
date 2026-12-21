//! Transcript projection and scroll policy. No window or runtime state.
use crate::activity::{Activity, Status, Step};
use agentor_protocol::{
    DialogueMessage, SessionInstanceId, SessionPhase, SessionSnapshot, TaskProjection, TaskState,
    TaskType,
};
use std::{collections::HashMap, sync::Arc};

#[derive(Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Agent,
    Question,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Row {
    Queued(usize, crate::activity::QueuedMessage),
    Message(usize, Role, String),
    Media(usize, String, Vec<agentor_protocol::ImageRef>),
    OptionLabel(String),
    Progress(Status, String),
    Subagent(Status, String, String),
    Tool(Status, String, Arc<crate::activity::ToolDetail>),
    Reads(Vec<Arc<crate::activity::ToolDetail>>),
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
    committed: Option<Committed>,
}

/// Inputs and projection state at the boundary between committed and live rows.
struct Committed {
    instance: SessionInstanceId,
    message_start: usize,
    messages: Arc<Vec<DialogueMessage>>,
    steps: Arc<Vec<Step>>,
    tasks: Vec<TaskProjection>,
    row_count: usize,
    step_count: usize,
    running: bool,
    remaining_processes: HashMap<usize, TaskState>,
}

impl ViewModel {
    /// Returns whether to follow the end after updating the transcript.
    pub fn sync(
        &mut self,
        session: Option<i64>,
        snapshot: Option<SessionSnapshot>,
        submitted: bool,
        distance_from_bottom: f32,
    ) -> bool {
        self.sync_window(session, snapshot, submitted, distance_from_bottom, 0)
    }

    /// Project a suffix of the full snapshot, keeping absolute message indices.
    /// Activity anchored before the window is hidden until its messages are loaded.
    pub fn sync_window(
        &mut self,
        session: Option<i64>,
        snapshot: Option<SessionSnapshot>,
        submitted: bool,
        distance_from_bottom: f32,
        message_start: usize,
    ) -> bool {
        let switched = self.session != session;
        let follow = switched || submitted || Self::near_bottom(distance_from_bottom);
        self.session = session;
        if switched {
            self.committed = None;
        }
        if let Some(snapshot) = snapshot {
            self.project(snapshot, message_start);
        } else {
            self.rows.clear();
            self.committed = None;
        }
        follow
    }

    pub fn near_bottom(distance: f32) -> bool {
        distance <= 4.
    }

    fn project(&mut self, snapshot: SessionSnapshot, message_start: usize) {
        let log = std::mem::take(&mut self.activity);
        let message_start = message_start.min(snapshot.messages.len());
        let prefix = self
            .committed
            .take()
            .filter(|prefix| {
                prefix.instance == snapshot.instance_id
                    && prefix.message_start == message_start
                    && Arc::ptr_eq(&prefix.messages, &snapshot.messages)
                    && Arc::ptr_eq(&prefix.steps, &log.steps)
                    && prefix.tasks == snapshot.tasks
                    && prefix.row_count <= self.rows.len()
            })
            .unwrap_or_else(|| self.rebuild_committed(&snapshot, &log, message_start));
        self.rows.truncate(prefix.row_count);

        let mut processes = prefix.remaining_processes.clone();
        let mut active = prefix.running;
        let step_count = prefix.step_count;
        self.committed = Some(prefix);
        let mut steps = log.steps[step_count..]
            .iter()
            .filter(|step| step.after >= message_start)
            .peekable();
        let mut next = snapshot.messages.len();
        let mut start = 0;
        for end in log
            .boundaries
            .iter()
            .copied()
            .chain([snapshot.partial_answer.len()])
        {
            if let Some(text) = snapshot.partial_answer.get(start..end)
                && !text.is_empty()
            {
                while let Some(step) = steps.next_if(|step| step.after <= next) {
                    active |= push_step(&mut self.rows, &mut processes, step);
                }
                self.rows.push(Row::Message(next, Role::Agent, text.into()));
                next += 1;
                start = end;
            }
        }
        for step in steps {
            active |= push_step(&mut self.rows, &mut processes, step);
        }
        if !active && let Some(tool) = snapshot.active_tool {
            self.rows.push(Row::Progress(Status::Running, tool.name));
        }
        for agent in log.agents.agents {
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
            self.rows.push(Row::Subagent(status, agent.id, label));
        }
        for task in snapshot.tasks {
            // Only live work without a visible launch needs a temporary row.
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
        if let SessionPhase::WaitingForAnswer(question) = snapshot.phase {
            self.rows
                .push(Row::Message(next, Role::Question, question.text));
            self.rows.extend(
                question
                    .options
                    .into_iter()
                    .map(|option| Row::OptionLabel(option.label)),
            );
        } else if log.waiting_permission {
            self.rows
                .push(Row::Progress(Status::Info, "Waiting for permission".into()));
        } else if log.working || snapshot.phase == SessionPhase::Running {
            self.rows
                .push(Row::Progress(Status::Running, "Agentor is working…".into()));
        }
        for (index, item) in log.queued.into_iter().enumerate() {
            self.rows.push(Row::Queued(index + 1, item));
        }
    }

    fn rebuild_committed(
        &mut self,
        snapshot: &SessionSnapshot,
        log: &Activity,
        message_start: usize,
    ) -> Committed {
        self.rows.clear();
        // Update the original process launch row rather than replaying a task at
        // the bottom. Cache the consumption of process statuses by prefix rows.
        let mut processes = snapshot
            .tasks
            .iter()
            .filter(|task| task.id.task_type == TaskType::Process)
            .map(|task| (task.id.local_number, task.status))
            .collect();
        let mut steps = log.steps.iter().enumerate().peekable();
        let mut running = false;
        for (index, item) in snapshot.messages.iter().enumerate().skip(message_start) {
            // Keep event order even if anchors are not monotonic (e.g. replay
            // near an interrupted turn). Only discard steps outside the window.
            while let Some((_, step)) =
                steps.next_if(|(_, step)| step.after <= index || step.after < message_start)
            {
                if step.after >= message_start {
                    running |= push_step(&mut self.rows, &mut processes, step);
                }
            }
            self.rows.push(match item {
                DialogueMessage::User(text) => Row::Message(index, Role::User, text.clone()),
                DialogueMessage::Agent(text) => Row::Message(index, Role::Agent, text.clone()),
                DialogueMessage::UserMedia { text, images } => {
                    Row::Media(index, text.clone(), images.clone())
                }
            });
        }
        Committed {
            instance: snapshot.instance_id,
            message_start,
            messages: snapshot.messages.clone(),
            steps: log.steps.clone(),
            tasks: snapshot.tasks.clone(),
            row_count: self.rows.len(),
            step_count: steps.peek().map_or(log.steps.len(), |(index, _)| *index),
            running,
            remaining_processes: processes,
        }
    }
}

fn push_step(rows: &mut Vec<Row>, processes: &mut HashMap<usize, TaskState>, step: &Step) -> bool {
    let status = step
        .process
        .and_then(|id| processes.remove(&id))
        .map(task_status)
        .unwrap_or(step.status);
    // Keep groups bounded: each group occupies a single virtual list row.
    let readable =
        |tool: &crate::activity::ToolDetail| tool.name == "read" && tool.images.is_empty();
    if status == Status::Done
        && let Some(tool) = step.tool.as_ref().filter(|tool| readable(tool))
        && let Some(last) = rows.last_mut()
    {
        match last {
            Row::Tool(Status::Done, _, prev) if readable(prev) => {
                *last = Row::Reads(vec![prev.clone(), tool.clone()]);
                return false;
            }
            Row::Reads(group) if group.len() < 12 => {
                group.push(tool.clone());
                return false;
            }
            _ => {}
        }
    }
    rows.push(match &step.tool {
        Some(tool) => Row::Tool(status, step.label.clone(), tool.clone()),
        None => Row::Progress(status, step.label.clone()),
    });
    step.status == Status::Running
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
