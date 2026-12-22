//! Transcript projection and scroll policy. No window or runtime state.
use crate::activity::{Activity, Reasoning, Status, Step};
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
    /// Provider reasoning for the assistant message at the dialogue index `after`.
    Thinking(Arc<Reasoning>),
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
    /// Reasoning blocks already projected into the committed rows.
    reasoning_count: usize,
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
        let reasoning_count = prefix.reasoning_count;
        self.committed = Some(prefix);
        let mut steps = log.steps[step_count..]
            .iter()
            .filter(|step| step.after >= message_start)
            .peekable();
        // Reasoning and steps share one anchor per model step and one arrival
        // sequence; their merged order is the order the events arrived in.
        let mut reasoning = log.reasoning[reasoning_count..]
            .iter()
            .filter(|block| block.after >= message_start)
            .peekable();
        let mut next = snapshot.messages.len();
        let mut start = 0;
        // The trailing element closes the text that is still streaming.
        let streaming = std::iter::once(snapshot.partial_answer.len());
        for end in log.boundaries.iter().copied().chain(streaming) {
            // Blank prose is not a reply: providers sometimes emit an empty agent
            // message next to tool calls, and a bubble of whitespace is noise.
            if let Some(text) = snapshot.partial_answer.get(start..end)
                && !text.trim().is_empty()
            {
                // Reasoning and tools of a step are anchored to the message they precede.
                while let Some(entry) = take_entry(&mut reasoning, &mut steps, next) {
                    active |= push_entry(&mut self.rows, &mut processes, entry);
                }
                self.rows
                    .push(Row::Message(next, Role::Agent, text.to_owned()));
                next += 1;
                start = end;
            }
        }
        // Entries the streamed text has not consumed yet, in arrival order.
        while let Some(entry) = take_entry(&mut reasoning, &mut steps, usize::MAX) {
            active |= push_entry(&mut self.rows, &mut processes, entry);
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
        let mut steps = log.steps.iter().peekable();
        let mut reasoning = log.reasoning.iter().peekable();
        let mut running = false;
        for (index, item) in snapshot.messages.iter().enumerate().skip(message_start) {
            // Reasoning is display only; it is anchored like steps and never
            // journaled, so restored sessions simply have none. Entries anchored
            // inside the window appear above the message they precede; anchors
            // outside it are consumed silently.
            while let Some(entry) = take_entry(&mut reasoning, &mut steps, index) {
                if entry.anchor() >= message_start {
                    running |= push_entry(&mut self.rows, &mut processes, entry);
                }
            }
            // Committed messages are shown as recorded. A blank agent bubble is
            // noise, not a reply: providers sometimes emit empty messages.
            if matches!(item, DialogueMessage::Agent(text) if text.trim().is_empty()) {
                continue;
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
            reasoning_count: log.reasoning.len() - reasoning.by_ref().count(),
            tasks: snapshot.tasks.clone(),
            row_count: self.rows.len(),
            step_count: log.steps.len() - steps.by_ref().count(),
            running,
            remaining_processes: processes,
        }
    }
}

/// One activity entry in merged recording order.
enum Entry<'a> {
    Thinking(&'a Reasoning),
    Step(&'a Step),
}

impl Entry<'_> {
    fn anchor(&self) -> usize {
        match self {
            Entry::Thinking(block) => block.after,
            Entry::Step(step) => step.after,
        }
    }
}

/// Pop the next reasoning block or step anchored at or before `limit`. Entries
/// merge in recording order; the anchor only bounds how far a flush may reach,
/// so late replays with a lower anchor never jump ahead of earlier events.
fn take_entry<'a, R, S>(
    reasoning: &mut std::iter::Peekable<R>,
    steps: &mut std::iter::Peekable<S>,
    limit: usize,
) -> Option<Entry<'a>>
where
    R: Iterator<Item = &'a Reasoning>,
    S: Iterator<Item = &'a Step>,
{
    let block = reasoning.peek().map(|block| (block.order, block.after));
    let step = steps.peek().map(|step| (step.order, step.after));
    let (_, after) = match (block, step) {
        (Some(block), Some(step)) => {
            if block <= step {
                block
            } else {
                step
            }
        }
        (Some(block), None) => block,
        (None, Some(step)) => step,
        (None, None) => return None,
    };
    if after > limit {
        return None;
    }
    if block.is_some_and(|entry| step.is_none_or(|other| entry <= other)) {
        Some(Entry::Thinking(reasoning.next()?))
    } else {
        Some(Entry::Step(steps.next()?))
    }
}

/// Append one entry to the transcript; returns whether a step is still running.
fn push_entry(
    rows: &mut Vec<Row>,
    processes: &mut HashMap<usize, TaskState>,
    entry: Entry<'_>,
) -> bool {
    match entry {
        Entry::Thinking(block) => {
            rows.push(Row::Thinking(Arc::new(block.clone())));
            false
        }
        Entry::Step(step) => push_step(rows, processes, step),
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
