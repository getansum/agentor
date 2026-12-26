//! Runtime-wide local team and managed background sessions.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, Weak},
};

use agentor_core::{PermissionMode, PermissionPolicy};
use agentor_diagnostics::Instrument;
use agentor_protocol::{AnswerQuestion, CommandId, SessionCommand, SessionState};
use agentor_protocol::{AttemptId, QuestionId, SessionPhase};
use agentor_storage::SessionId;
use futures_util::{
    FutureExt,
    future::{BoxFuture, Shared},
};

pub use crate::effects::{ExternalAction, ExternalActionError};
use crate::{
    agents::{AgentError, AgentHandle, AgentIdentityId, AgentTurn},
    effects::{ExternalActionAttempt, ExternalActionStatus, ExternalActions},
    host::{DelegationSettings, PreparedSession, TeamHost, WorkerBootstrap},
    session::{DelegationContext, WorkerError, WorkerSession},
    tape::SessionTape,
    team::{AgentInstanceId, AgentProfileId, LocalTeam, LocalTeamError, Member},
};
pub use agentor_protocol::{ExternalActionKind, WorkItemPublication};
pub use agentor_tools_host::tools::{ParseAnswerError, parse_answer};

mod archive;
pub mod coding;
mod desktop_queue;
pub mod host;
mod recovery;
pub use coding::worker_diff;
pub use coding::{WorkerCheckoutStatus, WorkerLaunch};
pub use host::model_delegation;

pub struct TeamState {
    host: Arc<dyn TeamHost>,
    usage: Arc<Mutex<agentor_model::TokenUsage>>,
    team: LocalTeam,
    agents: Mutex<BTreeMap<AgentInstanceId, ManagedAgent>>,
    // Always access under the live registry lock, then the archive lock.
    archives: Mutex<BTreeMap<AgentInstanceId, archive::ArchivedAgent>>,
}

impl TeamState {
    fn empty(host: Arc<dyn TeamHost>, usage: Arc<Mutex<agentor_model::TokenUsage>>) -> Self {
        Self {
            host,
            usage,
            team: LocalTeam::default(),
            agents: Mutex::default(),
            archives: Mutex::default(),
        }
    }
}

#[doc(hidden)]
pub struct ManagedAgent {
    pub handle: AgentHandle,
    pub turn: Option<TrackedTurn>,
    pub coding: Option<coding::CodingWork>,
    pub queue: desktop_queue::AgentQueue,
}

// Waiting must not consume the cancellation capability, even when a host
// abandons the wait future or several hosts await the same command.
#[derive(Clone)]
pub struct TrackedTurn {
    pub id: CommandId,
    owner_attempt: Option<AttemptId>,
    continued_question: Option<(AttemptId, QuestionId)>,
    pub done: Shared<BoxFuture<'static, Result<bool, Arc<WorkerError>>>>,
}

struct WorkerNotice {
    mailbox: crate::agents::AgentMailbox,
    coordinator: AgentInstanceId,
    item: Option<String>,
}

impl WorkerNotice {
    fn new(
        handle: &AgentHandle,
        team: &crate::team::Team,
        work: Option<&coding::CodingWork>,
    ) -> Self {
        Self {
            mailbox: handle.mailbox().clone(),
            coordinator: team.coordinator().clone(),
            item: work.map(|work| work.item().0.clone()),
        }
    }

    fn send(&self, attempt: &AttemptId, status: &str, reason: &str, next: &str) {
        let body = serde_json::json!({"event":"worker_outcome", "item":self.item, "attempt":attempt.as_str(),
            "status":status, "reason":reason, "next_action":next});
        if let Err(error) = self
            .mailbox
            .send(self.coordinator.clone(), body.to_string())
        {
            agentor_diagnostics::warn!(event = "worker_notice_failed", %error, attempt_id = attempt.as_str());
        }
    }
}

impl TrackedTurn {
    fn monitor(&self) {
        let done = self.done.clone();
        tokio::spawn(
            async move {
                let _ = done.await;
            }
            .in_current_span(),
        );
    }

    fn observe_with_tape(
        turn: AgentTurn,
        attempt: Option<ExternalActionAttempt>,
        freeze: Option<coding::FreezeResult>,
        notice: Option<WorkerNotice>,
        tape: Option<SessionTape>,
    ) -> Self {
        let attempt_id = attempt.as_ref().map(|attempt| attempt.id().clone());
        let continued_question = attempt.as_ref().and_then(|attempt| {
            let action = attempt.action();
            action.parent_id.clone().zip(action.question_id)
        });
        Self {
            id: turn.command_id(),
            owner_attempt: attempt_id.clone(),
            continued_question,
            done: async move {
                let result = turn.wait().await;
                if matches!(result, Err(WorkerError::Cancelled))
                    && let (Some(tape), Some(id)) = (&tape, &attempt_id)
                    && recovery::retained_checkpoint(tape, id)
                {
                    return result.map(|_| false).map_err(Arc::new);
                }
                let ready = matches!(
                    &result,
                    Ok(agentor_protocol::CommandResult::Completed {
                        finish_reason: agentor_protocol::FinishReason::Stop,
                        ..
                    })
                );
                // Execution and handoff are separate outcomes. Never turn a saved
                // question or a cancellation into a failure to write a checkpoint.
                let snapshot_error = if let Some(freeze) = &freeze {
                    let id = attempt_id.clone().ok_or_else(|| Arc::new(WorkerError::Persistence("missing coding attempt".into())))?;
                    freeze.save(&id, ready).err().map(|error| {
                        agentor_diagnostics::warn!(event="worker_snapshot_failed", attempt_id = id.as_str(), %error);
                        error.to_string()
                    })
                } else {
                    None
                };
                if let Some(attempt) = attempt {
                    use agentor_protocol::CommandResult;
                    let status = match &result {
                        Ok(CommandResult::Completed { .. }) if ready => {
                            Some(ExternalActionStatus::Completed)
                        }
                        Ok(CommandResult::Completed { .. }) => Some(ExternalActionStatus::Failed),
                        Ok(CommandResult::WaitingForAnswer(_)) => {
                            Some(ExternalActionStatus::NeedsInput)
                        }
                        Err(WorkerError::Cancelled) => Some(ExternalActionStatus::Cancelled),
                        Err(WorkerError::Persistence(_)) => None,
                        Err(_) => Some(ExternalActionStatus::Failed),
                    };
                    if let Some(status) = status {
                        let reply = match &result {
                            Ok(CommandResult::Completed { text, .. }) => text
                                .as_ref()
                                .map(|text| agentor_executor::command::retain_worker_reply(&attempt, text)),
                            _ => None,
                        };
                        agentor_diagnostics::info!(
                            event = "worker_outcome",
                            attempt_id = attempt.id().as_str(),
                            ?status,
                            has_report = reply.is_some()
                        );
                        let opened = match &result {
                            Ok(CommandResult::WaitingForAnswer(question)) => Some(question.id),
                            _ => None,
                        };
                        attempt.finish_worker(status, reply, opened).map_err(|error| {
                            Arc::new(WorkerError::Persistence(error.to_string()))
                        })?;
                    }
                }
                if ready && let Some(freeze) = freeze
                    && let Some(error) = snapshot_error.or_else(|| freeze.submit().err().map(|e| e.to_string()))
                {
                    if let (Some(notice), Some(id)) = (&notice, &attempt_id) {
                        notice.send(id, "handoff_failed", "worker stopped without a confirmed submission", "inspect agent_status and agent_diff before team_rework");
                    }
                    return Err(Arc::new(WorkerError::Persistence(format!("worker handoff failed: {error}; inspect agent_status and agent_diff"))));
                }
                if let (Some(notice), Some(attempt_id)) = (&notice, &attempt_id) {
                    use agentor_protocol::CommandResult;
                    let (status, reason, next) = match &result {
                        Ok(CommandResult::WaitingForAnswer(_)) => ("needs_input", "worker saved a question", "answer the worker's saved question"),
                        Ok(CommandResult::Completed { .. }) if ready => ("completed", "worker finished", "collect with agent_wait and review the result"),
                        Err(WorkerError::Cancelled) => ("cancelled", "worker command cancelled", "review partial changes with agent_status and agent_diff before team_rework"),
                        Err(WorkerError::Persistence(_)) => ("outcome_unknown", "worker could not confirm durable state", "inspect saved state; do not repeat the operation"),
                        _ => ("failed", "worker did not finish successfully", "inspect agent_status before team_rework"),
                    };
                    notice.send(attempt_id, status, reason, next);
                }
                result.map(|_| ready).map_err(Arc::new)
            }
            .boxed()
            .shared(),
        }
    }
}

