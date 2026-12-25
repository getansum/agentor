use std::{
    error::Error,
    fs::{self, File},
    io::{self},
    path::{Path, PathBuf},
};

use agentor_agents::{Team, TeamError, TeamSnapshot};
use agentor_core::GoalSnapshot;
use agentor_protocol::ExternalActionStatus;
use agentor_storage::{
    ChangeSetId, ConversationId, EnvironmentRoot, FileHistoryError, HistoryWorkspaceId,
    StorageError,
};
use agentor_workspace_change::HistoryOptions;
use agentor_workspace_change::snapshot_preview::publication_lock;
use thiserror::Error;

use agentor_core::{PermissionMode, PermissionPolicy, WorkspaceTrust};
use agentor_model::CancellationToken;
use agentor_storage::project_local;
use agentor_workspace::{SnapshotPath, WorkspaceRoot};

use agentor_workspace_change::snapshot_preview::{
    PreparedSnapshotTransfer, SnapshotTransferMode,
    history::{SnapshotApplyWithHistory, SnapshotApplyWithHistoryError},
};

use crate::{
    effects::{ExternalActionError, ExternalActions},
    host::{TeamHost, WorkerBootstrap},
    session::WorkerError,
    tape::{SessionTape, TEAM_STATE, TapeError},
    team::{AgentInstanceId, AgentProfileId, WorkItem, WorkItemId, WorkRequirement, WorkStatus},
};

/// A work item in an existing conversation of the environment, addressed by
/// the owner conversation and the item.
#[derive(Debug, PartialEq, Eq)]
pub struct WorkItemSelection {
    /// Номер сессии координатора из CLI; резолвится в диалог среды в
    /// `main.rs` перед запуском (каталог среды пользователя, новее выше).
    pub owner_session: u64,
    pub item: WorkItemId,
}

/// Resolves a CLI session number into a coordinator conversation: the n-th
/// entry of the user environment catalog (newest first). Clean start —
/// legacy journal numbers do not resolve.
pub fn owner_conversation(
    environment: &agentor_storage::EnvironmentRoot,
    number: u64,
) -> Option<ConversationId> {
    let store = environment.open().ok()?;
    let conversations = store
        .conversations(agentor_storage::ConversationFilter::All)
        .ok()?;
    conversations
        .get(number.checked_sub(1)? as usize)
        .map(|record| record.id.clone())
}

/// A finished turn with a preview of the exact versions eligible for publication.
/// Dropping it retains the checkout and does not reserve or publish the item.
pub struct IsolatedWorkItemRun {
    pub checkout: PathBuf,
    pub text: Option<String>,
    root: WorkspaceRoot,
    /// The coordinator conversation's tape: board, goal and publication record.
    tape: SessionTape,
    goal: Option<GoalSnapshot>,
    assignment: Assignment,
    change_set: ChangeSetId,
    transfer: PreparedSnapshotTransfer,
}

#[derive(PartialEq, Eq)]
struct Assignment {
    item: WorkItem,
    profile: AgentProfileId,
    assignee: AgentInstanceId,
}

