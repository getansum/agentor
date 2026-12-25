//! Local team operations and their persistence on the owner conversation's
//! tape: the board is saved as the `team` state, the goal it dispatches under
//! is read from the same tape, and a restarted session restores the team from
//! there.

use std::sync::{Arc, Mutex, OnceLock};

use agentor_agents::TeamSnapshot;
pub use agentor_agents::{
    AgentIdentityId, AgentInstanceId, AgentProfileId, DirectMessage, Member, Team, TeamError,
    TeamId, WorkItem, WorkItemId, WorkItemSpec, WorkOutcome, WorkRequirement, WorkStatus,
};
use agentor_protocol::{Payload, TeamPayload, TeamSaved};
use agentor_storage::Seq;
use thiserror::Error;

use crate::tape::{SessionTape, TEAM_STATE};

/// Largest serialized team snapshot kept on the tape.
const MAX_TEAM_BYTES: usize = 1024 * 1024;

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
    persistence: OnceLock<TeamTape>,
    setup: Mutex<()>,
}

/// The owner conversation's tape as the board's persistence. The board is
/// one state of the conversation with one writer at a time: a holder replaces
/// only the version it has seen, so a session left open while another one
/// changed the board cannot overwrite that change.
#[derive(Clone)]
struct TeamTape {
    tape: SessionTape,
    /// Position of the board version this holder read or wrote last.
    seen: Arc<Mutex<Option<Seq>>>,
}

impl TeamTape {
    fn new(tape: SessionTape) -> Self {
        Self {
            tape,
            seen: Arc::default(),
        }
    }

    /// The active goal of the owner conversation, read when work is assigned.
    fn goal_source(
        &self,
    ) -> impl Fn() -> Result<Option<agentor_agents::WorkGoal>, TeamError> + Send + Sync + 'static
    {
        let tape = self.tape.clone();
        move || {
            tape.goal()
                .map(|goal| {
                    goal.map(|goal| agentor_agents::WorkGoal {
                        id: goal.id.0,
                        revision: goal.revision.0,
                    })
                })
                .map_err(|_| TeamError::Persistence)
        }
    }

    /// Saves every board change as the `team` state of the owner conversation.
    fn writer(&self) -> impl Fn(&TeamSnapshot) -> Result<(), TeamError> + Send + Sync + 'static {
        let persistence = self.clone();
        move |snapshot| {
            let state = serde_json::to_value(snapshot).map_err(|_| TeamError::Persistence)?;
            if serde_json::to_vec(&state)
                .map_err(|_| TeamError::Persistence)?
                .len()
                > MAX_TEAM_BYTES
            {
                return Err(TeamError::Persistence);
            }
            let mut seen = persistence
                .seen
                .lock()
                .map_err(|_| TeamError::Unavailable)?;
            let saved = persistence
                .tape
                .replace_state(
                    TEAM_STATE,
                    *seen,
                    &Payload::Team(TeamPayload::Saved(TeamSaved { state })),
                )
                .map_err(|_| TeamError::Persistence)?;
            *seen = Some(saved);
            Ok(())
        }
    }

    /// The saved board, when the conversation has one. The holder has now
    /// seen this version.
    fn restore(&self) -> Result<Option<TeamSnapshot>, TeamError> {
        let mut seen = self.seen.lock().map_err(|_| TeamError::Unavailable)?;
        let saved = self
            .tape
            .state_at(TEAM_STATE)
            .map_err(|_| TeamError::Persistence)?;
        *seen = saved.as_ref().map(|(position, _)| *position);
        let Some((_, payload)) = saved else {
            return Ok(None);
        };
        let Payload::Team(TeamPayload::Saved(TeamSaved { state })) =
            serde_json::from_value(payload).map_err(|_| TeamError::Persistence)?
        else {
            return Err(TeamError::Persistence);
        };
        if serde_json::to_vec(&state)
            .map_err(|_| TeamError::Persistence)?
            .len()
            > MAX_TEAM_BYTES
        {
            return Err(TeamError::Persistence);
        }
        serde_json::from_value(state).map_err(|_| TeamError::Persistence)
    }
}