impl Drop for ManagedAgent {
    fn drop(&mut self) {
        if let Some(turn) = &self.turn {
            self.handle.cancel_command(turn.id);
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CoordinationError {
    #[error(transparent)]
    Host(#[from] Box<dyn std::error::Error + Send + Sync>),
    #[error("a team member cannot be rebound as a coordinator")]
    AlreadyBound,
    #[error("the delegated prompt must contain text")]
    InvalidPrompt,
    #[error("cannot prepare isolated worker {worker:?}: {reason}")]
    PrepareWorker { worker: String, reason: String },
    #[error("unknown worker profile {0:?}; use a configured profile or omit profile to inherit")]
    UnknownWorkerProfile(String),
    #[error("unknown model {0:?}; use provider/alias")]
    UnknownModel(String),
    #[error("automatic delegation is disabled for a workspace explicitly marked untrusted")]
    UntrustedWorkspace,
    #[error(transparent)]
    Team(#[from] LocalTeamError),
    #[error(transparent)]
    Agent(#[from] AgentError),
    #[error(transparent)]
    Runtime(#[from] WorkerError),
    #[error(transparent)]
    Worker(#[from] Arc<WorkerError>),
    #[error(transparent)]
    InvalidSessionId(#[from] agentor_storage::InvalidSessionId),
    #[error(transparent)]
    Answer(#[from] ParseAnswerError),
    #[error("Agent {:?} is not waiting for an answer.", .0.0)]
    NotWaiting(AgentInstanceId),
    #[error("Agent {:?} is waiting for question {}.", .0.0, .1.0)]
    WrongQuestion(AgentInstanceId, QuestionId),
    #[error("Agent {:?} has no turn to cancel.", .0.0)]
    NoTurn(AgentInstanceId),
    #[error("Agent {:?} has no running turn to cancel.", .0.0)]
    AlreadyFinished(AgentInstanceId),
    #[error("the worker session has changed")]
    StaleAgentSession,
    #[error("expected a worker message, not a continuation or skill command")]
    InvalidWorkerMessage,
    #[error("the worker message must contain text or images")]
    EmptyWorkerMessage,
    #[error("worker queue entry {0} is no longer pending")]
    UnknownWorkerMessage(u64),
    #[error("worker queue sequence exhausted")]
    WorkerQueueExhausted,
}

pub struct AgentSummary {
    pub member: Member,
    pub phase: SessionPhase,
}

pub struct AgentStatus {
    pub member: Member,
    pub phase: SessionPhase,
    /// The worker's latest accepted reply.
    pub reply: Option<String>,
}

pub struct AgentView {
    pub context_window: Option<u64>,
    pub context: Option<agentor_core::ContextReport>,
    pub task_labels: std::collections::HashMap<agentor_protocol::TaskIdentity, String>,
    pub state: SessionState,
    pub pending: Vec<crate::session::PendingMessage>,
    pub coding: bool,
    /// A tape-backed opening with no runtime actor or executable commands.
    pub archived: bool,
    pub live_tools: Vec<(String, [String; 2])>,
}

/// Views share the team's registry and receipts. Dropping one view leaves
/// work running; dropping the last runtime owner requests cancellation of all
/// turns. The owner is the foreground session whose tape records the workers.
#[derive(Clone)]
pub struct Coordination(
    Arc<TeamState>,
    Option<ExternalActions>,
    Option<Arc<dyn WorkerSession>>,
);

impl TeamState {
    /// An empty team served by `host`.
    pub fn new(host: Arc<dyn TeamHost>) -> Self {
        Self::empty(host, Arc::default())
    }

    /// An empty team for a worker session: the same host and usage meter as
    /// `owner`, and no board or workers of its own, so a worker never
    /// observes its owner's workers.
    pub fn fork(host: Arc<dyn TeamHost>, owner: &Self) -> Self {
        Self::empty(host, owner.usage())
    }

    /// The host that opens this team's workers.
    pub fn host(&self) -> &Arc<dyn TeamHost> {
        &self.host
    }

    /// The usage meter every session of this runtime adds to.
    pub fn usage(&self) -> Arc<Mutex<agentor_model::TokenUsage>> {
        Arc::clone(&self.usage)
    }

    /// A view of this team for the runtime that owns it.
    pub fn coordination(self: &Arc<Self>) -> Coordination {
        Coordination(Arc::clone(self), None, None)
    }

    /// The local board, for callers that only need team operations.
    pub fn local_team(&self) -> &LocalTeam {
        &self.team
    }

    pub fn weak(self: &Arc<Self>) -> WeakTeamState {
        Arc::downgrade(self)
    }
}

/// A weak reference to a runtime's team; delegation keeps it so that a
/// dispatcher never retains the registry that holds it.
pub type WeakTeamState = Weak<TeamState>;

impl Coordination {
    /// Binds the view to the owner conversation's tape: worker turns and
    /// publications are recorded there and read back from it.
    pub fn with_tape(mut self, tape: Option<SessionTape>) -> Self {
        self.1 = tape.map(ExternalActions::new);
        self
    }

    pub fn with_owner(mut self, owner: Arc<dyn WorkerSession>) -> Self {
        self.2 = Some(owner);
        self
    }

    /// The owner conversation's operation scope, for a saved owner.
    pub fn scope(&self) -> Option<&ExternalActions> {
        self.1.as_ref()
    }

    /// The team's host, for runtimes that need their typed delegation back.
    pub fn host(&self) -> &Arc<dyn TeamHost> {
        self.0.host()
    }

    pub fn model_delegate(
        self,
        home: Option<std::path::PathBuf>,
        config: Option<std::path::PathBuf>,
        profile: Option<String>,
    ) -> ModelDelegation {
        ModelDelegation {
            state: self.0.weak(),
            tape: self.1.as_ref().map(|scope| scope.tape().clone()),
            home,
            config,
            profile,
            automatic: None,
        }
    }

    /// Delegation that opens workers from the session bootstrap's settings.
    pub fn automatic_delegate(
        self,
        settings: std::sync::Arc<dyn DelegationSettings>,
    ) -> ModelDelegation {
        let profile = settings.default_selection().profile.clone();
        let mut delegate = self.model_delegate(None, None, profile);
        delegate.automatic = Some(settings);
        delegate
    }

    pub fn team(&self) -> LocalTeam {
        self.0.team.clone()
    }

    pub(crate) fn agents(
        &self,
    ) -> Result<MutexGuard<'_, BTreeMap<AgentInstanceId, ManagedAgent>>, CoordinationError> {
        if !self.0.team.exists() {
            return Err(LocalTeamError::NoTeam.into());
        }
        self.0
            .agents
            .lock()
            .map_err(|_| CoordinationError::Runtime(WorkerError::Closed))
    }

    fn archives(
        &self,
        _agents: &MutexGuard<'_, BTreeMap<AgentInstanceId, ManagedAgent>>,
    ) -> Result<MutexGuard<'_, BTreeMap<AgentInstanceId, archive::ArchivedAgent>>, CoordinationError>
    {
        self.0
            .archives
            .lock()
            .map_err(|_| CoordinationError::Runtime(WorkerError::Closed))
    }

    /// Open a read-only worker, restoring its conversation and its recorded
    /// identity, if any, for a saved owner. New workers have no identity.
    pub fn open<'a>(
        &self,
        id: AgentInstanceId,
        bootstrap: WorkerBootstrap<'a>,
        profile: Option<&'a str>,
    ) -> Result<AgentSummary, CoordinationError> {
        self.open_explicit(id, bootstrap, profile, None)
    }

    /// Open a read-only instance of a user-selected persistent identity. Each
    /// instance has its own conversation; the identity shares memory across them.
    pub fn open_named<'a>(
        &self,
        id: AgentInstanceId,
        bootstrap: WorkerBootstrap<'a>,
        profile: Option<&'a str>,
        identity: AgentIdentityId,
    ) -> Result<AgentSummary, CoordinationError> {
        self.open_explicit(id, bootstrap, profile, Some(identity))
    }

    /// The tape of worker `id`, for a saved owner: the worker's conversation
    /// belongs to this owner's conversation.
    fn worker_tape(&self, id: &AgentInstanceId) -> Result<Option<SessionTape>, CoordinationError> {
        worker_tape(self.1.as_ref().map(ExternalActions::tape), id)
    }

    fn open_explicit<'a>(
        &self,
        id: AgentInstanceId,
        bootstrap: WorkerBootstrap<'a>,
        profile: Option<&'a str>,
        identity: Option<AgentIdentityId>,
    ) -> Result<AgentSummary, CoordinationError> {
        let remembered = if self.1.is_some() || identity.is_some() {
            self.team()
                .shared_team()?
                .members()
                .map_err(AgentError::from)?
                .into_iter()
                .find(|member| member.instance_id == id)
        } else {
            None
        };
        let profile = match (profile, remembered.as_ref()) {
            (Some(profile), _) => Some(profile),
            (None, Some(member)) if member.profile_id.0 == "default" => None,
            (None, Some(member)) => Some(member.profile_id.0.as_str()),
            (None, None) => bootstrap.profile,
        };
        let identity = identity.or_else(|| {
            remembered
                .as_ref()
                .and_then(|member| member.identity_id.clone())
        });
        let bootstrap = WorkerBootstrap {
            profile,
            policy: bootstrap.policy.with_mode(PermissionMode::ReadOnly),
            ..bootstrap
        };
        // A saved owner keeps its workers' conversations: opening one rejoins
        // the team as the same member instead of adding a duplicate.
        let tape = self.worker_tape(&id)?;
        let saved = recovery::Launch::manual(&bootstrap);
        self.open_managed(
            id,
            bootstrap.profile,
            identity,
            None,
            |host, team, member, id| {
                let handle = AgentHandle::open(host, team, member, bootstrap, id, tape)?;
                recovery::record_launch(handle, &saved)
            },
        )
    }

    pub(crate) fn open_managed(
        &self,
        id: AgentInstanceId,
        profile: Option<&str>,
        identity_id: Option<AgentIdentityId>,
        kickoff: Option<DelegatedPrompt<'_>>,
        open: impl FnOnce(
            &Arc<dyn TeamHost>,
            &Arc<crate::team::Team>,
            Member,
            SessionId,
        ) -> Result<AgentHandle, AgentError>,
    ) -> Result<AgentSummary, CoordinationError> {
        let team = self.team().shared_team()?;
        let mut agents = self.agents()?;
        // `agent_start` creates a new assignment; restoring or continuing an
        // existing worker must not silently submit its old prompt again.
        if agents.contains_key(&id)
            || self.archives(&agents)?.contains_key(&id)
            || (kickoff.is_some()
                && team
                    .members()
                    .map_err(AgentError::from)?
                    .iter()
                    .any(|member| member.instance_id == id))
        {
            return Err(AgentError::from(crate::team::TeamError::MemberExists(id)).into());
        }
        let member = Member {
            instance_id: id.clone(),
            profile_id: AgentProfileId(profile.unwrap_or("default").into()),
            identity_id,
        };
        let session_id = worker_session_id(&id)?;
        let handle = open(self.host(), &team, member.clone(), session_id)?;
        let phase = handle.phase();
        let mut coding = None;
        let turn = match kickoff {
            Some(kickoff) => {
                coding = kickoff.coding;
                if let Some(work) = &coding
                    && let Err(error) =
                        team.assign_implementation(team.coordinator(), work.item(), &id)
                {
                    handle.close()?;
                    return Err(LocalTeamError::from(error).into());
                }
                // The worker's conversation is open now: the owner records it so a
                // restarted owner finds the worker's saved question and outcome.
                let conversation = handle
                    .session()
                    .tape()
                    .map(|tape| tape.conversation_id().to_owned());
                let attempt = match kickoff
                    .scope
                    .map(|(scope, call)| {
                        scope.begin_agent(&id.0, Some(call), conversation.as_deref())
                    })
                    .transpose()
                {
                    Ok(attempt) => attempt,
                    Err(error) => {
                        if let Some(work) = &coding {
                            team.unassign_expected(team.coordinator(), work.item(), &id)
                                .map_err(LocalTeamError::from)?;
                        }
                        handle.close()?;
                        return Err(WorkerError::Persistence(error.to_string()).into());
                    }
                };
                let command = if kickoff.images.is_empty() {
                    SessionCommand::Send(kickoff.text)
                } else {
                    SessionCommand::SendImages {
                        text: kickoff.text,
                        images: kickoff.images,
                    }
                };
                let started = recovery::track_attempt(&handle, attempt.as_ref())
                    .and_then(|()| handle.start(command));
                match started {
                    Ok(turn) => {
                        let recorded = attempt.is_some();
                        let freeze = coding.as_ref().map(|work| work.freeze_result(&id));
                        let notice = kickoff
                            .scope
                            .filter(|(scope, _)| scope.goal_reference().is_some())
                            .map(|_| WorkerNotice::new(&handle, &team, coding.as_ref()));
                        let turn = TrackedTurn::observe_with_tape(
                            turn,
                            attempt,
                            freeze,
                            notice,
                            handle.session().tape(),
                        );
                        if recorded {
                            turn.monitor();
                        }
                        Some(turn)
                    }
                    Err(error) => {
                        if let Some(attempt) = attempt {
                            attempt.finish_turn(ExternalActionStatus::Failed);
                        }
                        if let Some(work) = &coding {
                            team.unassign_expected(team.coordinator(), work.item(), &id)
                                .map_err(LocalTeamError::from)?;
                        }
                        handle.close()?;
                        return Err(error.into());
                    }
                }
            }
            None => None,
        };
        agents.insert(
            id,
            ManagedAgent {
                handle,
                turn,
                coding,
                queue: Default::default(),
            },
        );
        Ok(AgentSummary { member, phase })
    }

    pub fn worker_sessions(&self) -> Vec<Arc<dyn WorkerSession>> {
        self.agents()
            .map(|agents| {
                agents
                    .values()
                    .map(|agent| Arc::clone(agent.handle.session()))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn list(&self) -> Result<Vec<AgentSummary>, CoordinationError> {
        let agents = self.agents()?;
        let archives = self.archives(&agents)?;
        let mut list: Vec<_> = agents
            .values()
            .map(|agent| AgentSummary {
                member: agent.handle.member().clone(),
                phase: agent.handle.phase(),
            })
            .chain(archives.values().map(|agent| AgentSummary {
                member: agent.member.clone(),
                phase: agent.phase(),
            }))
            .collect();
        list.sort_by(|a, b| a.member.instance_id.cmp(&b.member.instance_id));
        Ok(list)
    }

    /// Worker identities and phases for routing requests even with closed tabs.
    pub fn worker_phases(
        &self,
    ) -> Result<
        Vec<(
            AgentInstanceId,
            agentor_protocol::SessionInstanceId,
            SessionPhase,
        )>,
        CoordinationError,
    > {
        Ok(self
            .agents()?
            .iter()
            .map(|(id, agent)| {
                (
                    id.clone(),
                    agent.handle.session().instance_id(),
                    agent.handle.phase(),
                )
            })
            .collect())
    }

    /// Follow a worker's conversation without consuming its command receipt.
    pub fn subscribe_agent(
        &self,
        id: &AgentInstanceId,
    ) -> Result<agentor_session_store::SessionSubscription, CoordinationError> {
        let mut agents = self.agents()?;
        if let Some(agent) = self.archives(&agents)?.get(id) {
            return Ok(agent.subscribe()?);
        }
        Ok(lookup(&mut agents, id)?.handle.session().subscribe()?)
    }

    /// The worker's dialogue and tools now, without consuming its receipt.
    pub fn agent_transcript(
        &self,
        id: &AgentInstanceId,
    ) -> Result<agentor_protocol::Transcript, CoordinationError> {
        let mut agents = self.agents()?;
        if let Some(agent) = self.archives(&agents)?.get(id) {
            return Ok(agent.transcript()?);
        }
        Ok(lookup(&mut agents, id)?.handle.session().transcript()?)
    }

    pub fn agent_view(&self, id: &AgentInstanceId) -> Result<AgentView, CoordinationError> {
        let mut agents = self.agents()?;
        if let Some(agent) = self.archives(&agents)?.get(id) {
            return Ok(agent.view());
        }
        let agent = lookup(&mut agents, id)?;
        let session = agent.handle.session();
        let state = session.state();
        let (_, pending) = session.queued_input();
        let (context_window, last_context) = session.context_status().unwrap_or_default();
        let context = (*session.subscribe_context().borrow()).or(last_context);
        let task_labels = state
            .tasks
            .iter()
            .filter_map(|task| session.process_label(task.id).map(|label| (task.id, label)))
            .collect();
        Ok(AgentView {
            context_window,
            context,
            task_labels,
            state,
            pending,
            coding: agent.coding.is_some(),
            archived: false,
            live_tools: session.live_tool_output(),
        })
    }

    /// Apply a typed answer or resume only to the worker instance shown by the client.
    pub fn continue_agent(
        &self,
        id: &AgentInstanceId,
        instance: agentor_protocol::SessionInstanceId,
        command: SessionCommand,
    ) -> Result<(), CoordinationError> {
        let mut agents = self.agents()?;
        let agent = lookup(&mut agents, id)?;
        if agent.handle.session().instance_id() != instance {
            return Err(WorkerError::Closed.into());
        }
        if !matches!(command, SessionCommand::Answer(_) | SessionCommand::Resume) {
            return Err(CoordinationError::NotWaiting(id.clone()));
        }
        self.start_managed(agent, id, command)
    }

    /// Reports a completed worker's error once, without waiting on live work.
    pub async fn status(&self, id: &AgentInstanceId) -> Result<AgentStatus, CoordinationError> {
        let (handle, finished) = {
            let mut agents = self.agents()?;
            if let Some(agent) = self.archives(&agents)?.get(id) {
                return Ok(agent.status()?);
            }
            let agent = lookup(&mut agents, id)?;
            let queue_pending = Self::worker_has_queued_input(agent);
            let finished = agent
                .turn
                .take_if(|turn| match turn.done.clone().now_or_never() {
                    // Leave the successful receipt for the queue handoff.
                    Some(Ok(true)) if queue_pending => false,
                    Some(_) => true,
                    None => false,
                });
            (agent.handle.clone(), finished)
        };
        if let Some(turn) = finished {
            let ready = turn.done.await?;
            self.observe_coding(id, ready)?;
        }
        Ok(AgentStatus {
            member: handle.member().clone(),
            phase: handle.phase(),
            reply: handle.session().transcript()?.last_reply().map(Into::into),
        })
    }

    /// Accepts typed prompts, answers or a resume request. A rejected command
    /// leaves the current cancellation receipt intact.
    pub fn start(
        &self,
        id: &AgentInstanceId,
        input: SessionCommand,
    ) -> Result<(), CoordinationError> {
        let mut agents = self.agents()?;
        let agent = lookup(&mut agents, id)?;
        if Self::worker_has_queued_input(agent)
            && matches!(
                input,
                SessionCommand::Send(_) | SessionCommand::SendImages { .. }
            )
        {
            return Err(WorkerError::Busy.into());
        }
        self.start_managed(agent, id, input)
    }

    fn restore_question_worker(
        &self,
        id: &AgentInstanceId,
        number: QuestionId,
        text: &str,
        agents: &mut BTreeMap<AgentInstanceId, ManagedAgent>,
    ) -> Result<(), CoordinationError> {
        let owner = self
            .2
            .as_ref()
            .ok_or_else(|| AgentError::UnknownAgent(id.clone()))?;
        let scope = self
            .1
            .as_ref()
            .ok_or_else(|| AgentError::UnknownAgent(id.clone()))?;
        let team = self.team().shared_team()?;
        let member = team
            .members()
            .map_err(AgentError::from)?
            .into_iter()
            .find(|member| member.instance_id == *id)
            .ok_or_else(|| AgentError::UnknownAgent(id.clone()))?;
        let DelegationContext {
            settings,
            workspace,
            policy,
        } = owner
            .delegation()
            .map_err(AgentError::from)?
            .ok_or(CoordinationError::UntrustedWorkspace)?;
        // An explicit answer by ID may reopen a closed worker's verified
        // question; automatic restoration never does so.
        let agent = (|| -> Result<_, CoordinationError> {
            let (coding, session, question, selection) =
                coding::CodingWork::restore(&workspace, policy, scope, id, &team)
                    .map_err(|error| WorkerError::Persistence(error.to_string()))?;
            if number != question.id {
                return Err(CoordinationError::WrongQuestion(id.clone(), question.id));
            }
            parse_answer(&question, text)?;
            let default = settings.default_selection();
            let (profile, model) = match &selection {
                Some(saved) => (saved.profile.as_deref(), saved.model.as_str()),
                None => (
                    (member.profile_id.0 != "default").then_some(member.profile_id.0.as_str()),
                    default.model.as_str(),
                ),
            };
            let setup = settings
                .prepare_setup(coding.checkout(), profile, policy, model)
                .map_err(CoordinationError::from)?;
            // The worker's conversation is saved: it rejoins the team as the
            // same member and continues from its recorded question.
            let handle = AgentHandle::open_prepared(
                self.host(),
                &team,
                member,
                session,
                PreparedSession {
                    setup,
                    policy,
                    coding_project: Some(workspace.root()),
                    tape: self.worker_tape(id)?,
                },
            )?;
            Ok(ManagedAgent {
                handle,
                turn: None,
                coding: Some(coding),
                queue: Default::default(),
            })
        })()?;
        agents.insert(id.clone(), agent);
        Ok(())
    }

    /// Convenience for hosts accepting option numbers or free text.
    pub fn answer(
        &self,
        id: &AgentInstanceId,
        number: QuestionId,
        text: &str,
    ) -> Result<(), CoordinationError> {
        let mut agents = self.agents()?;
        if !agents.contains_key(id) {
            if self.archives(&agents)?.contains_key(id) {
                return Err(CoordinationError::NotWaiting(id.clone()));
            }
            self.restore_question_worker(id, number, text, &mut agents)?;
        }
        let agent = lookup(&mut agents, id)?;
        let SessionPhase::WaitingForAnswer(question) = agent.handle.phase() else {
            return Err(CoordinationError::NotWaiting(id.clone()));
        };
        if number != question.id {
            return Err(CoordinationError::WrongQuestion(id.clone(), question.id));
        }
        let input = SessionCommand::Answer(AnswerQuestion {
            question_id: question.id,
            answer: parse_answer(&question, text)?,
        });
        self.start_managed(agent, id, input)?;
        Ok(())
    }

    fn start_managed(
        &self,
        agent: &mut ManagedAgent,
        id: &AgentInstanceId,
        input: SessionCommand,
    ) -> Result<(), CoordinationError> {
        Self::start_tracked(&self.team(), self.1.as_ref(), agent, id, Some(input))?;
        self.watch_agent_queue(id, agent);
        Ok(())
    }

    fn check_follow_up(agent: &ManagedAgent) -> Result<(), CoordinationError> {
        if agent.coding.is_some() {
            return Err(WorkerError::Persistence(
                "start a new work item for coding follow-up".into(),
            )
            .into());
        }
        Ok(())
    }

    fn start_tracked(
        team: &LocalTeam,
        scope: Option<&ExternalActions>,
        agent: &mut ManagedAgent,
        id: &AgentInstanceId,
        input: Option<SessionCommand>,
    ) -> Result<(), CoordinationError> {
        if matches!(agent.handle.phase(), SessionPhase::Running)
            || agent
                .turn
                .as_ref()
                .is_some_and(|turn| turn.done.clone().now_or_never().is_none())
        {
            return Err(WorkerError::Busy.into());
        }
        let question = match &input {
            Some(SessionCommand::Answer(answer)) => Some(answer.question_id),
            Some(SessionCommand::Resume) => match agent.handle.phase() {
                SessionPhase::AnswerRecorded(question) => Some(question.id),
                _ => return Err(CoordinationError::NotWaiting(id.clone())),
            },
            None | Some(SessionCommand::Send(_) | SessionCommand::SendImages { .. }) => {
                Self::check_follow_up(agent)?;
                None
            }
            Some(SessionCommand::UseSkill { .. }) => {
                return Err(WorkerError::Skill(
                    "manual skill commands belong to the foreground conversation".into(),
                )
                .into());
            }
        };
        let attempt = scope
            .map(|scope| -> Result<_, CoordinationError> {
                if let Some(question) = question {
                    let parent = scope
                        .unanswered_worker(&id.0, question)
                        .map_err(|error| WorkerError::Persistence(error.to_string()))?;
                    scope.begin_agent_continuation(&parent, question)
                } else {
                    let mut scope = scope.clone().without_goal();
                    if let Some(goal) = team
                        .shared_team()?
                        .current_goal()
                        .map_err(LocalTeamError::from)?
                    {
                        scope.set_goal(
                            agentor_core::GoalId(goal.id),
                            agentor_core::GoalRevision(goal.revision),
                        );
                    }
                    let conversation = agent
                        .handle
                        .session()
                        .tape()
                        .map(|tape| tape.conversation_id().to_owned());
                    scope.begin_agent(&id.0, None, conversation.as_deref())
                }
                .map_err(|error| WorkerError::Persistence(error.to_string()).into())
            })
            .transpose()?;
        let started =
            recovery::track_attempt(&agent.handle, attempt.as_ref()).and_then(|()| match input {
                Some(input) => agent.handle.start(input),
                None => agent
                    .handle
                    .session()
                    .take_queued_input()
                    .map(|item| item.map(|item| item.id))
                    .and_then(|id| {
                        let id = id.ok_or(WorkerError::Busy)?;
                        agent.handle.start_pending(id)
                    }),
            });
        let turn = match started {
            Ok(turn) => turn,
            Err(error) => {
                if let Some(attempt) = attempt {
                    attempt.finish_turn(ExternalActionStatus::Failed);
                }
                return Err(error.into());
            }
        };
        let recorded = attempt.is_some();
        let notice = if attempt.is_some() {
            team.shared_team().ok().and_then(|team| {
                team.current_goal()
                    .ok()
                    .flatten()
                    .map(|_| WorkerNotice::new(&agent.handle, &team, agent.coding.as_ref()))
            })
        } else {
            None
        };
        let freeze = agent.coding.as_ref().map(|work| work.freeze_result(id));
        let turn = TrackedTurn::observe_with_tape(
            turn,
            attempt,
            freeze,
            notice,
            agent.handle.session().tape(),
        );
        if recorded || agent.coding.is_some() {
            turn.monitor();
        }
        agent.turn = Some(turn);
        Ok(())
    }

    /// Requests cancellation of this exact command and observes its outcome.
    /// A later command on the same agent cannot be cancelled by this request.
    pub async fn cancel(&self, id: &AgentInstanceId) -> Result<(), CoordinationError> {
        self.cancel_agent(id, None).await
    }

    pub async fn cancel_agent(
        &self,
        id: &AgentInstanceId,
        instance: Option<agentor_protocol::SessionInstanceId>,
    ) -> Result<(), CoordinationError> {
        let turn = {
            let mut agents = self.agents()?;
            let agent = lookup(&mut agents, id)?;
            if instance.is_some_and(|expected| agent.handle.session().instance_id() != expected) {
                return Err(WorkerError::Closed.into());
            }
            if agent
                .turn
                .as_ref()
                .is_some_and(|turn| turn.done.clone().now_or_never().is_some())
            {
                return Err(CoordinationError::AlreadyFinished(id.clone()));
            }
            let turn = agent
                .turn
                .clone()
                .ok_or_else(|| CoordinationError::NoTurn(id.clone()))?;
            agent.handle.cancel_command(turn.id);
            turn
        };
        // Keep the receipt visible while cancellation is in flight, including
        // if this waiter is dropped. Rework must not race the final checkpoint.
        let outcome = turn.done.await;
        let mut agents = self.agents()?;
        let agent = lookup(&mut agents, id)?;
        if agent
            .turn
            .as_ref()
            .is_some_and(|current| current.id == turn.id)
        {
            agent.turn = None;
        }
        match outcome {
            Err(error) if matches!(error.as_ref(), WorkerError::Cancelled) => {
                if let Some(work) = agent.coding.as_mut() {
                    work.cancel();
                }
                Ok(())
            }
            Err(error) => Err(error.into()),
            Ok(ready) => {
                if let Some(work) = agent.coding.as_mut() {
                    work.observe(ready);
                }
                Err(CoordinationError::AlreadyFinished(id.clone()))
            }
        }
    }

    /// Bind a wakeup to this command, never a later turn on the same worker.
    pub(crate) fn tracked_turn(
        &self,
        id: &AgentInstanceId,
    ) -> Result<Option<TrackedTurn>, CoordinationError> {
        let mut agents = self.agents()?;
        if self.archives(&agents)?.contains_key(id) {
            return Ok(None);
        }
        Ok(lookup(&mut agents, id)?.turn.clone())
    }

    /// Wait for the command admitted at call time, even before its first event.
    pub async fn wait(&self, id: &AgentInstanceId) -> Result<AgentStatus, CoordinationError> {
        let (handle, turn) = {
            let mut agents = self.agents()?;
            if let Some(agent) = self.archives(&agents)?.get(id) {
                return Ok(agent.status()?);
            }
            let agent = lookup(&mut agents, id)?;
            (agent.handle.clone(), agent.turn.clone())
        };
        if let Some(turn) = turn {
            let ready = turn.done.await?;
            self.observe_coding(id, ready)?;
        }
        Ok(AgentStatus {
            member: handle.member().clone(),
            phase: handle.phase(),
            reply: handle.session().transcript()?.last_reply().map(Into::into),
        })
    }

    fn observe_coding(&self, id: &AgentInstanceId, ready: bool) -> Result<(), CoordinationError> {
        let mut agents = self.agents()?;
        if let Some(work) = lookup(&mut agents, id)?.coding.as_mut() {
            work.observe(ready);
        }
        Ok(())
    }

    pub fn has_live_coding_worker(&self) -> bool {
        self.agents().is_ok_and(|agents| {
            agents.values().any(|agent| {
                agent.coding.is_some()
                    && matches!(
                        agent.handle.phase(),
                        SessionPhase::Running
                            | SessionPhase::WaitingForAnswer(_)
                            | SessionPhase::AnswerRecorded(_)
                    )
                    || agent.coding.is_some()
                        && agent
                            .turn
                            .as_ref()
                            .is_some_and(|turn| turn.done.clone().now_or_never().is_none())
            })
        })
    }

    /// Refuses busy sessions. Membership, assignments and mail survive closure.
    pub fn close(&self, id: &AgentInstanceId) -> Result<(), CoordinationError> {
        let mut agents = self.agents()?;
        {
            let mut archives = self.archives(&agents)?;
            if let Some(agent) = archives.get(id) {
                recovery::close_archive(agent)?;
                archives.remove(id);
                return Ok(());
            }
        }
        let agent = lookup(&mut agents, id)?;
        let collect = !matches!(
            agent.handle.phase(),
            SessionPhase::Running
                | SessionPhase::WaitingForAnswer(_)
                | SessionPhase::AnswerRecorded(_)
        ) && agent
            .turn
            .as_ref()
            .is_none_or(|turn| turn.done.clone().now_or_never().is_some())
            && agent
                .handle
                .session()
                .permission_policy()
                .is_ok_and(coding::may_collect);
        let saved = agent.handle.session().tape();
        agent.handle.close()?;
        let work = agents.remove(id).and_then(|mut agent| agent.coding.take());
        drop(agents);
        if let Some(work) = work.filter(|_| collect) {
            work.collect_after_close(id);
        }
        if let Some(tape) = &saved {
            recovery::record_close(tape)?;
        }
        Ok(())
    }
}

/// Delegation to workers as a session's dispatcher requests it. Manual
/// delegation starts read-only workers from explicit bootstrap paths; automatic
/// delegation also runs implementation workers from the session's settings.
/// Children never receive a delegate.
pub struct ModelDelegation {
    state: WeakTeamState,
    /// The owner conversation's tape, when the delegation was created from a
    /// saved owner's view: worker turns and publications are recorded there.
    tape: Option<SessionTape>,
    pub(crate) home: Option<PathBuf>,
    pub(crate) config: Option<PathBuf>,
    profile: Option<String>,
    pub(crate) automatic: Option<Arc<dyn DelegationSettings>>,
}

pub(crate) struct DelegatedPrompt<'a> {
    images: Vec<agentor_model::ImageRef>,
    text: String,
    coding: Option<coding::CodingWork>,
    /// The owner conversation's operation scope and the tool call that
    /// delegated, for a saved owner.
    scope: Option<(&'a ExternalActions, &'a str)>,
}

/// The worker's own tape under the `owner` conversation, when the owner is
/// saved.
fn worker_tape(
    owner: Option<&SessionTape>,
    id: &AgentInstanceId,
) -> Result<Option<SessionTape>, CoordinationError> {
    owner
        .map(|owner| owner.worker(&id.0))
        .transpose()
        .map_err(|error| WorkerError::Persistence(error.to_string()).into())
}

/// The runtime key of a worker's session, derived from its instance ID so a
/// reopened worker is the same session. The worker's conversation in the
/// environment is a different identity: see [`Coordination::worker_tape`].
pub(crate) fn worker_session_id(id: &AgentInstanceId) -> Result<SessionId, CoordinationError> {
    Ok(SessionId::new(format!("background-agent/{}", id.0))?)
}

/// Automatic delegation requires a workspace the operator trusts for
/// executable settings.
pub fn authorize_automatic(policy: PermissionPolicy) -> Result<(), CoordinationError> {
    use agentor_core::{DenialReason, PermissionAction, PermissionDecision};

    match policy.evaluate(PermissionAction::ActivateExecutableSettings) {
        PermissionDecision::Deny(DenialReason::UntrustedWorkspace) => {
            Err(CoordinationError::UntrustedWorkspace)
        }
        _ => Ok(()),
    }
}

impl ModelDelegation {
    /// The owner conversation's operation scope, for a saved owner.
    pub(crate) fn owner_scope(&self) -> Option<ExternalActions> {
        self.tape.clone().map(ExternalActions::new)
    }

    pub fn project_services(&self) -> bool {
        self.automatic
            .as_ref()
            .is_some_and(|settings| settings.project_services())
    }

    pub fn is_automatic(&self) -> bool {
        self.automatic.is_some()
    }

    /// The settings automatic delegation runs workers with.
    pub fn settings(&self) -> Option<Arc<dyn DelegationSettings>> {
        self.automatic.clone()
    }

    /// The explicit home and config paths of manual delegation.
    pub fn paths(&self) -> (Option<PathBuf>, Option<PathBuf>) {
        (self.home.clone(), self.config.clone())
    }

    pub fn profiles(&self) -> Vec<String> {
        self.automatic
            .as_ref()
            .map(|settings| settings.profiles())
            .unwrap_or_default()
    }

    /// The tape of worker `id`, for a saved owner.
    fn worker_tape(&self, id: &AgentInstanceId) -> Result<Option<SessionTape>, CoordinationError> {
        worker_tape(self.tape.as_ref(), id)
    }

    pub(crate) fn coordination(&self) -> Result<Coordination, WorkerError> {
        self.state
            .upgrade()
            .map(|state| Coordination(state, None, None))
            .ok_or(WorkerError::Closed)
    }

    /// Starts a worker for `args`. `scope` is the owner conversation's
    /// operation scope with the delegating tool call, for a saved owner:
    /// implementation work and goal-bound research require it.
    pub fn start(
        &self,
        workspace: &agentor_tools::Workspace,
        policy: PermissionPolicy,
        args: agentor_tools::builtin::delegation::Start,
        scope: Option<(&ExternalActions, &str)>,
    ) -> Result<(), CoordinationError> {
        let root = workspace.root();
        let agentor_tools::builtin::delegation::Start {
            images,
            include_images: _,
            id,
            prompt,
            profile,
            item,
            paths,
        } = args;
        let id = AgentInstanceId(id);
        let profile = profile.as_deref();
        authorize_automatic(policy)?;
        if item.is_some() && self.automatic.is_none() {
            return Err(CoordinationError::PrepareWorker {
                worker: id.0,
                reason: "implementation requires automatic delegation".into(),
            });
        }
        let coordination = self.coordination()?;
        tokio::runtime::Handle::try_current().map_err(|_| WorkerError::NoExecutor)?;
        if prompt.trim().is_empty() {
            return Err(CoordinationError::InvalidPrompt);
        }
        let prompt = match scope {
            Some((scope, _)) if scope.goal_reference().is_some() => {
                let goal = scope
                    .owner_goal()
                    .map_err(|error| WorkerError::Persistence(error.to_string()))?
                    .filter(|goal| {
                        goal.status == agentor_core::GoalStatus::Active
                            && Some((goal.id, goal.revision)) == scope.goal_reference()
                    })
                    .ok_or_else(|| {
                        WorkerError::Persistence(
                            "delegation goal changed or is no longer active".into(),
                        )
                    })?;
                format!(
                    "Coordinator goal at dispatch ({} / {}):\n{}\nConstraints: {}\n\nAssignment:\n{prompt}",
                    goal.id.0,
                    goal.revision.0,
                    goal.spec.outcome,
                    goal.spec.constraints.join("; ")
                )
            }
            _ => prompt,
        };
        let prompt = if item.is_none() && !paths.is_empty() {
            format!(
                "Suggested paths for read-only research (not an access restriction): {paths:?}.\n\n{prompt}"
            )
        } else {
            prompt
        };
        if let Some(settings) = &self.automatic {
            let selection = match profile.filter(|name| !name.is_empty()) {
                Some(name) => settings
                    .profile(name)
                    .ok_or_else(|| CoordinationError::UnknownWorkerProfile(name.into()))?,
                None => settings.default_selection(),
            };
            if !settings.knows_model(&selection.model) {
                return Err(CoordinationError::UnknownModel(selection.model));
            }
            let profile = selection.profile.as_deref();
            let prompt = if item.is_some() && paths.is_empty() {
                format!(
                    "Choose the files needed for this assignment. Changes will be reviewed by the coordinator. Do not commit changes.\n\n{prompt}"
                )
            } else if item.is_some() {
                format!(
                    "Initial file scope: {paths:?}. Report any additional files to the coordinator for publication review. Do not commit changes.\n\n{prompt}"
                )
            } else {
                prompt
            };
            let coding = item
                .map(|item| {
                    let (scope, _) = scope.ok_or_else(|| {
                        WorkerError::Persistence("coding requires a saved conversation".into())
                    })?;
                    let team = coordination.team().shared_team()?;
                    coding::CodingWork::prepare(
                        team,
                        workspace,
                        policy,
                        crate::team::WorkItemId(item),
                        paths,
                        scope,
                        coding::WorkerLaunch {
                            id: &id,
                            selection: &selection,
                            home: settings.instructions_home().as_deref(),
                        },
                    )
                    .map_err(|error| CoordinationError::PrepareWorker {
                        worker: id.0.clone(),
                        reason: error.to_string(),
                    })
                })
                .transpose()?;
            let is_coding = coding.is_some();
            let policy = if is_coding {
                policy
            } else {
                coordination.host().read_only_policy()
            };
            let directory = coding
                .as_ref()
                .map_or_else(|| root.to_owned(), |work| work.checkout().to_owned());
            // A saved owner keeps its workers' conversations; the worker
            // rejoins the team as the same member when it is reopened.
            let tape = self.worker_tape(&id)?;
            let saved = recovery::Launch::Prepared {
                selection: selection.clone(),
                coding: is_coding,
            };
            let kickoff = DelegatedPrompt {
                images,
                text: prompt,
                coding,
                scope,
            };
            coordination.open_managed(
                id,
                profile,
                None,
                Some(kickoff),
                |host, team, member, session_id| {
                    let setup = settings
                        .prepare_setup(&directory, profile, policy, &selection.model)
                        .map_err(AgentError::from)?;
                    let handle = AgentHandle::open_prepared(
                        host,
                        team,
                        member,
                        session_id,
                        PreparedSession {
                            setup,
                            policy,
                            coding_project: is_coding.then_some(root),
                            tape,
                        },
                    )?;
                    recovery::record_launch(handle, &saved)
                },
            )?;
        } else {
            let policy = policy.with_mode(PermissionMode::ReadOnly);
            let profile = profile.or(self.profile.as_deref());
            let tape = self.worker_tape(&id)?;
            let kickoff = DelegatedPrompt {
                images,
                text: prompt,
                coding: None,
                scope,
            };
            coordination.open_managed(
                id,
                profile,
                None,
                Some(kickoff),
                |host, team, member, session_id| {
                    let bootstrap = WorkerBootstrap {
                        directory: root,
                        home: self.home.as_deref(),
                        config_path: self.config.as_deref(),
                        profile,
                        policy,
                    };
                    let saved = recovery::Launch::manual(&bootstrap);
                    let handle =
                        AgentHandle::open(host, team, member, bootstrap, session_id, tape)?;
                    recovery::record_launch(handle, &saved)
                },
            )?;
        }
        Ok(())
    }
}

fn lookup<'a>(
    agents: &'a mut BTreeMap<AgentInstanceId, ManagedAgent>,
    id: &AgentInstanceId,
) -> Result<&'a mut ManagedAgent, AgentError> {
    agents
        .get_mut(id)
        .ok_or_else(|| AgentError::UnknownAgent(id.clone()))
}

/// Internal seams for the runtime's integration tests: the managed agent map
/// and the fixture opener that registers a prepared worker with a fake model.
#[cfg(feature = "test-support")]
pub mod testing {
    use super::*;

    impl Coordination {
        pub fn testing_agents(
            &self,
        ) -> Result<MutexGuard<'_, BTreeMap<AgentInstanceId, ManagedAgent>>, CoordinationError>
        {
            self.agents()
        }

        pub fn testing_open_managed(
            &self,
            id: AgentInstanceId,
            profile: Option<&str>,
            identity_id: Option<AgentIdentityId>,
            kickoff: Option<ManagedKickoff<'_>>,
            open: impl FnOnce(
                &Arc<dyn TeamHost>,
                &Arc<crate::team::Team>,
                Member,
                SessionId,
                Option<crate::tape::SharedEnvironment>,
            ) -> Result<AgentHandle, AgentError>,
        ) -> Result<AgentSummary, CoordinationError> {
            let kickoff = kickoff.map(|kickoff| DelegatedPrompt {
                images: kickoff.images,
                text: kickoff.text,
                coding: kickoff.coding,
                scope: kickoff.scope,
            });
            let tape = self.1.as_ref().map(|scope| scope.tape().storage().clone());
            self.open_managed(
                id,
                profile,
                identity_id,
                kickoff,
                |host, team, member, session_id| open(host, team, member, session_id, tape.clone()),
            )
        }
    }

    /// The kickoff of a fixture worker, as the runtime's tests describe it.
    pub struct ManagedKickoff<'a> {
        pub images: Vec<agentor_model::ImageRef>,
        pub text: String,
        pub coding: Option<crate::coordination::coding::CodingWork>,
        /// The owner conversation's operation scope and the delegating tool
        /// call, for a saved owner.
        pub scope: Option<(&'a ExternalActions, &'a str)>,
    }
}

impl Coordination {
    /// Лента владельца: воркеры пишут свои попытки в ту же среду.
    pub fn owner_tape(&self) -> Option<crate::tape::SessionTape> {
        self.1.as_ref().map(|scope| scope.tape().clone())
    }
}