/// Why an isolated coding turn did not produce a publication plan.
#[derive(Debug, Error)]
pub enum IsolatedRunError {
    #[error("an isolated coding turn requires an explicitly trusted source workspace")]
    TrustRequired,
    #[error("an isolated coding turn requires Read/Write mode, got {0:?}")]
    Mode(PermissionMode),
    #[error("an isolated coding turn requires a nonempty prompt")]
    EmptyPrompt,
    #[error(transparent)]
    Repository(#[from] agentor_workspace_change::git_summary::GitSummaryError),
    #[error(transparent)]
    Prepare(#[from] agentor_workspace_change::git_startup_apply::WorktreePrepareError),
    #[error("isolated turn stopped before creating a worktree: {0}")]
    BeforeCheckout(#[source] WorkerError),
    #[error(
        "isolated turn did not prepare a transfer; worktree retained at {checkout:?}: {source}"
    )]
    AfterCheckout {
        checkout: PathBuf,
        #[source]
        source: Box<IsolatedTurnError>,
    },
}

/// Why the private checkout turn of an isolated run did not finish normally.
#[derive(Debug, Error)]
pub enum IsolatedTurnError {
    #[error(transparent)]
    Baseline(#[from] agentor_workspace_change::snapshot_preview::SnapshotPreviewError),
    #[error(transparent)]
    Runtime(#[from] WorkerError),
    #[error("the isolated turn is waiting for an answer")]
    WaitingForAnswer(agentor_protocol::Question),
    #[error("the isolated turn requested permission that requires an interactive session")]
    PermissionRequired,
    #[error("the isolated turn ended with {0:?} instead of Stop")]
    Incomplete(agentor_protocol::FinishReason),
    #[error(transparent)]
    Transfer(#[from] agentor_workspace_change::snapshot_preview::SnapshotApplyError),
}

#[derive(Debug, Error)]
pub enum WorkItemRunError {
    #[error(transparent)]
    Effects(#[from] ExternalActionError),
    #[error("could not read the conversation tape: {0}")]
    Tape(#[from] TapeError),
    #[error(transparent)]
    Cancelled(#[from] WorkerError),
    #[error(transparent)]
    Root(#[from] agentor_workspace::WorkspaceRootError),
    #[error(transparent)]
    Isolated(#[from] IsolatedRunError),
    #[error("cannot open the project-local team or Undo history: {0}")]
    Project(#[source] Box<dyn Error>),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Team(#[from] TeamError),
    #[error("a work item needs the environment of the saved conversation")]
    NoEnvironment,
    #[error("the conversation {0} does not exist in the environment")]
    UnknownConversation(ConversationId),
    #[error("session {0} is not in the environment catalog")]
    MissingSession(u64),
    #[error("the conversation has no durable team")]
    NoTeam,
    #[error("the durable team snapshot is invalid")]
    InvalidTeam,
    #[error("the work item must be assigned before running it in a worktree")]
    Unassigned,
    #[error("the work item changed during the isolated run")]
    ItemChanged,
    #[error("the coordinator's saved goal changed during the isolated run")]
    GoalChanged,
    #[error("cannot read the coordinator's saved goal: {0}")]
    Goal(#[source] TapeError),
    #[error("project-local Agentor data cannot be transferred: {0:?}")]
    ProjectDataPath(SnapshotPath),
    #[error("the checkout at {checkout:?} retains {path:?}, which exceeds the Undo size limit")]
    UndoLimit {
        checkout: PathBuf,
        path: SnapshotPath,
    },
    #[error("publication already attempted for this work item; inspect history ID {} and the retained checkout", .0.as_str())]
    AlreadyAttempted(ChangeSetId),
    #[error("cannot reserve work item publication: {0}")]
    Reservation(#[from] io::Error),
    #[error(transparent)]
    HistoryId(#[from] FileHistoryError),
    #[error(transparent)]
    Publication(#[from] SnapshotApplyWithHistoryError),
}

/// Inputs of one foreground coding turn in a detached Git worktree. The host
/// runs the turn; the team only uses the resulting plan for publication.
#[derive(Clone)]
pub struct IsolatedOptions<'a> {
    /// The source repository root with the caller's current trust decision in
    /// `policy`, which must explicitly grant trust and select Read/Write.
    /// Relative `config_path` is resolved in the initialized checkout.
    pub source: WorkerBootstrap<'a>,
    /// Full source commit object ID as text.
    pub commit_oid: &'a str,
    /// Absolute, nonexistent directory outside the source worktree.
    pub checkout: &'a Path,
    /// The nonempty list of paths to initialize, capture and consider for transfer.
    pub paths: &'a [SnapshotPath],
    /// The environment holding the coordinator conversation's tape; a work
    /// item run without it cannot read the board, the goal or the record of
    /// earlier publications.
    pub environment: Option<EnvironmentRoot>,
    /// The runtime key of the private, in-memory coding session.
    pub session_id: agentor_storage::SessionId,
    pub prompt: String,
    pub mode: SnapshotTransferMode,
}

/// A finished isolated turn with a preview of the exact versions eligible for
/// publication. Dropping it retains the checkout and publishes nothing.
pub struct IsolatedRun {
    pub checkout: PathBuf,
    pub text: Option<String>,
    pub transfer: PreparedSnapshotTransfer,
}

/// Runs the existing isolated turn for an assigned item on the durable local board.
/// The work item's expected result accompanies the operator's prompt. A write policy
/// must already be authorized. The caller can inspect the plan before publishing.
pub async fn run_work_item(
    host: &dyn TeamHost,
    options: IsolatedOptions<'_>,
    selection: WorkItemSelection,
    cancellation: &CancellationToken,
) -> Result<IsolatedWorkItemRun, WorkItemRunError> {
    require_write_policy(options.source.policy)?;
    check_cancellation(cancellation)?;
    let root = WorkspaceRoot::new(options.source.directory)?;
    if options.prompt.trim().is_empty() {
        return Err(IsolatedRunError::EmptyPrompt.into());
    }
    let environment = options
        .environment
        .clone()
        .or_else(|| agentor_storage::EnvironmentRoot::user_default().ok())
        .ok_or(WorkItemRunError::NoEnvironment)?;
    // Номер сессии CLI резолвится в диалог координатора: n-й диалог
    // каталога среды (новее выше).
    let owner = owner_conversation(&environment, selection.owner_session)
        .ok_or(WorkItemRunError::MissingSession(selection.owner_session))?;
    let tape = match SessionTape::open(&environment, owner) {
        Ok(tape) => tape,
        Err(TapeError::Storage(agentor_storage::EnvironmentError::UnknownConversation { id })) => {
            return Err(WorkItemRunError::UnknownConversation(id));
        }
        Err(error) => return Err(error.into()),
    };
    let project = open_project(&root)?;
    let assignment = read_assignment(&tape, &selection.item)?;
    if assignment.item.requirement != WorkRequirement::Manual {
        return Err(WorkItemRunError::Unassigned);
    }
    let goal = read_goal(&tape)?;
    if assignment.item.goal.map(|goal| (goal.id, goal.revision))
        != goal.as_ref().map(|goal| (goal.id.0, goal.revision.0))
    {
        return Err(WorkItemRunError::GoalChanged);
    }
    let change_set = change_set(tape.conversation_id(), &assignment.item.spec.id)?;
    let local = local_path(&root);
    require_unattempted(&local, &change_set)?;
    require_no_intent(&ExternalActions::new(tape.clone()), &change_set)?;
    check_paths(&root, &local, options.paths.iter())?;
    let prompt = format!(
        "Work item expected result:\n{}\n\nOperator instructions:\n{}",
        assignment.item.spec.expected_result, options.prompt
    );
    let profile = options
        .source
        .profile
        .or(match assignment.profile.0.as_str() {
            "default" | "local" => None,
            named => Some(named),
        });
    drop(project);

    let result = host
        .run_isolated(
            IsolatedOptions {
                source: WorkerBootstrap {
                    directory: root.as_path(),
                    profile,
                    ..options.source
                },
                prompt,
                ..options
            },
            cancellation,
        )
        .await?;
    Ok(IsolatedWorkItemRun {
        checkout: result.checkout,
        text: result.text,
        root,
        tape,
        goal,
        assignment,
        change_set,
        transfer: result.transfer,
    })
}

impl IsolatedWorkItemRun {
    pub(crate) fn lock_unpublished(
        root: &WorkspaceRoot,
        scope: &ExternalActions,
        item: &WorkItemId,
    ) -> Result<impl Drop + use<>, WorkItemRunError> {
        if !scope.project_owner(root)? {
            return Err(WorkItemRunError::NoTeam);
        }
        let local = local_path(root);
        let lock = publication_lock(&local).map_err(WorkItemRunError::Project)?;
        let id = change_set(scope.tape().conversation_id(), item)?;
        require_unattempted(&local, &id)?;
        require_no_intent(scope, &id)?;
        Ok(lock)
    }
    pub(crate) fn from_managed(
        root: WorkspaceRoot,
        scope: &ExternalActions,
        item: &WorkItemId,
        agent: &AgentInstanceId,
        checkout: PathBuf,
        transfer: PreparedSnapshotTransfer,
    ) -> Result<Self, WorkItemRunError> {
        if !scope.project_owner(&root)? {
            return Err(WorkItemRunError::NoTeam);
        }
        let tape = scope.tape().clone();
        let assignment = read_assignment(&tape, item)?;
        let goal = scope.owner_goal()?;
        if assignment.assignee != *agent {
            return Err(WorkItemRunError::ItemChanged);
        }
        if goal.as_ref().map(|goal| (goal.id, goal.revision)) != scope.goal_reference()
            || assignment.item.goal.map(|goal| (goal.id, goal.revision))
                != scope
                    .goal_reference()
                    .map(|(id, revision)| (id.0, revision.0))
            || goal
                .as_ref()
                .is_some_and(|goal| goal.status != agentor_core::GoalStatus::Active)
        {
            return Err(WorkItemRunError::GoalChanged);
        }
        let change_set = change_set(tape.conversation_id(), item)?;
        require_unattempted(&local_path(&root), &change_set)?;
        Ok(Self {
            checkout,
            text: None,
            root,
            tape,
            goal,
            assignment,
            change_set,
            transfer,
        })
    }

    pub fn paths(&self) -> impl ExactSizeIterator<Item = &SnapshotPath> {
        self.transfer.paths()
    }

    /// Consume a plan after explicit operator confirmation. Recheck the policy,
    /// assignment, saved coordinator goal, and exact destination versions. At most one nonempty attempt
    /// per item is allowed, including after Undo. Partial writes use one change
    /// set for the confirmed prefix. An interrupted attempt is never replayed.
    /// The board assignment is left for the operator to resolve.
    pub fn publish_confirmed(
        self,
        policy: PermissionPolicy,
        cancellation: &CancellationToken,
    ) -> Result<SnapshotApplyWithHistory, WorkItemRunError> {
        require_write_policy(policy)?;
        let workspace = agentor_tools::Workspace::new(&self.root)
            .map_err(|error| WorkItemRunError::Project(error.into()))?;
        self.publish_to(&workspace, policy, cancellation)
    }

    pub(crate) fn publish_to(
        self,
        workspace: &agentor_tools::Workspace,
        policy: PermissionPolicy,
        cancellation: &CancellationToken,
    ) -> Result<SnapshotApplyWithHistory, WorkItemRunError> {
        if policy.workspace_trust() != WorkspaceTrust::Trusted {
            return Err(IsolatedRunError::TrustRequired.into());
        }
        if policy.mode() == PermissionMode::ReadOnly {
            return Err(IsolatedRunError::Mode(policy.mode()).into());
        }
        check_cancellation(cancellation)?;
        self.check_goal()?;
        if self.paths().len() == 0 {
            return Ok(SnapshotApplyWithHistory {
                confirmed: Vec::new(),
                recorded_change_set: None,
            });
        }

        let local = local_path(&self.root);
        let project = open_project(&self.root)?;
        check_paths(&self.root, &local, self.paths())?;
        // Serialize checked publication between cooperating work-item runs, including
        // those for different items. The lock is released on process exit.
        let _lock = publication_lock(&local).map_err(WorkItemRunError::Project)?;
        require_unattempted(&local, &self.change_set)?;
        if read_assignment(&self.tape, &self.assignment.item.spec.id)? != self.assignment {
            return Err(WorkItemRunError::ItemChanged);
        }
        let mut history = project.history.open().map_err(WorkItemRunError::Project)?;
        self.transfer
            .check_current()
            .map_err(|source| SnapshotApplyWithHistoryError::Apply {
                source,
                recorded_change_set: None,
            })?;
        self.check_goal()?;
        check_cancellation(cancellation)?;

        // Keep this marker even if a write fails or the process exits before
        // history is appended: source writes and SQLite cannot commit together.
        // A committed intent on the tape also guards the crash window before
        // the marker.
        let scope = ExternalActions::new(self.tape.clone());
        require_no_intent(&scope, &self.change_set)?;
        let attempt = scope.begin_work_item_publication(
            agentor_protocol::WorkItemPublication {
                work_item: self.assignment.item.spec.id.0.clone(),
                change_set: self.change_set.as_str().to_owned(),
            },
            &self.assignment.assignee.0,
            self.goal.as_ref().map(|goal| (goal.id, goal.revision)),
        )?;
        if let Err(error) = check_cancellation(cancellation) {
            attempt.finish_turn(ExternalActionStatus::Cancelled);
            return Err(error);
        }
        File::create_new(reservation_path(&local, &self.change_set))?.sync_all()?;
        #[cfg(unix)]
        File::open(&local)?.sync_all()?;
        let receipts = receipt_directory(&local, &self.change_set);
        fs::create_dir(&receipts)?;
        #[cfg(unix)]
        File::open(&local)?.sync_all()?;
        let result = self.transfer.publish_with_workspace_history(
            workspace,
            || !cancellation.is_cancelled(),
            history.recording(&self.change_set),
            &receipts,
        );
        match &result {
            Ok(_) => attempt.finish_turn(ExternalActionStatus::Completed),
            Err(SnapshotApplyWithHistoryError::History { .. }) => (),
            Err(error) if error.unknown_path().is_some() => (),
            Err(_) => attempt.finish_turn(ExternalActionStatus::Failed),
        }
        Ok(result?)
    }

    fn check_goal(&self) -> Result<(), WorkItemRunError> {
        let revision = |goal: &GoalSnapshot| (goal.id, goal.revision, goal.status);
        if read_goal(&self.tape)?.as_ref().map(revision) != self.goal.as_ref().map(revision) {
            return Err(WorkItemRunError::GoalChanged);
        }
        Ok(())
    }
}

fn require_write_policy(policy: PermissionPolicy) -> Result<(), WorkItemRunError> {
    use agentor_core::{PermissionAction, PermissionDecision};
    if policy.evaluate(PermissionAction::ActivateExecutableSettings) != PermissionDecision::Allow {
        return Err(IsolatedRunError::TrustRequired.into());
    }
    if policy.mode() != PermissionMode::ReadWrite {
        return Err(IsolatedRunError::Mode(policy.mode()).into());
    }
    Ok(())
}

fn check_cancellation(token: &CancellationToken) -> Result<(), WorkItemRunError> {
    if token.is_cancelled() {
        return Err(WorkerError::Cancelled.into());
    }
    Ok(())
}

/// The coordinator's saved goal from its tape.
fn read_goal(tape: &SessionTape) -> Result<Option<GoalSnapshot>, WorkItemRunError> {
    Ok(tape.goal()?)
}

fn change_set(conversation: &str, item: &WorkItemId) -> Result<ChangeSetId, WorkItemRunError> {
    let key = serde_json::to_vec(&(conversation, &item.0))
        .map_err(|error| WorkItemRunError::Project(error.into()))?;
    Ok(ChangeSetId::new(format!(
        "work-item-{}",
        blake3::hash(&key)
    ))?)
}

/// The project-local store a work item needs beyond the conversation tape:
/// the Undo history. It prepares `.agentor/local` exactly as the runtime does,
/// without depending on the runtime.
struct ProjectView {
    history: HistoryOptions,
}

fn open_project(root: &WorkspaceRoot) -> Result<ProjectView, WorkItemRunError> {
    let local = project_local::prepare_local_directory(root)
        .map_err(|error| WorkItemRunError::Project(error.into()))?;
    let history = HistoryOptions {
        journal_database: project_local::database_path(&local, "history")?,
        version_database: project_local::database_path(&local, "versions")?,
        workspace: HistoryWorkspaceId::new("project")?,
    };
    Ok(ProjectView { history })
}

/// The saved board of the owner conversation.
fn read_assignment(tape: &SessionTape, item: &WorkItemId) -> Result<Assignment, WorkItemRunError> {
    let state = tape
        .saved_value(TEAM_STATE)
        .map_err(WorkItemRunError::Tape)?
        .ok_or(WorkItemRunError::NoTeam)?;
    if serde_json::to_vec(&state)
        .map_err(|_| WorkItemRunError::InvalidTeam)?
        .len()
        > 1024 * 1024
    {
        return Err(WorkItemRunError::InvalidTeam);
    }
    let snapshot: TeamSnapshot =
        serde_json::from_value(state).map_err(|_| WorkItemRunError::InvalidTeam)?;
    let team = Team::restore(snapshot, |_| Err(TeamError::Persistence));
    let item = team.work_item(item)?;
    let assignee = match (&item.requirement, &item.status) {
        (WorkRequirement::Manual, WorkStatus::Assigned(owner))
        | (WorkRequirement::Implementation, WorkStatus::Submitted(owner)) => owner,
        _ => return Err(WorkItemRunError::Unassigned),
    };
    let profile = team
        .members()?
        .into_iter()
        .find(|member| member.instance_id == *assignee)
        .ok_or(WorkItemRunError::InvalidTeam)?
        .profile_id;
    let assignee = assignee.clone();
    Ok(Assignment {
        item,
        profile,
        assignee,
    })
}

fn local_path(root: &WorkspaceRoot) -> PathBuf {
    root.as_path().join(".agentor/local")
}

fn require_no_intent(scope: &ExternalActions, id: &ChangeSetId) -> Result<(), WorkItemRunError> {
    if scope.actions()?.iter().any(|action| {
        action
            .publication
            .as_ref()
            .is_some_and(|p| p.change_set == id.as_str())
            && action.status != ExternalActionStatus::Cancelled
    }) {
        return Err(WorkItemRunError::AlreadyAttempted(id.clone()));
    }
    Ok(())
}

fn receipt_directory(local: &Path, id: &ChangeSetId) -> PathBuf {
    local.join(format!("{}.receipts", id.as_str()))
}

pub(crate) fn recover_publication(
    root: &WorkspaceRoot,
    id: &ChangeSetId,
) -> Result<agentor_workspace_change::snapshot_preview::Recovery, Box<dyn Error>> {
    if !id
        .as_str()
        .strip_prefix("work-item-")
        .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err("invalid work-item publication identity".into());
    }
    let local = local_path(root);
    let _lock = publication_lock(&local).map_err(WorkItemRunError::Project)?;
    let already_recorded = !project_local::recorded_publication(root, id)?.is_empty();
    let receipts = receipt_directory(&local, id);
    match receipts.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err("publication receipt directory is missing; reconcile the owner tape and working tree without replaying publication".into());
        }
        result => {
            result?;
        }
    }
    let project = open_project(root)?;
    let mut history = project.history.open()?;
    agentor_workspace_change::snapshot_preview::recover_receipts(
        root,
        &receipts,
        history.recording(id),
        already_recorded,
    )
}

fn reservation_path(local: &Path, id: &ChangeSetId) -> PathBuf {
    local.join(format!("{}.attempted", id.as_str()))
}

fn require_unattempted(local: &Path, id: &ChangeSetId) -> Result<(), WorkItemRunError> {
    match reservation_path(local, id).symlink_metadata() {
        Ok(_) => Err(WorkItemRunError::AlreadyAttempted(id.clone())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn check_paths<'a>(
    root: &WorkspaceRoot,
    local: &Path,
    paths: impl Iterator<Item = &'a SnapshotPath>,
) -> Result<(), WorkItemRunError> {
    for path in paths {
        let target = root.as_path().join(path.as_path());
        if target.starts_with(local) {
            return Err(WorkItemRunError::ProjectDataPath(path.clone()));
        }
        let resolved = fs::canonicalize(&target).or_else(|error| {
            if error.kind() != io::ErrorKind::NotFound {
                return Err(error);
            }
            let parent = target.parent().ok_or(error)?;
            Ok(parent.canonicalize()?.join(
                target
                    .file_name()
                    .ok_or_else(|| io::Error::other("missing publication filename"))?,
            ))
        });
        match resolved {
            Ok(resolved) if resolved.starts_with(local) => {
                return Err(WorkItemRunError::ProjectDataPath(path.clone()));
            }
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}