impl LocalTeam {
    /// Binds the board to the owner conversation's tape and restores the saved
    /// team from it. The first binding wins; later ones share it.
    pub fn bind_tape(&self, tape: SessionTape) -> Result<(), LocalTeamError> {
        let _setup = self.0.setup.lock().map_err(|_| TeamError::Unavailable)?;
        if self.0.persistence.get().is_some() {
            return Ok(());
        }
        let persistence = TeamTape::new(tape.clone());
        if let Some(snapshot) = persistence.restore()? {
            let team = Team::restore(snapshot, persistence.writer())
                .with_goal_source(persistence.goal_source());
            self.0
                .team
                .set(Arc::new(team))
                .map_err(|_| TeamError::Persistence)?;
        }
        self.0
            .persistence
            .set(persistence)
            .map_err(|_| TeamError::Persistence)?;
        Ok(())
    }

    /// The owner conversation's tape the board is bound to, when it is bound.
    pub fn tape(&self) -> Option<SessionTape> {
        self.0
            .persistence
            .get()
            .map(|persistence| persistence.tape.clone())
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
        if let Some(persistence) = self.0.persistence.get() {
            team = team
                .with_persistence(persistence.writer())?
                .with_goal_source(persistence.goal_source());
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tape::SharedEnvironment;
    use agentor_storage::ConversationId;

    fn environment() -> (tempfile::TempDir, SharedEnvironment, ConversationId) {
        let directory = tempfile::tempdir().expect("tempdir");
        let mut store = agentor_storage::EnvironmentRoot::at(directory.path().join("environment"))
            .initialize()
            .expect("environment");
        let conversation = ConversationId::new("owner").expect("id");
        store
            .create_conversation(
                conversation.clone(),
                agentor_storage::ConversationScope::System,
                None,
                0,
            )
            .expect("conversation");
        (directory, SharedEnvironment::new(store), conversation)
    }

    #[test]
    fn a_team_is_restored_from_the_owner_tape() {
        let (_directory, store, conversation) = environment();
        let tape = SessionTape::new(store.clone(), conversation.clone());
        let first = LocalTeam::default();
        first.bind_tape(tape.clone()).expect("bound");
        first.create("Ship the feature").expect("created");
        first
            .add(WorkItemSpec {
                id: WorkItemId("item".into()),
                expected_result: "A test".into(),
                dependencies: std::collections::BTreeSet::new(),
            })
            .expect("added");
        assert!(first.tape().is_some());

        let reopened = LocalTeam::default();
        reopened.bind_tape(tape.clone()).expect("bound again");
        let snapshot = reopened.snapshot().expect("snapshot");
        assert_eq!(snapshot.goal, "Ship the feature");
        assert_eq!(snapshot.items.len(), 1);
        assert_eq!(snapshot.items[0].item.spec.id.0, "item");
        reopened.claim(&WorkItemId("item".into())).expect("claimed");
        reopened
            .finish(
                WorkItemId("item".into()),
                WorkOutcome::Completed,
                None,
                "done",
            )
            .expect("finished");
        assert_eq!(
            reopened
                .item(&WorkItemId("item".into()))
                .expect("item")
                .item
                .status,
            WorkStatus::Completed(snapshot.coordinator.clone())
        );
        // Boards bound before the change keep their in-memory state, as
        // separate runtimes always did; a later binding reads the tape.
        assert_eq!(
            first
                .item(&WorkItemId("item".into()))
                .expect("item")
                .item
                .status,
            WorkStatus::Open
        );
        let third = LocalTeam::default();
        third.bind_tape(tape).expect("bound");
        assert_eq!(
            third
                .item(&WorkItemId("item".into()))
                .expect("item")
                .item
                .status,
            WorkStatus::Completed(snapshot.coordinator.clone())
        );
        assert!(LocalTeam::default().tape().is_none());
    }
}
