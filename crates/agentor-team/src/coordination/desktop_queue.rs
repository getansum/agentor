//! Pending chat messages are owned by the managed worker, not by a view or an
//! actor command slot. Only promotion creates a tracked turn and journal entry.

use std::collections::VecDeque;

use agentor_protocol::{ImageRef, SessionInstanceId};

use super::*;

#[derive(Default)]
#[doc(hidden)]
pub struct AgentQueue {
    next: u64,
    pub waiting: VecDeque<QueuedMessage>,
    watched: Option<CommandId>,
    pub(super) guidance_scope: Option<ExternalActions>,
}

#[doc(hidden)]
pub struct QueuedMessage {
    sequence: u64,
    pub message: Message,
    scope: Option<ExternalActions>,
}

#[doc(hidden)]
pub struct Message {
    pub text: String,
    pub images: Vec<ImageRef>,
}

impl Message {
    fn new(input: SessionCommand) -> Result<Self, CoordinationError> {
        let (text, images) = match input {
            SessionCommand::Send(text) => (text, Vec::new()),
            SessionCommand::SendImages { text, images } => (text, images),
            _ => return Err(CoordinationError::InvalidWorkerMessage),
        };
        Self::validate(&text, &images)?;
        Ok(Self { text, images })
    }

    fn validate(text: &str, images: &[ImageRef]) -> Result<(), CoordinationError> {
        if text.trim().is_empty() && images.is_empty() {
            return Err(CoordinationError::EmptyWorkerMessage);
        }
        Ok(())
    }

    fn command(&self) -> SessionCommand {
        if self.images.is_empty() {
            SessionCommand::Send(self.text.clone())
        } else {
            SessionCommand::SendImages {
                text: self.text.clone(),
                images: self.images.clone(),
            }
        }
    }
}

impl AgentQueue {
    pub(super) fn is_empty(&self) -> bool {
        self.waiting.is_empty()
    }
}

impl Coordination {
    /// Send a message (text and/or images) to this opening of a managed worker.
    /// A running turn or pending question defers the message. Answers, resume,
    /// and skill commands must go through their own APIs.
    pub fn send_agent(
        &self,
        id: &AgentInstanceId,
        instance: SessionInstanceId,
        input: SessionCommand,
    ) -> Result<(), CoordinationError> {
        let mut agents = self.agents()?;
        let agent = lookup_instance(&mut agents, id, instance)?;
        Self::check_follow_up(agent)?;
        let message = Message::new(input)?;
        tokio::runtime::Handle::try_current().map_err(|_| WorkerError::NoExecutor)?;
        let busy = agent
            .turn
            .as_ref()
            .is_some_and(|turn| turn.done.clone().now_or_never().is_none());
        let phase = agent.handle.phase();
        if matches!(phase, SessionPhase::Failed) {
            return Err(WorkerError::ReopenRequired.into());
        }
        let state = agent.handle.session().state();
        let session = agent.handle.session();
        let (paused, _) = session.queued_input();
        if busy
            && phase == SessionPhase::Running
            && state.active_command == agent.turn.as_ref().map(|turn| turn.id)
            && state.queued_commands.is_empty()
            && agent.queue.is_empty()
            && !paused
        {
            // Подсказка на границе пакета: рантайм пишет steering_admitted
            // в ленту сессии и исполняет без нового хода.
            session
                .steer(message.text, message.images)
                .map_err(|error| WorkerError::Persistence(error.to_string()))?;
            agent.queue.guidance_scope = self.1.clone();
            self.watch_agent_queue(id, agent);
            return Ok(());
        }
        let can_start = !busy && matches!(phase, SessionPhase::Idle);
        if can_start && !Self::worker_has_queued_input(agent) {
            return self.start_managed(agent, id, message.command());
        }
        // Do not accept input behind a command with no managed receipt to drive
        // the handoff. Managed kickoff, start, answer and resume all keep one.
        if !busy && matches!(phase, SessionPhase::Running) {
            return Err(WorkerError::Busy.into());
        }
        let sequence = agent
            .queue
            .next
            .checked_add(1)
            .ok_or(CoordinationError::WorkerQueueExhausted)?;
        // A new send while idle can restart a queue paused by cancellation or a
        // non-terminal error. It must not jump ahead of older accepted entries.
        if can_start {
            Self::promote_agent_queue(&self.team(), id, agent)?;
        }
        agent.queue.next = sequence;
        agent.queue.waiting.push_back(QueuedMessage {
            sequence,
            message,
            scope: self.1.clone(),
        });
        self.watch_agent_queue(id, agent);
        Ok(())
    }

    /// Pending messages in admission order (sequence, text, attachment count).
    /// The running command is tracked separately from these editable entries.
    pub fn agent_queue(
        &self,
        id: &AgentInstanceId,
        instance: SessionInstanceId,
    ) -> Result<Vec<(u64, String, usize)>, CoordinationError> {
        let mut agents = self.agents()?;
        if let Some(agent) = self.archives(&agents)?.get(id) {
            agent.check_instance(instance)?;
            return Ok(Vec::new());
        }
        let agent = lookup_instance(&mut agents, id, instance)?;
        Ok(agent
            .queue
            .waiting
            .iter()
            .map(|entry| {
                (
                    entry.sequence,
                    entry.message.text.clone(),
                    entry.message.images.len(),
                )
            })
            .collect())
    }

