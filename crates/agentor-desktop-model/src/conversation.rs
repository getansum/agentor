//! Transcript projection and scroll policy. No window or runtime state.
use crate::activity::{Activity, Status};
use agentor_protocol::{DialogueMessage, SessionPhase, SessionSnapshot, TaskState, TaskType};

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
    OptionLabel(String),
    Progress(Status, String),
}

#[derive(Default)]
pub struct ViewModel {
    pub session: Option<i64>,
    pub rows: Vec<Row>,
    pub activity: Activity,
}

impl ViewModel {
    /// Returns whether to follow the end after replacing the transcript.
    pub fn sync(
        &mut self,
        session: Option<i64>,
        snapshot: Option<SessionSnapshot>,
        submitted: bool,
        distance_from_bottom: f32,
    ) -> bool {
        let follow =
            self.session != session || submitted || Self::near_bottom(distance_from_bottom);
        self.session = session;
        self.rows.clear();
        if let Some(snapshot) = snapshot {
            self.project(snapshot);
        }
        follow
    }

    pub fn near_bottom(distance: f32) -> bool {
        distance <= 4.
    }

    fn project(&mut self, mut snapshot: SessionSnapshot) {
        let log = std::mem::take(&mut self.activity);
        let mut start = 0;
        for end in log
            .boundaries
            .into_iter()
            .chain([snapshot.partial_answer.len()])
        {
            if let Some(text) = snapshot.partial_answer.get(start..end)
                && !text.is_empty()
            {
                snapshot.messages.push(DialogueMessage::Agent(text.into()));
                start = end;
            }
        }
        let next = snapshot.messages.len();
        // Tasks are a session snapshot, not chronological events. Update the
        // original shell/exec rows instead of replaying history at the bottom.
        let mut processes: std::collections::HashMap<_, _> = snapshot
            .tasks
            .iter()
            .filter(|task| task.id.task_type == TaskType::Process)
            .map(|task| (task.id.local_number, task.status))
            .collect();
        let mut steps = log.steps.into_iter().peekable();
        let mut active = false;
        for (index, item) in snapshot
            .messages
            .into_iter()
            .map(Some)
            .chain([None])
            .enumerate()
        {
            while let Some(step) = steps.next_if(|step| step.after <= index || item.is_none()) {
                active |= step.status == Status::Running;
                let status = step
                    .process
                    .and_then(|id| processes.remove(&id))
                    .map(task_status)
                    .unwrap_or(step.status);
                self.rows.push(Row::Progress(status, step.label));
            }
            match item {
                Some(DialogueMessage::User(text)) => {
                    self.rows.push(Row::Message(index, Role::User, text))
                }
                Some(DialogueMessage::Agent(text)) => {
                    self.rows.push(Row::Message(index, Role::Agent, text))
                }
                None => (),
            }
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
            self.rows.push(Row::Progress(
                status,
                format!(
                    "Agent {} · {} · {}",
                    agent.id,
                    agent.profile,
                    agent.status()
                ),
            ));
        }
        for task in snapshot.tasks {
            // Only live work without a known launch needs a temporary row.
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
