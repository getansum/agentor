//! Background worker sessions and instance-scoped team membership.
//!
//! A worker is a full session with one writer, bound to one member instance
//! and a session ID. The runtime opens and owns the session; the handle only
//! observes and steers it through [`WorkerSession`].

pub use agentor_agents::AgentIdentityId;
pub use agentor_tools::builtin::team::CoordinationToolError;
pub use agentor_tools_host::tools::AgentMailbox;

/// Team types that callers of `BackgroundAgents` used to import from here.
pub use agentor_agents::{DirectMessage, WorkItemId, WorkOutcome};

use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use agentor_agents::{AgentInstanceId, Member, Team, TeamError};
use agentor_protocol::{
    CommandId, CommandResult, SessionCommand, SessionEvent, SessionPhase, SessionSnapshot,
};
use agentor_storage::SessionId;
use tokio::sync::broadcast;

use crate::{
    host::{PreparedSetup, PreparedWorker, TeamHost, WorkerBootstrap, WorkerRequest},
    session::{WorkerError, WorkerSession, WorkerTurn},
};

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("agent instance ID must not be blank")]
    EmptyInstanceId,
    #[error("agent identity ID must not be blank")]
    EmptyIdentityId,
    #[error("unknown open background agent {0:?}")]
    UnknownAgent(AgentInstanceId),
    #[error(transparent)]
    Team(#[from] TeamError),
    #[error(transparent)]
    Runtime(#[from] WorkerError),
    #[error(transparent)]
    Memory(#[from] agentor_tools_host::memory::MemoryError),
}

/// Owns a team's open background sessions. The coordinator remains a separate member
/// and may run its own foreground session. Membership, mail and the work board live
/// in the shared team; the host owns the session state and executes turns.
/// Call [`Self::close`] to release a session from that host explicitly.
pub struct BackgroundAgents {
    host: Arc<dyn TeamHost>,
    team: Arc<Team>,
    agents: BTreeMap<AgentInstanceId, AgentHandle>,
}

impl BackgroundAgents {
    pub fn new(host: Arc<dyn TeamHost>, team: Arc<Team>) -> Self {
        Self {
            host,
            team,
            agents: BTreeMap::new(),
        }
    }

    /// Opens a distinct session and registers its agent instance. The supplied session
    /// ID and workspace follow the same rules as other sessions; use the same session
    /// options to restore a journal, and a fresh instance ID to join an existing team.
    pub fn open(
        &mut self,
        member: Member,
        bootstrap: WorkerBootstrap<'_>,
        session_id: SessionId,
        journal_path: Option<PathBuf>,
    ) -> Result<AgentHandle, AgentError> {
        if self.agents.contains_key(&member.instance_id) {
            return Err(TeamError::MemberExists(member.instance_id).into());
        }
        let handle = AgentHandle::open(
            &self.host,
            &self.team,
            member,
            bootstrap,
            session_id,
            journal_path,
        )?;
        self.agents
            .insert(handle.member.instance_id.clone(), handle.clone());
        Ok(handle)
    }

    pub fn get(&self, id: &AgentInstanceId) -> Option<&AgentHandle> {
        self.agents.get(id)
    }

    pub fn list(&self) -> impl Iterator<Item = &AgentHandle> {
        self.agents.values()
    }

    pub fn coordinator(&self) -> AgentMailbox {
        AgentMailbox::coordinator(Arc::clone(&self.team))
    }

    /// Invalidates the session handles. A running command must finish or be cancelled
    /// and waited for first. The team retains its member, mail and work assignments;
    /// the coordinator can still unassign unfinished work.
    pub fn close(&mut self, id: &AgentInstanceId) -> Result<(), AgentError> {
        self.get(id)
            .ok_or_else(|| AgentError::UnknownAgent(id.clone()))?
            .close()?;
        self.agents.remove(id);
        Ok(())
    }
}

impl AgentHandle {
    pub(crate) fn open(
        host: &Arc<dyn TeamHost>,
        team: &Arc<Team>,
        member: Member,
        bootstrap: WorkerBootstrap<'_>,
        session_id: SessionId,
        journal_path: Option<PathBuf>,
    ) -> Result<Self, AgentError> {
        let reopen = journal_path.is_some() || member.identity_id.is_some();
        Self::open_with(
            team,
            member,
            session_id.clone(),
            reopen,
            |mailbox, member| {
                host.open_worker(WorkerRequest {
                    team: Arc::clone(team),
                    member,
                    mailbox,
                    session_id,
                    bootstrap,
                    journal_path,
                    reopen,
                })
            },
        )
    }

    #[doc(hidden)]
    pub fn open_prepared(
        host: &Arc<dyn TeamHost>,
        team: &Arc<Team>,
        member: Member,
        journal: (SessionId, Option<PathBuf>),
        setup: PreparedSetup,
        policy: agentor_core::PermissionPolicy,
        coding_project: Option<&std::path::Path>,
    ) -> Result<Self, AgentError> {
        let (session_id, journal_path) = journal;
        let persisted = journal_path.is_some();
        Self::open_with(
            team,
            member,
            session_id.clone(),
            persisted,
            |mailbox, member| {
                host.open_prepared(PreparedWorker {
                    team: Arc::clone(team),
                    member,
                    mailbox,
                    session_id,
                    journal_path,
                    setup,
                    policy,
                    coding_project,
                })
            },
        )
    }

    fn open_with(
        team: &Arc<Team>,
        member: Member,
        session_id: SessionId,
        reopen: bool,
        open: impl FnOnce(AgentMailbox, Member) -> Result<Arc<dyn WorkerSession>, AgentError>,
    ) -> Result<Self, AgentError> {
        if member.instance_id.0.trim().is_empty() {
            return Err(AgentError::EmptyInstanceId);
        }
        if !reopen
            && team
                .members()?
                .iter()
                .any(|existing| existing.instance_id == member.instance_id)
        {
            return Err(TeamError::MemberExists(member.instance_id).into());
        }

        let mailbox = AgentMailbox::new(Arc::clone(team), member.instance_id.clone());
        let session = open(mailbox.clone(), member.clone())?;
        Ok(Self {
            mailbox,
            member,
            session_id,
            session,
        })
    }

    pub(crate) fn close(&self) -> Result<(), AgentError> {
        self.session.close().map_err(AgentError::from)
    }
}

/// A full session with one writer, bound to one instance and a session ID.
#[derive(Clone)]
pub struct AgentHandle {
    member: Member,
    session_id: SessionId,
    session: Arc<dyn WorkerSession>,
    mailbox: AgentMailbox,
}

impl AgentHandle {
    pub(crate) fn cancel_command(&self, id: CommandId) {
        self.session.cancel_command(id);
    }

    #[doc(hidden)]
    pub fn session(&self) -> &Arc<dyn WorkerSession> {
        &self.session
    }

    pub(crate) fn phase(&self) -> SessionPhase {
        self.session.phase()
    }

    pub fn member(&self) -> &Member {
        &self.member
    }

    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    pub fn mailbox(&self) -> &AgentMailbox {
        &self.mailbox
    }

    pub fn snapshot(&self) -> SessionSnapshot {
        self.session.snapshot()
    }

    /// Subscribe before obtaining a snapshot. On lag, obtain another snapshot.
    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.session.subscribe()
    }

    /// Starts or continues a turn immediately; concurrent commands to this agent
    /// receive `WorkerError::Busy`. Other agents can continue independently.
    pub fn start(&self, input: SessionCommand) -> Result<AgentTurn, WorkerError> {
        Ok(self.wrap_turn(self.session.start(input)?))
    }

    pub(crate) fn start_pending(&self, id: u64) -> Result<AgentTurn, WorkerError> {
        Ok(self.wrap_turn(self.session.start_pending(id)?))
    }

    fn wrap_turn(&self, turn: WorkerTurn) -> AgentTurn {
        AgentTurn {
            instance_id: self.member.instance_id.clone(),
            turn,
        }
    }
}

/// A command receipt associated with its originating agent. Dropping the receipt
/// detaches it; cancellation is explicit and affects only this command.
pub struct AgentTurn {
    instance_id: AgentInstanceId,
    turn: WorkerTurn,
}

impl AgentTurn {
    pub(crate) fn command_id(&self) -> CommandId {
        self.turn.id
    }

    pub fn instance_id(&self) -> &AgentInstanceId {
        &self.instance_id
    }

    /// Waiting for input finishes this command, preserving the question in the
    /// agent's session. Continue the same turn with `SessionCommand::Answer`.
    pub async fn wait(self) -> Result<CommandResult, WorkerError> {
        self.turn.wait().await
    }
}