    /// Edit the text (leaving attachments unchanged), or remove just this row.
    /// Promotion and editing share the agent lock; a running turn is never edited
    /// or cancelled by this operation.
    pub fn change_agent_queue(
        &self,
        id: &AgentInstanceId,
        instance: SessionInstanceId,
        sequence: u64,
        text: Option<String>,
    ) -> Result<(), CoordinationError> {
        let mut agents = self.agents()?;
        let agent = lookup_instance(&mut agents, id, instance)?;
        Self::check_follow_up(agent)?;
        let index = agent
            .queue
            .waiting
            .iter()
            .position(|entry| entry.sequence == sequence)
            .ok_or(CoordinationError::UnknownWorkerMessage(sequence))?;
        if let Some(text) = text {
            let message = &mut agent.queue.waiting[index].message;
            Message::validate(&text, &message.images)?;
            message.text = text;
        } else {
            agent.queue.waiting.remove(index);
        }
        Ok(())
    }

    pub(super) fn worker_has_queued_input(agent: &ManagedAgent) -> bool {
        let (paused, pending) = agent.handle.session().queued_input();
        !agent.queue.is_empty() || (!paused && !pending.is_empty())
    }

    pub fn change_agent_guidance(
        &self,
        id: &AgentInstanceId,
        instance: SessionInstanceId,
        sequence: u64,
        text: Option<String>,
    ) -> Result<(), CoordinationError> {
        let mut agents = self.agents()?;
        let agent = lookup_instance(&mut agents, id, instance)?;
        Self::check_follow_up(agent)?;
        let session = agent.handle.session();
        let changed = match text {
            Some(text) => {
                let (_, items) = session.queued_input();
                let item = items
                    .iter()
                    .find(|item| item.id == sequence)
                    .ok_or(CoordinationError::UnknownWorkerMessage(sequence))?;
                Message::validate(&text, &item.images)?;
                session
                    .edit_queued_input(sequence, text)
                    .map_err(|error| WorkerError::Persistence(error.to_string()))?
            }
            None => session
                .remove_queued_input(sequence)
                .map_err(|error| WorkerError::Persistence(error.to_string()))?,
        };
        if changed {
            Ok(())
        } else {
            Err(CoordinationError::UnknownWorkerMessage(sequence))
        }
    }

    pub(super) fn watch_agent_queue(&self, id: &AgentInstanceId, agent: &mut ManagedAgent) {
        Self::watch_queue(&self.0, id, agent);
    }

    fn watch_queue(state: &Arc<TeamState>, id: &AgentInstanceId, agent: &mut ManagedAgent) {
        let Some(turn) = agent.turn.as_ref().filter(|turn| {
            Self::worker_has_queued_input(agent) && agent.queue.watched != Some(turn.id)
        }) else {
            return;
        };
        agent.queue.watched = Some(turn.id);
        let state = Arc::downgrade(state);
        let id = id.clone();
        let instance = agent.handle.session().instance_id();
        let turn = turn.clone();
        // The observer can wait through view switches but cannot own the worker
        // registry. Re-resolve instance and receipt under the lock before acting.
        tokio::spawn(
            async move {
                if !matches!(turn.done.await, Ok(true)) {
                    return;
                }
                let Some(state) = state.upgrade() else {
                    return;
                };
                let Ok(mut agents) = state.agents.lock() else {
                    return;
                };
                let Ok(agent) = lookup_instance(&mut agents, &id, instance) else {
                    return;
                };
                if agent.turn.as_ref().is_none_or(|active| active.id != turn.id)
                    || !matches!(agent.handle.phase(), SessionPhase::Idle)
                {
                    return;
                }
                if let Err(error) = Self::promote_agent_queue(&state.team, &id, agent) {
                    // Keep the row for inspection, editing or removal. Do not
                    // retry a rejected start in a loop or replace its receipt.
                    agentor_diagnostics::warn!(event = "worker_queue_start_failed", worker = %id.0, %error);
                    return;
                }
                Self::watch_queue(&state, &id, agent);
            }
            .in_current_span(),
        );
    }

    fn promote_agent_queue(
        team: &LocalTeam,
        id: &AgentInstanceId,
        agent: &mut ManagedAgent,
    ) -> Result<(), CoordinationError> {
        let (paused, pending) = agent.handle.session().queued_input();
        if !paused && !pending.is_empty() {
            let scope = agent.queue.guidance_scope.clone();
            return Self::start_tracked(team, scope.as_ref(), agent, id, None);
        }
        if let Some(head) = agent.queue.waiting.front() {
            let command = head.message.command();
            let scope = head.scope.clone();
            Self::start_tracked(team, scope.as_ref(), agent, id, Some(command))?;
            agent.queue.waiting.pop_front();
        }
        Ok(())
    }
}

fn lookup_instance<'a>(
    agents: &'a mut BTreeMap<AgentInstanceId, ManagedAgent>,
    id: &AgentInstanceId,
    instance: SessionInstanceId,
) -> Result<&'a mut ManagedAgent, CoordinationError> {
    let agent = lookup(agents, id)?;
    if agent.handle.session().instance_id() != instance {
        return Err(CoordinationError::StaleAgentSession);
    }
    Ok(agent)
}
