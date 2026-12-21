//! Full background sessions and instance-scoped team coordination.

pub use agentor_agents::AgentIdentityId;
pub use agentor_tools::builtin::team::CoordinationToolError;

#[cfg(test)]
mod tests;

use std::{collections::BTreeMap, sync::Arc};

use agentor_agents::{
    AgentInstanceId, DirectMessage, Member, Team, TeamError, WorkItem, WorkItemId, WorkOutcome,
};
use agentor_protocol::{CommandResult, SessionCommand, SessionEvent, SessionSnapshot};
use tokio::sync::broadcast;

use crate::{
    RunningTurn, Runtime, RuntimeError, SessionHandle, SessionId, SessionOptions, WorkspaceRoot,
    memory::{LocalMemory, MemoryError, MemoryScope, ScopeId},
    tools::Dispatcher,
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
    Runtime(#[from] RuntimeError),
    #[error(transparent)]
    Memory(#[from] MemoryError),
}

/// Owns a team's open background sessions. The coordinator remains a separate member
/// and may run its own foreground session. Membership, mail and the work board live
/// in the shared team; the runtime owns the session state and executes turns.
/// Call [`Self::close`] to release a session from that runtime explicitly.
pub struct BackgroundAgents {
    runtime: Arc<Runtime>,
    team: Arc<Team>,
    agents: BTreeMap<AgentInstanceId, AgentHandle>,
}

impl BackgroundAgents {
    pub fn new(runtime: Arc<Runtime>, team: Arc<Team>) -> Self {
        Self {
            runtime,
            team,
            agents: BTreeMap::new(),
        }
    }

    /// Opens a distinct session and registers its agent instance. The supplied session
    /// ID and workspace follow the same rules as other sessions; use the same session
    /// options to restore a journal, and a fresh instance ID to join an existing team.
    /// The caller selects the actual runtime profile through `SessionOptions`.
    /// An explicit member identity opens its own persistent project-local memory,
    /// independently of the profile, instance ID and conversation journal.
    pub fn open(
        &mut self,
        member: Member,
        options: SessionOptions<'_>,
    ) -> Result<AgentHandle, AgentError> {
        if self.agents.contains_key(&member.instance_id) {
            return Err(TeamError::MemberExists(member.instance_id).into());
        }
        let handle = AgentHandle::open(&self.runtime, &self.team, member, options)?;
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
        AgentMailbox {
            team: Arc::clone(&self.team),
            instance_id: self.team.coordinator().clone(),
        }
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
        runtime: &Runtime,
        team: &Arc<Team>,
        member: Member,
        options: SessionOptions<'_>,
    ) -> Result<Self, AgentError> {
        let reopen = options.journal_path.is_some() || member.identity_id.is_some();
        Self::open_with(
            team,
            member,
            options.id.clone(),
            reopen,
            |mailbox, member| {
                if let Some(identity) = &member.identity_id {
                    let policy = options.bootstrap.policy;
                    let directory = options.bootstrap.directory;
                    let mut setup =
                        crate::bootstrap(options.bootstrap).map_err(RuntimeError::from)?;
                    let mut dispatcher =
                        Dispatcher::new(&setup.workspace, policy).with_editing(setup.editing);
                    let scope = named_memory_scope(&setup.root, identity)?;
                    let database =
                        crate::project_data::prepare_project_memory_database(&setup.root)
                            .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
                    let memory = LocalMemory::open(database, scope)?;
                    dispatcher
                        .attach_memory(&mut setup.session, memory.clone())
                        .map_err(RuntimeError::from)?;
                    crate::project_memory::attach(
                        &mut setup.session,
                        setup.root.as_path().to_owned(),
                        Some(memory),
                    );
                    let journal = options.journal_path.map(|path| directory.join(path));
                    return runtime.register_prepared(
                        setup,
                        dispatcher,
                        options.id,
                        (journal, options.history),
                        Some(mailbox),
                        || team.admit_member(member).map_err(AgentError::from),
                    );
                }
                runtime.open_session_with_mailbox(options, mailbox, || {
                    if reopen {
                        team.admit_member(member)
                    } else {
                        team.add_member(member)
                    }
                })
            },
        )
    }

    pub(crate) fn open_prepared(
        runtime: &Runtime,
        team: &Arc<Team>,
        member: Member,
        journal: (SessionId, Option<std::path::PathBuf>),
        setup: crate::Setup,
        policy: crate::PermissionPolicy,
        coding_project: Option<&std::path::Path>,
    ) -> Result<Self, AgentError> {
        let dispatcher = Dispatcher::new(&setup.workspace, policy).with_editing(setup.editing);
        let dispatcher = if let Some(project) = coding_project {
            dispatcher.for_coding_worker(project)
        } else {
            dispatcher
        };
        let (session_id, journal_path) = journal;
        let persisted = journal_path.is_some();
        Self::open_with(
            team,
            member,
            session_id.clone(),
            persisted,
            |mailbox, member| {
                runtime.register_prepared(
                    setup,
                    dispatcher,
                    session_id,
                    (journal_path, None),
                    Some(mailbox),
                    || {
                        if persisted {
                            team.admit_member(member)
                        } else {
                            team.add_member(member)
                        }
                        .map_err(AgentError::from)
                    },
                )
            },
        )
    }

    fn open_with(
        team: &Arc<Team>,
        member: Member,
        session_id: SessionId,
        reopen: bool,
        open: impl FnOnce(AgentMailbox, Member) -> Result<SessionHandle, AgentError>,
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

        let mailbox = AgentMailbox {
            team: Arc::clone(team),
            instance_id: member.instance_id.clone(),
        };
        let session = open(mailbox.clone(), member.clone())?;
        Ok(Self {
            mailbox,
            member,
            session_id,
            session,
        })
    }

    pub(crate) fn close(&self) -> Result<(), AgentError> {
        // Foreground replacements may share the team but use a fresh registry.
        match self.session.runtime().close_session(&self.session) {
            Ok(()) | Err(RuntimeError::Closed) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

fn named_memory_scope(
    root: &WorkspaceRoot,
    identity: &AgentIdentityId,
) -> Result<MemoryScope, AgentError> {
    if identity.0.trim().is_empty() {
        return Err(AgentError::EmptyIdentityId);
    }
    // Copies of the database in another workspace must not expose this scope.
    let project = blake3::hash(root.as_path().as_os_str().as_encoded_bytes());
    Ok(MemoryScope::Agent {
        project: ScopeId::new(project.to_hex().as_str())?,
        agent: ScopeId::new(&identity.0)?,
    })
}

/// A full session with one writer, bound to one instance and a session ID.
#[derive(Clone)]
pub struct AgentHandle {
    member: Member,
    session_id: SessionId,
    session: SessionHandle,
    mailbox: AgentMailbox,
}

impl AgentHandle {
    pub(crate) fn cancel_command(&self, id: agentor_protocol::CommandId) {
        self.session.cancel_command(id);
    }

    pub(crate) fn session(&self) -> &SessionHandle {
        &self.session
    }

    pub(crate) fn phase(&self) -> agentor_protocol::SessionPhase {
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
    /// receive `RuntimeError::Busy`. Other agents can continue independently.
    pub fn start(&self, input: SessionCommand) -> Result<AgentTurn, RuntimeError> {
        self.wrap_turn(self.session.try_submit(input)?)
    }

    pub(crate) fn start_pending(&self, id: u64) -> Result<AgentTurn, RuntimeError> {
        self.wrap_turn(self.session.try_submit_pending(id)?)
    }

    fn wrap_turn(&self, turn: RunningTurn) -> Result<AgentTurn, RuntimeError> {
        Ok(AgentTurn {
            instance_id: self.member.instance_id.clone(),
            turn,
        })
    }
}

/// A command receipt associated with its originating agent. Dropping the receipt
/// detaches it; cancellation is explicit and affects only this command.
pub struct AgentTurn {
    instance_id: AgentInstanceId,
    turn: RunningTurn,
}

impl AgentTurn {
    pub(crate) fn command_id(&self) -> agentor_protocol::CommandId {
        self.turn.id()
    }

    pub fn instance_id(&self) -> &AgentInstanceId {
        &self.instance_id
    }

    pub fn cancel(&self) {
        self.turn.cancel();
    }

    pub fn is_finished(&self) -> bool {
        self.turn.is_finished()
    }

    /// Waiting for input finishes this command, preserving the question in the
    /// agent's session. Continue the same turn with `SessionCommand::Answer`.
    pub async fn wait(self) -> Result<CommandResult, RuntimeError> {
        self.turn.wait().await
    }
}

/// Instance-scoped inbox, outbox and work-board operations. The actor identity
/// comes from the endpoint rather than a command argument.
#[derive(Clone)]
pub struct AgentMailbox {
    team: Arc<Team>,
    instance_id: AgentInstanceId,
}

impl AgentMailbox {
    /// Definitions to advertise only on sessions with a bound mailbox.
    pub fn tool_definitions() -> [agentor_model::ToolDefinition; 7] {
        agentor_tools::builtin::team::definitions()
    }

    /// Dispatches a coordination tool as this member, or returns `None` for other tools.
    pub fn invoke_tool(
        &self,
        call: &agentor_model::ToolCall,
    ) -> Result<Option<serde_json::Value>, CoordinationToolError> {
        agentor_tools::builtin::team::invoke(&self.team, &self.instance_id, call)
    }

    pub(crate) fn coordinator(team: Arc<Team>) -> Self {
        Self {
            instance_id: team.coordinator().clone(),
            team,
        }
    }
    pub(crate) fn recipients(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "coordinator": self.team.coordinator().0,
            "available": self.team.members().ok()?.into_iter().take(32).map(|m| m.instance_id.0).collect::<Vec<_>>()
        }))
    }

    pub(crate) fn instance_id(&self) -> &AgentInstanceId {
        &self.instance_id
    }

    pub fn send(&self, to: AgentInstanceId, body: String) -> Result<(), TeamError> {
        self.team.send_direct(DirectMessage {
            from: self.instance_id.clone(),
            to,
            body,
        })
    }

    pub fn receive(&self) -> Result<Option<DirectMessage>, TeamError> {
        self.team.receive_direct(&self.instance_id)
    }

    pub fn peek(&self) -> Result<Option<DirectMessage>, TeamError> {
        self.team.peek_direct(&self.instance_id)
    }

    pub(crate) fn unread(&self) -> Result<usize, TeamError> {
        self.team.unread(&self.instance_id)
    }

    pub(crate) fn subscribe(&self) -> tokio::sync::watch::Receiver<()> {
        self.team.subscribe()
    }

    pub(crate) fn settle_mail(&self, session: &agentor_core::Session) -> Result<(), TeamError> {
        let receipts = session
            .tool_results()
            .filter(|(name, _)| *name == "team_receive")
            .filter_map(|(_, raw)| {
                serde_json::from_str::<serde_json::Value>(raw).ok()?["delivery"].as_u64()
            });
        self.team.settle_mail(&self.instance_id, receipts)
    }

    pub fn members(&self) -> Result<Vec<Member>, TeamError> {
        self.team.members()
    }

    pub fn work_items(&self) -> Result<Vec<WorkItem>, TeamError> {
        self.team.work_items()
    }

    pub fn claim(&self, item: &WorkItemId) -> Result<(), TeamError> {
        self.team.claim_work_item(&self.instance_id, item)
    }

    pub fn finish(
        &self,
        item: &WorkItemId,
        outcome: WorkOutcome,
        artifacts: Vec<String>,
    ) -> Result<(), TeamError> {
        self.team
            .finish_work_item(&self.instance_id, item, outcome, artifacts)
    }
}
