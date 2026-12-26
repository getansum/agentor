//! Open worker history without a session actor, command receipt or checkout lease.
use std::sync::atomic::{AtomicU64, Ordering};

use agentor_protocol::{RecordSeq, SessionInstanceId, Transcript};
use agentor_session_store::SessionSubscription;
use agentor_storage::Seq;
use tokio::sync::watch;

use super::*;

pub(super) struct ArchivedAgent {
    pub(super) member: Member,
    pub(super) tape: SessionTape,
    pub(super) launch: Seq,
    state: watch::Sender<SessionState>,
}

impl ArchivedAgent {
    pub(super) fn new(
        member: Member,
        tape: SessionTape,
        launch: Seq,
        phase: SessionPhase,
    ) -> Result<Self, CoordinationError> {
        // Live runtime instance IDs count up from one. History-only openings
        // count down from the other end to keep stale client tokens distinct.
        static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(u64::MAX);
        let state = watch::Sender::new(SessionState {
            instance_id: SessionInstanceId(NEXT_INSTANCE.fetch_sub(1, Ordering::Relaxed)),
            session_id: Some(worker_session_id(&member.instance_id)?.as_str().to_owned()),
            agent_id: Some(member.instance_id.0.clone()),
            opened_at: RecordSeq(tape.head().map_err(WorkerError::persistence)?.0),
            tasks: Vec::new(),
            active_command: None,
            queued_commands: Vec::new(),
            revision: 0,
            phase,
            active_tool: None,
            activity: None,
        });
        Ok(Self {
            member,
            tape,
            launch,
            state,
        })
    }

    pub(super) fn phase(&self) -> SessionPhase {
        self.state.borrow().phase.clone()
    }

    pub(super) fn check_instance(
        &self,
        instance: SessionInstanceId,
    ) -> Result<(), CoordinationError> {
        if self.state.borrow().instance_id != instance {
            return Err(CoordinationError::StaleAgentSession);
        }
        Ok(())
    }

    pub(super) fn subscribe(&self) -> Result<SessionSubscription, WorkerError> {
        SessionSubscription::new(self.tape.clone(), Seq(0), self.state.subscribe())
            .map_err(WorkerError::persistence)
    }

    pub(super) fn transcript(&self) -> Result<Transcript, WorkerError> {
        let records = self
            .tape
            .records(Seq(0))
            .map_err(WorkerError::persistence)?;
        Ok(Transcript::opened(&records, self.state.borrow().opened_at))
    }

    pub(super) fn view(&self) -> AgentView {
        AgentView {
            context_window: None,
            context: None,
            task_labels: Default::default(),
            state: self.state.borrow().clone(),
            pending: Vec::new(),
            coding: true,
            archived: true,
            live_tools: Vec::new(),
        }
    }

    pub(super) fn status(&self) -> Result<AgentStatus, WorkerError> {
        Ok(AgentStatus {
            member: self.member.clone(),
            phase: self.phase(),
            reply: self.transcript()?.last_reply().map(Into::into),
        })
    }
}
