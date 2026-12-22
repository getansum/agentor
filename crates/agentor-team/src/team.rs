//! Local team operations and persistence for journaled conversations.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
};

use agentor_agents::TeamSnapshot;
pub use agentor_agents::{
    AgentIdentityId, AgentInstanceId, AgentProfileId, DirectMessage, Member, Team, TeamError,
    TeamId, WorkItem, WorkItemId, WorkItemSpec, WorkOutcome, WorkRequirement, WorkStatus,
};
use agentor_storage::{SessionId, SessionStore};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LocalTeamError {
    #[error("no local team has been created")]
    NoTeam,
    #[error("a local team already exists")]
    AlreadyCreated,
    #[error("the team goal must not be blank")]
    EmptyGoal,
    #[error("the work item ID must not be blank")]
    EmptyWorkItemId,
    #[error("the expected result must not be blank")]
    EmptyExpectedResult,
    #[error("the result must not be blank")]
    EmptyResult,
    #[error("the failure reason must not be blank")]
    EmptyFailureReason,
    #[error("the member ID must not be blank")]
    EmptyMemberId,
    #[error("the message must not be blank")]
    EmptyMessage,
    #[error(transparent)]
    Team(#[from] TeamError),
}

/// An item snapshot including the manual result or failure reason, if recorded.
pub struct LocalWorkItem {
    pub item: WorkItem,
    pub finish_note: Option<String>,
}

/// A snapshot of the local team, in member and work item ID order.
pub struct LocalTeamSnapshot {
    pub goal: String,
    pub coordinator: AgentInstanceId,
    pub members: Vec<Member>,
    pub items: Vec<LocalWorkItem>,
}

/// Clones share team creation, mail, work and manual completion notes.
#[derive(Clone, Default)]
pub struct LocalTeam(Arc<Board>);

#[derive(Default)]
struct Board {
    team: OnceLock<Arc<Team>>,
    persistence: OnceLock<TeamJournal>,
    setup: Mutex<()>,
}

#[derive(Clone)]
struct TeamJournal {
    database: PathBuf,
    workspace: Vec<u8>,
    session: SessionId,
    root: agentor_workspace::WorkspaceRoot,
}

impl TeamJournal {
    fn goal_source(
        &self,
    ) -> impl Fn() -> Result<Option<agentor_agents::WorkGoal>, TeamError> + Send + Sync + 'static
    {
        let journal = self.clone();
        move || {
            agentor_journal::Journal::saved_goal(&journal.database, &journal.session, &journal.root)
                .map(|goal| {
                    goal.map(|goal| agentor_agents::WorkGoal {
                        id: goal.id.0,
                        revision: goal.revision.0,
                    })
                })
                .map_err(|_| TeamError::Persistence)
        }
    }
    fn writer(
        self,
        initial: Option<i64>,
    ) -> impl Fn(&TeamSnapshot) -> Result<(), TeamError> + Send + Sync {
        let previous = Mutex::new(initial);
        move |snapshot| {
            let bytes = serde_json::to_vec(snapshot).map_err(|_| TeamError::Persistence)?;
            if bytes.len() > 1024 * 1024 {
                return Err(TeamError::Persistence);
            }
            let mut previous = previous.lock().map_err(|_| TeamError::Persistence)?;
            let mut store =
                SessionStore::open(&self.database).map_err(|_| TeamError::Persistence)?;
            let revision = store
                .save_team(&self.workspace, &self.session, *previous, &bytes)
                .map_err(|_| TeamError::Persistence)?
                .ok_or(TeamError::Persistence)?;
            *previous = Some(revision);
            Ok(())
        }
    }
}

impl LocalTeam {
    pub fn bind(
        &self,
        database: PathBuf,
        workspace: Vec<u8>,
        session: SessionId,
        root: agentor_workspace::WorkspaceRoot,
    ) -> Result<(), LocalTeamError> {
        let _setup = self.0.setup.lock().map_err(|_| TeamError::Unavailable)?;
        if self.0.persistence.get().is_some() {
            return Ok(());
        }
        let journal = TeamJournal {
            database,
            workspace,
            session,
            root,
        };
        let store = SessionStore::open(&journal.database).map_err(|_| TeamError::Persistence)?;
        if let Some((revision, bytes)) = store
            .load_team(&journal.workspace, &journal.session)
            .map_err(|_| TeamError::Persistence)?
        {
            if bytes.len() > 1024 * 1024 {
                return Err(TeamError::Persistence.into());
            }
            let snapshot = serde_json::from_slice(&bytes).map_err(|_| TeamError::Persistence)?;
            let team = Team::restore(snapshot, journal.clone().writer(Some(revision)))
                .with_goal_source(journal.goal_source());
            self.0
                .team
                .set(Arc::new(team))
                .map_err(|_| TeamError::Persistence)?;
        }
        self.0
            .persistence
            .set(journal)
            .map_err(|_| TeamError::Persistence)?;
        Ok(())
    }
    /// Binds the board to an open conversation journal and restores the saved team.
    pub fn bind_journal(&self, journal: &agentor_journal::Journal) -> Result<(), LocalTeamError> {
        self.bind(
            journal.path().to_path_buf(),
            journal
                .workspace_binding()
                .as_os_str()
                .as_encoded_bytes()
                .to_vec(),
            journal.id().clone(),
            journal.root().clone(),
        )
    }

    /// Reuse the conversation's local board across foreground replacements.
    pub fn for_automatic_delegation(&self) -> Result<Arc<Team>, LocalTeamError> {
        if !self.exists() {
            match self.create("Read-only research delegated by the foreground conversation") {
                Ok(()) | Err(LocalTeamError::AlreadyCreated) => (),
                Err(error) => return Err(error),
            }
        }
        self.shared_team()
    }

    pub fn exists(&self) -> bool {
        self.0.team.get().is_some()
    }

    /// Creates a team with the local coordinator. An existing team is kept intact.
    pub fn create(&self, goal: &str) -> Result<(), LocalTeamError> {
        let _setup = self.0.setup.lock().map_err(|_| TeamError::Unavailable)?;
        if self.exists() {
            return Err(LocalTeamError::AlreadyCreated);
        }
        if goal.trim().is_empty() {
            return Err(LocalTeamError::EmptyGoal);
        }
        let mut team = Team::new(
            TeamId("local".into()),
            goal.into(),
            manual_member(AgentInstanceId("local".into())),
        );
        if let Some(journal) = self.0.persistence.get() {
            team = team
                .with_persistence(journal.clone().writer(None))?
                .with_goal_source(journal.goal_source());
        }
        self.0
            .team
            .set(Arc::new(team))
            .map_err(|_| LocalTeamError::AlreadyCreated)?;
        agentor_diagnostics::info!(event = "local_team_created");
        Ok(())
    }

    pub fn add(&self, spec: WorkItemSpec) -> Result<(), LocalTeamError> {
        self.add_required(spec, WorkRequirement::Manual)
    }

    pub fn add_required(
        &self,
        spec: WorkItemSpec,
        requirement: WorkRequirement,
    ) -> Result<(), LocalTeamError> {
        let team = self.team()?;
        if spec.id.0.trim().is_empty() {
            return Err(LocalTeamError::EmptyWorkItemId);
        }
        if spec.expected_result.trim().is_empty() {
            return Err(LocalTeamError::EmptyExpectedResult);
        }
        let id = spec.id.clone();
        team.add_required_work_item(spec, requirement)?;
        agentor_diagnostics::info!(event = "team_work_item_added", work_item_id = id.0);
        Ok(())
    }

    pub fn claim(&self, id: &WorkItemId) -> Result<&AgentInstanceId, LocalTeamError> {
        let team = self.team()?;
        let coordinator = team.coordinator();
        team.claim_work_item(coordinator, id)?;
        agentor_diagnostics::info!(
            event = "team_work_item_claimed",
            work_item_id = id.0,
            member = coordinator.0
        );
        Ok(coordinator)
    }

    pub fn assign(&self, id: &WorkItemId, member: &AgentInstanceId) -> Result<(), LocalTeamError> {
        let team = self.team()?;
        team.assign_work_item(team.coordinator(), id, member)?;
        agentor_diagnostics::info!(
            event = "team_work_item_assigned",
            work_item_id = id.0,
            member = member.0
        );
        Ok(())
    }

    pub fn unassign(&self, id: &WorkItemId) -> Result<(), LocalTeamError> {
        let team = self.team()?;
        team.unassign_work_item(team.coordinator(), id)?;
        agentor_diagnostics::info!(event = "team_work_item_unassigned", work_item_id = id.0);
        Ok(())
    }

    /// Reopens a failed item and drops its failure reason only on success.
    pub fn retry(&self, id: &WorkItemId) -> Result<(), LocalTeamError> {
        let team = self.team()?;
        team.retry_work_item(team.coordinator(), id)?;
        agentor_diagnostics::info!(event = "team_work_item_reopened", work_item_id = id.0);
        Ok(())
    }

    /// Records a manual result or reason after the team accepts the transition.
    /// With no explicit member, the coordinator acts as the owner.
    pub fn finish(
        &self,
        id: WorkItemId,
        outcome: WorkOutcome,
        member: Option<&AgentInstanceId>,
        note: &str,
    ) -> Result<(), LocalTeamError> {
        let team = self.team()?;
        if id.0.trim().is_empty() {
            return Err(LocalTeamError::EmptyWorkItemId);
        }
        if note.trim().is_empty() {
            return Err(match outcome {
                WorkOutcome::Completed => LocalTeamError::EmptyResult,
                WorkOutcome::Failed => LocalTeamError::EmptyFailureReason,
            });
        }
        team.finish_with_note(
            member.unwrap_or_else(|| team.coordinator()),
            &id,
            outcome,
            Vec::new(),
            Some(note.into()),
        )?;
        agentor_diagnostics::info!(
            event = "team_work_item_finished",
            work_item_id = id.0,
            ?outcome
        );
        Ok(())
    }

    pub fn add_member(&self, id: AgentInstanceId) -> Result<(), LocalTeamError> {
        let team = self.team()?;
        if id.0.trim().is_empty() {
            return Err(LocalTeamError::EmptyMemberId);
        }
        Ok(team.add_member(manual_member(id))?)
    }

    pub fn send(&self, message: DirectMessage) -> Result<(), LocalTeamError> {
        let team = self.team()?;
        if message.body.trim().is_empty() {
            return Err(LocalTeamError::EmptyMessage);
        }
        Ok(team.send_direct(message)?)
    }

    pub fn receive(
        &self,
        member: &AgentInstanceId,
    ) -> Result<Option<DirectMessage>, LocalTeamError> {
        Ok(self.team()?.receive_direct(member)?)
    }

    pub fn peek(&self, member: &AgentInstanceId) -> Result<Option<DirectMessage>, LocalTeamError> {
        Ok(self.team()?.peek_direct(member)?)
    }

    pub fn members(&self) -> Result<Vec<Member>, LocalTeamError> {
        Ok(self.team()?.members()?)
    }

    pub fn item(&self, id: &WorkItemId) -> Result<LocalWorkItem, LocalTeamError> {
        let (item, finish_note) = self.team()?.work_item_with_note(id)?;
        Ok(LocalWorkItem { item, finish_note })
    }

    pub fn ready(&self) -> Result<Vec<WorkItem>, LocalTeamError> {
        Ok(self.team()?.ready_work_items()?)
    }

    pub fn snapshot(&self) -> Result<LocalTeamSnapshot, LocalTeamError> {
        let team = self.team()?;
        Ok(LocalTeamSnapshot {
            goal: team.goal().into(),
            coordinator: team.coordinator().clone(),
            members: team.members()?,
            items: team
                .work_items_with_notes()?
                .into_iter()
                .map(|(item, finish_note)| LocalWorkItem { item, finish_note })
                .collect(),
        })
    }

    /// Shares the same board and mailboxes with live agent sessions.
    pub fn shared_team(&self) -> Result<Arc<Team>, LocalTeamError> {
        self.0.team.get().cloned().ok_or(LocalTeamError::NoTeam)
    }

    fn team(&self) -> Result<&Team, LocalTeamError> {
        self.0
            .team
            .get()
            .map(Arc::as_ref)
            .ok_or(LocalTeamError::NoTeam)
    }
}

fn manual_member(instance_id: AgentInstanceId) -> Member {
    Member {
        instance_id,
        profile_id: AgentProfileId("local".into()),
        identity_id: None,
    }
}
