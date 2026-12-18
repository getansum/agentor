use std::{
    error::Error,
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use agentor_agents::{Team, TeamError, TeamSnapshot};
use agentor_core::GoalSnapshot;
use agentor_storage::{ChangeSetId, FileHistoryError, SessionId, SessionStore, StorageError};
use thiserror::Error;

use super::{
    IsolatedOptions, IsolatedRunError, check_cancellation, require_write_policy, run_isolated,
};
use crate::{
    CancellationToken, PermissionPolicy, RuntimeError, SnapshotPath, WorkspaceRoot,
    application::SessionServices,
    file_history::MAX_EDIT_BYTES,
    journal::{
        ExternalActionError, ExternalActionStatus, Journal, SessionReadError, WorkItemPublication,
    },
    project_data::{ProjectData, SESSION_PATH},
    snapshot_preview::{
        PreparedSnapshotTransfer,
        history::{SnapshotApplyWithHistory, SnapshotApplyWithHistoryError},
    },
    team::{AgentInstanceId, AgentProfileId, WorkItem, WorkItemId, WorkRequirement, WorkStatus},
};

/// A work item in an existing project-local conversation, addressed by its catalog number.
#[derive(Debug, PartialEq, Eq)]
pub struct WorkItemSelection {
    pub session_number: i64,
    pub item: WorkItemId,
}

/// A finished turn with a preview of the exact versions eligible for publication.
/// Dropping it retains the checkout and does not reserve or publish the item.
pub struct IsolatedWorkItemRun {
    pub checkout: PathBuf,
    pub text: Option<String>,
    root: WorkspaceRoot,
    session: SessionId,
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

#[derive(Debug, Error)]
pub enum WorkItemRunError {
    #[error(transparent)]
    Journal(#[from] ExternalActionError),
    #[error(transparent)]
    Isolated(#[from] IsolatedRunError),
    #[error(transparent)]
    Cancelled(#[from] RuntimeError),
    #[error(transparent)]
    Root(#[from] agentor_workspace::WorkspaceRootError),
    #[error("cannot open the project-local team or Undo history: {0}")]
    Project(#[source] Box<dyn Error>),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Team(#[from] TeamError),
    #[error("the project-local session {0} does not exist")]
    UnknownSession(i64),
    #[error("the session has no durable team")]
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
    Goal(#[from] SessionReadError),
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

/// Runs the existing isolated turn for an assigned item on the durable local board.
/// The work item's expected result accompanies the operator's prompt. A write policy
/// must already be authorized. The caller can inspect the plan before publishing.
pub async fn run_work_item(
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
    let database = root.as_path().join(SESSION_PATH);
    if !database.try_exists()? {
        return Err(WorkItemRunError::UnknownSession(selection.session_number));
    }
    let project = open_project(&root, &mut SessionServices::default())?;
    let session = project
        .store
        .catalog(&project.catalog_key)?
        .into_iter()
        .find(|entry| entry.number == selection.session_number)
        .ok_or(WorkItemRunError::UnknownSession(selection.session_number))?
        .id;
    let assignment = read_assignment(&project.store, &session, &selection.item)?;
    if assignment.item.requirement != WorkRequirement::Manual {
        return Err(WorkItemRunError::Unassigned);
    }
    let goal = Journal::saved_goal(&database, &session, &root)?;
    if assignment.item.goal.map(|goal| (goal.id, goal.revision))
        != goal.as_ref().map(|goal| (goal.id.0, goal.revision.0))
    {
        return Err(WorkItemRunError::GoalChanged);
    }
    let change_set = change_set(&session, &assignment.item.spec.id)?;
    let local = local_path(&root);
    require_unattempted(&local, &change_set)?;
    require_no_intent(
        &Journal::operation_scope_at(&database, &session, &root),
        &change_set,
    )?;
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

    let result = run_isolated(
        IsolatedOptions {
            source: crate::BootstrapOptions {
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
    if let Some(path) = result.transfer.oversized_revisions(MAX_EDIT_BYTES) {
        return Err(WorkItemRunError::UndoLimit {
            checkout: result.checkout,
            path: path.clone(),
        });
    }
    Ok(IsolatedWorkItemRun {
        checkout: result.checkout,
        text: result.text,
        root,
        session,
        goal,
        assignment,
        change_set,
        transfer: result.transfer,
    })
}

impl IsolatedWorkItemRun {
    pub(crate) fn lock_unpublished(
        root: &WorkspaceRoot,
        scope: &crate::journal::ExternalActions,
        item: &WorkItemId,
    ) -> Result<impl Drop + use<>, WorkItemRunError> {
        let owner = scope
            .project_owner(&root.as_path().join(SESSION_PATH))
            .ok_or(WorkItemRunError::NoTeam)?;
        let local = local_path(root);
        let lock = publication_lock(&local)?;
        let id = change_set(&owner, item)?;
        require_unattempted(&local, &id)?;
        require_no_intent(scope, &id)?;
        Ok(lock)
    }
    pub(crate) fn from_managed(
        root: WorkspaceRoot,
        scope: &crate::journal::ExternalActions,
        item: &WorkItemId,
        agent: &AgentInstanceId,
        checkout: PathBuf,
        transfer: PreparedSnapshotTransfer,
    ) -> Result<Self, WorkItemRunError> {
        let database = root.as_path().join(SESSION_PATH);
        let session = scope
            .project_owner(&database)
            .ok_or(WorkItemRunError::NoTeam)?;
        let assignment = read_assignment(&SessionStore::open(&database)?, &session, item)?;
        let goal = scope.owner_goal(&root)?;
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
        if let Some(path) = transfer.oversized_revisions(MAX_EDIT_BYTES) {
            return Err(WorkItemRunError::UndoLimit {
                checkout,
                path: path.clone(),
            });
        }
        let change_set = change_set(&session, item)?;
        require_unattempted(&local_path(&root), &change_set)?;
        Ok(Self {
            checkout,
            text: None,
            root,
            session,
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
        let workspace = agentor_tools::Workspace::new(&self.root)?;
        self.publish_to(&workspace, policy, cancellation)
    }

    pub(crate) fn publish_to(
        self,
        workspace: &agentor_tools::Workspace,
        policy: PermissionPolicy,
        cancellation: &CancellationToken,
    ) -> Result<SnapshotApplyWithHistory, WorkItemRunError> {
        if policy.workspace_trust() != crate::WorkspaceTrust::Trusted {
            return Err(IsolatedRunError::TrustRequired.into());
        }
        if policy.mode() == crate::PermissionMode::ReadOnly {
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
        let mut services = SessionServices::default();
        let project = open_project(&self.root, &mut services)?;
        check_paths(&self.root, &local, self.paths())?;
        // Serialize checked publication between cooperating work-item runs, including
        // those for different items. The lock is released on process exit.
        let _lock = publication_lock(&local)?;
        require_unattempted(&local, &self.change_set)?;
        if read_assignment(&project.store, &self.session, &self.assignment.item.spec.id)?
            != self.assignment
        {
            return Err(WorkItemRunError::ItemChanged);
        }
        let mut history = services
            .history
            .ok_or_else(|| io::Error::other("missing project-local history"))?
            .open()
            .map_err(WorkItemRunError::Project)?;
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
        let journal = Journal::operation_scope_at(
            &self.root.as_path().join(SESSION_PATH),
            &self.session,
            &self.root,
        );
        // A committed intent also guards the crash window before the marker.
        require_no_intent(&journal, &self.change_set)?;
        let attempt = journal.begin_work_item_publication(
            WorkItemPublication {
                work_item: self.assignment.item.spec.id.0.clone(),
                change_set: self.change_set.as_str().to_owned(),
            },
            &self.assignment.assignee.0,
            self.goal.as_ref().map(|goal| (goal.id, goal.revision)),
        )?;
        if let Err(error) = check_cancellation(cancellation) {
            attempt.finish_turn(ExternalActionStatus::Cancelled);
            return Err(error.into());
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
            Err(_) => attempt.finish_turn(ExternalActionStatus::Failed),
        }
        Ok(result?)
    }

    fn check_goal(&self) -> Result<(), WorkItemRunError> {
        let database = self.root.as_path().join(SESSION_PATH);
        let revision = |goal: &GoalSnapshot| (goal.id, goal.revision, goal.status);
        if Journal::saved_goal(&database, &self.session, &self.root)?
            .as_ref()
            .map(revision)
            != self.goal.as_ref().map(revision)
        {
            return Err(WorkItemRunError::GoalChanged);
        }
        Ok(())
    }
}

fn change_set(session: &SessionId, item: &WorkItemId) -> Result<ChangeSetId, WorkItemRunError> {
    let key = serde_json::to_vec(&(session.as_str(), &item.0))
        .map_err(|error| WorkItemRunError::Project(Box::new(error)))?;
    Ok(ChangeSetId::new(format!(
        "work-item-{}",
        blake3::hash(&key)
    ))?)
}

fn open_project(
    root: &WorkspaceRoot,
    services: &mut SessionServices,
) -> Result<ProjectData, WorkItemRunError> {
    ProjectData::open(root, None, services).map_err(WorkItemRunError::Project)
}

fn read_assignment(
    store: &SessionStore,
    session: &SessionId,
    item: &WorkItemId,
) -> Result<Assignment, WorkItemRunError> {
    let (_, bytes) = store
        .load_team(b".", session)?
        .ok_or(WorkItemRunError::NoTeam)?;
    if bytes.len() > 1024 * 1024 {
        return Err(WorkItemRunError::InvalidTeam);
    }
    let snapshot: TeamSnapshot =
        serde_json::from_slice(&bytes).map_err(|_| WorkItemRunError::InvalidTeam)?;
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

struct PublicationLock(File);

impl Drop for PublicationLock {
    fn drop(&mut self) {
        // A concurrently forked child can still hold a copy of this descriptor
        // until exec. Release the lock explicitly rather than relying on close.
        if self.0.unlock().is_err() {
            tracing::warn!(event = "publication_unlock_failed");
        }
    }
}

fn publication_lock(local: &Path) -> Result<PublicationLock, WorkItemRunError> {
    if local.canonicalize()? != local {
        return Err(io::Error::other("project data directory changed").into());
    }
    let path = local.join("isolated-publication.lock");
    match path.symlink_metadata() {
        Ok(metadata) if !metadata.is_file() => {
            return Err(io::Error::other("expected a regular publication lock file").into());
        }
        Ok(_) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.try_lock().map_err(io::Error::from)?;
    Ok(PublicationLock(file))
}

fn require_no_intent(
    scope: &crate::journal::ExternalActions,
    id: &ChangeSetId,
) -> Result<(), WorkItemRunError> {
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
) -> Result<(), Box<dyn Error>> {
    if !id
        .as_str()
        .strip_prefix("work-item-")
        .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err("invalid work-item publication identity".into());
    }
    let local = local_path(root);
    let _lock = publication_lock(&local)?;
    if !crate::project_data::recorded_publication(root, id)?.is_empty() {
        return Ok(());
    }
    let receipts = receipt_directory(&local, id);
    match receipts.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => {
            result?;
        }
    }
    let mut services = SessionServices::default();
    let _project = open_project(root, &mut services)?;
    let mut history = services
        .history
        .ok_or("missing publication history")?
        .open()?;
    crate::snapshot_preview::history::recover_receipts(&receipts, history.recording(id))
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
