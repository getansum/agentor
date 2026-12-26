//! Worktree ownership and integration of managed coding turns.
use std::{
    error::Error,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};

use agentor_git::{CommitOid, Repository, WorktreeHead};
use agentor_protocol::{AttemptId, ExternalActionStatus};
use agentor_tools::Workspace;
use serde_json::{Value, json};

use super::{AgentInstanceId, Coordination, ExternalActions};
use crate::host::WorkerSelection;
use agentor_core::{PermissionMode, PermissionPolicy, WorkspaceTrust};
use agentor_model::CancellationToken;
use agentor_storage::project_local;
use agentor_workspace::{SnapshotPath, WorkspaceRoot};
use agentor_workspace_change::snapshot_preview::{FrozenSnapshot, SnapshotBaseline};

use crate::{
    team::{Team, WorkItemId, WorkRequirement},
    work_item::IsolatedWorkItemRun,
};

mod changes;
mod integration;
mod lifecycle;
mod plain_checkout;
mod recovery;
pub use lifecycle::WorkerCheckoutStatus;
pub(super) use lifecycle::may_collect;
use plain_checkout::PlainCheckout;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub struct WorkerLaunch<'a> {
    pub id: &'a AgentInstanceId,
    pub selection: &'a WorkerSelection,
    pub home: Option<&'a Path>,
}

#[doc(hidden)]
pub struct CodingWork {
    team: Arc<Team>,
    // Held until the managed session is closed, including pending user input.
    checkout_lease: Arc<CheckoutLease>,
    item: WorkItemId,
    root: WorkspaceRoot,
    checkout: PathBuf,
    baseline: Arc<SnapshotBaseline>,
    dispatch: ExternalActions,
    ready: bool,
    omitted: usize,
    cancelled: bool,
    publication: Option<Option<String>>,
}

impl CodingWork {
    pub fn prepare(
        team: Arc<Team>,
        workspace: &Workspace,
        policy: PermissionPolicy,
        item: WorkItemId,
        paths: Vec<String>,
        dispatch: &ExternalActions,
        worker: WorkerLaunch<'_>,
    ) -> Result<Self> {
        let WorkerLaunch {
            id,
            selection,
            home,
        } = worker;
        authorize(policy)?;
        // Fail before creating a persistent checkout. assign_implementation still
        // checks readiness atomically after startup in case the board changed.
        let work = team.work_item(&item).map_err(|error| match error {
            crate::team::TeamError::UnknownWorkItem(_) => format!(
                "{error}; use team_board or create an implementation item with team_add first"
            ),
            _ => error.to_string(),
        })?;
        if work.requirement != WorkRequirement::Implementation {
            return Err(format!("agent_start item {:?} is not implementation; omit item for research and instruct the worker to use team_claim and team_submit", item.0).into());
        }
        if work.goal != team.current_goal()? {
            return Err(format!("item {:?} belongs to a different goal revision; use team_add for the current revision", item.0).into());
        }
        if work.status != crate::team::WorkStatus::Open {
            return Err(format!("agent_start requires an open implementation item; {:?} is {:?}. Check team_board; use team_rework only for stopped unpublished assignments, team_add for follow-up work", item.0, work.status).into());
        }
        for dependency in &work.spec.dependencies {
            if !matches!(
                team.work_item(dependency)?.status,
                crate::team::WorkStatus::Completed(_)
            ) {
                return Err(format!("work item {:?} is blocked by {:?}; complete the dependency first and check team_board", item.0, dependency.0).into());
            }
        }
        let root = WorkspaceRoot::new(workspace.root())?;
        if !dispatch.project_owner(&root)? {
            return Err("coding delegation requires a conversation saved for this project".into());
        }
        let lease = checkout_lease(&root, dispatch, id)?;
        let ownership = record_path(&root, dispatch, id, "checkout")?;
        match ownership.symlink_metadata() {
            Ok(_) => return Err("worker id already owns a checkout; choose a new id".into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        let repository = Repository::discover(root.as_path())?;
        if let Some(repo) = &repository
            && WorkspaceRoot::new(repo.root())? != root
        {
            return Err("coding delegation needs the Git worktree root as its workspace".into());
        }
        let mut selected = changes::select(workspace, repository.as_ref(), paths)?;
        let session = super::worker_session_id(id)?;
        let mut saved = SavedBaseline {
            selected: Vec::new(),
            empty_initial: false,
            omitted: usize::MAX,
            item: item.clone(),
            goal: dispatch.goal_reference(),
            session: session.as_str().to_owned(),
            initial: FrozenSnapshot::default(),
            selection: Some(selection.clone()),
        };
        let storage = lifecycle::storage(&root, home)?;
        let (owned, initial) = match &repository {
            Some(repository) => prepare_git_checkout(
                &root,
                workspace,
                repository,
                &mut selected,
                serde_json::to_vec(&saved)?.len(),
                &storage,
            )?,
            None => (
                PlainCheckout::prepare(&root, &selected.files, &selected.directories, &storage)?,
                selected.files.clone(),
            ),
        };
        save_record(&ownership, &owned)?;
        let checkout = owned.checkout;
        let baseline = SnapshotBaseline::managed(&checkout, &initial)
            .map_err(|error| format!("worktree retained at {}: {error}", checkout.display()))?;
        saved.selected = selected
            .files
            .iter()
            .map(|p| p.as_str().to_owned())
            .collect();
        saved.empty_initial = initial.is_empty();
        saved.omitted = selected.omitted;
        saved.initial = baseline.saved_initial();
        saved
            .initial
            .save_versions(&mut project_local::open_versions(&root)?)?;
        save_record(&record_path(&root, dispatch, id, "baseline")?, &saved)?;
        Ok(Self {
            team,
            checkout_lease: Arc::new(lease),
            item,
            root,
            checkout,
            baseline: Arc::new(baseline),
            dispatch: dispatch.clone(),
            ready: false,
            omitted: selected.omitted,
            cancelled: false,
            publication: None,
        })
    }

    pub fn restore(
        workspace: &Workspace,
        policy: PermissionPolicy,
        scope: &ExternalActions,
        id: &AgentInstanceId,
        team: &Arc<Team>,
    ) -> Result<(
        Self,
        agentor_storage::SessionId,
        agentor_protocol::Question,
        Option<WorkerSelection>,
    )> {
        let question = scope
            .worker_question(&id.0)?
            .ok_or("worker has no unanswered saved question")?;
        let attempt = scope.unanswered_worker(&id.0, question.id)?;
        let (work, session, selection) =
            Self::reopen(workspace, policy, scope, id, team, &attempt)?;
        Ok((work, session, question, selection))
    }

    pub(super) fn reopen(
        workspace: &Workspace,
        policy: PermissionPolicy,
        scope: &ExternalActions,
        id: &AgentInstanceId,
        team: &Arc<Team>,
        attempt: &crate::effects::ExternalAction,
    ) -> Result<(Self, agentor_storage::SessionId, Option<WorkerSelection>)> {
        authorize(policy)?;
        let root = WorkspaceRoot::new(workspace.root())?;
        let baseline_path = record_path(&root, scope, id, "baseline")?;
        let lease = checkout_lease(&root, scope, id)?;
        let mut saved: SavedBaseline = load_record(&baseline_path)?;
        let assigned = team.work_item(&saved.item)?;
        let goal = scope.owner_goal()?;
        if assigned.status != crate::team::WorkStatus::Assigned(id.clone())
            || assigned.goal.map(|goal| (goal.id, goal.revision))
                != saved.goal.map(|(id, revision)| (id.0, revision.0))
            || goal.as_ref().map(|goal| (goal.id, goal.revision)) != saved.goal
            || goal.is_some_and(|goal| goal.status != agentor_core::GoalStatus::Active)
        {
            return Err("worker assignment or goal changed".into());
        }
        let mut dispatch = scope.clone();
        if let Some((goal, revision)) = saved.goal {
            dispatch.set_goal(goal, revision);
        }
        let _publication = IsolatedWorkItemRun::lock_unpublished(&root, &dispatch, &saved.item)?;
        let owned: OwnedCheckout = load_record(&record_path(&root, scope, id, "checkout")?)?;
        let checkout = owned.checkout;
        let checkout_root = WorkspaceRoot::new(&checkout)?;
        if checkout_root.as_path() != checkout {
            return Err("worker checkout path changed".into());
        }
        match (owned.git, owned.plain) {
            (Some(git), None) => {
                let repository =
                    Repository::discover(root.as_path())?.ok_or("missing source repository")?;
                repository.check_detached_worktree(&git.commit.parse()?, &checkout)?;
                let worker = Repository::discover(&checkout)?.ok_or("missing worker repository")?;
                if worker.git_dir() != git.git_dir {
                    return Err("worker Git directory changed".into());
                }
            }
            (None, Some(plain)) => plain.check_root(&checkout)?,
            _ => return Err("no verified checkout identity".into()),
        }
        let session = agentor_storage::SessionId::new(saved.session)?;
        if session != super::worker_session_id(id)?
            || attempt.executor.as_deref() != Some(id.0.as_str())
            || attempt.goal != saved.goal
        {
            return Err("worker attempt belongs to another assignment or goal revision".into());
        }
        saved
            .initial
            .load_versions(&project_local::open_versions(&root)?)?;
        let baseline =
            SnapshotBaseline::restore(checkout_root, saved.initial, saved.empty_initial)?;
        Ok((
            Self {
                team: team.clone(),
                checkout_lease: Arc::new(lease),
                item: saved.item,
                root,
                checkout,
                baseline: Arc::new(baseline),
                dispatch,
                ready: false,
                omitted: saved.omitted,
                cancelled: false,
                publication: None,
            },
            session,
            saved.selection,
        ))
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedBaseline {
    selected: Vec<String>,
    empty_initial: bool,
    omitted: usize,
    item: WorkItemId,
    goal: Option<(agentor_core::GoalId, agentor_core::GoalRevision)>,
    session: String,
    initial: FrozenSnapshot,
    selection: Option<WorkerSelection>,
}

fn prepare_git_checkout(
    root: &WorkspaceRoot,
    workspace: &Workspace,
    repository: &Repository,
    selected: &mut changes::Selection,
    record_overhead: usize,
    storage: &Path,
) -> Result<(OwnedCheckout, Vec<SnapshotPath>)> {
    let commit: CommitOid = repository
        .worktrees()?
        .into_iter()
        .find(|tree| WorkspaceRoot::new(&tree.path).is_ok_and(|candidate| candidate == *root))
        .and_then(|tree| match tree.head {
            WorktreeHead::Branch { commit, .. } | WorktreeHead::Detached { commit } => commit,
            WorktreeHead::Bare => None,
        })
        .ok_or("coding delegation requires a Git commit")?
        .parse()?;
    let startup = changes::startup(root, workspace, repository, selected, record_overhead)?;
    let parent = tempfile::Builder::new()
        .prefix(lifecycle::GIT_PREFIX)
        .tempdir_in(storage)?;
    let destination = parent.path().join("checkout");
    let seeded = changes::seed(repository, &commit, &destination, &startup);
    // Only remove an empty wrapper on failure; Git or startup transfer may have
    // left a recoverable checkout. TempDir must not recursively remove it.
    let parent = parent.keep();
    let checkout = seeded.map_err(|error| {
        if std::fs::remove_dir(parent).is_ok() {
            error
        } else {
            format!("checkout retained at {}: {error}", destination.display()).into()
        }
    })?;
    let checkout = repository.check_detached_worktree(&commit, &checkout)?;
    let target = Workspace::new(&checkout)?;
    for path in &selected.directories {
        target.ensure_snapshot_directory(path)?;
    }
    let git_dir = Repository::discover(&checkout)?
        .ok_or("missing worker repository")?
        .git_dir()
        .to_owned();
    Ok((
        OwnedCheckout {
            checkout,
            git: Some(GitCheckout {
                git_dir,
                commit: commit.as_str().into(),
            }),
            plain: None,
            storage: storage.to_owned(),
        },
        startup
            .entries()
            .iter()
            .map(|entry| entry.path.clone())
            .collect(),
    ))
}

impl CodingWork {
    pub(super) fn freeze_result(&self, id: &AgentInstanceId) -> FreezeResult {
        FreezeResult {
            _lease: self.checkout_lease.clone(),
            team: self.team.clone(),
            root: self.root.clone(),
            dispatch: self.dispatch.clone(),
            item: self.item.clone(),
            checkout: self.checkout.clone(),
            baseline: self.baseline.clone(),
            id: id.clone(),
        }
    }

    pub fn checkout(&self) -> &Path {
        &self.checkout
    }
    pub(super) fn item(&self) -> &WorkItemId {
        &self.item
    }
    pub(super) fn cancel(&mut self) {
        self.cancelled = true;
    }
    pub(super) fn observe(&mut self, ready: bool) {
        self.ready = ready;
    }

    pub(super) fn details(&self) -> Value {
        json!({"item":self.item.0,"checkout":self.checkout,"ready":self.ready && !self.cancelled,"published":self.publication.is_some(),"change_set":self.publication.as_ref().and_then(Option::as_ref),"omitted_untracked":self.omitted})
    }
}

fn authorize(policy: PermissionPolicy) -> Result<()> {
    match policy.workspace_trust() {
        WorkspaceTrust::Untrusted => {
            return Err("coding delegation blocked: workspace explicitly marked untrusted".into());
        }
        WorkspaceTrust::Undecided if policy.mode() == PermissionMode::ReadOnly => {
            return Err("coding delegation requires trust and write access. Ask the user to review /trust session and /mode read-write before retrying. Read-only research remains available.".into());
        }
        WorkspaceTrust::Undecided => {
            return Err("coding delegation requires workspace trust. Ask the user to review /trust and confirm /trust session before retrying. Read-only research remains available.".into());
        }
        WorkspaceTrust::Trusted => {}
    }
    if policy.mode() == PermissionMode::ReadOnly {
        return Err("coding delegation requires write access. Ask the user to review /mode read-write before retrying, or use read-only research.".into());
    }
    Ok(())
}

pub fn worker_diff(
    id: &AgentInstanceId,
    workspace: &Workspace,
    policy: PermissionPolicy,
    scope: &ExternalActions,
    path: &str,
    offset: usize,
) -> Result<Value> {
    authorize(policy)?;
    let root = WorkspaceRoot::new(workspace.root())?;
    let review = recovery::Review::read(&root, scope, id)?;
    let mut page = review.work.snapshot.review_page(workspace, path, offset)?;
    page["attempt"] = json!(review.work.attempt);
    page["source"] = json!(review.source);
    page["partial"] = json!(review.partial());
    Ok(page)
}

impl Coordination {
    pub(crate) fn worker_work(&self, id: &AgentInstanceId) -> Option<Value> {
        self.agents()
            .ok()?
            .get(id)?
            .coding
            .as_ref()
            .map(CodingWork::details)
    }

    pub(crate) fn rework(
        &self,
        item: &WorkItemId,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        scope: &ExternalActions,
    ) -> Result<Value> {
        authorize(policy)?;
        let agents = self.agents()?;
        if let Some(agent) = agents.get(id) {
            use futures_util::FutureExt;
            if agent.coding.as_ref().is_none_or(|work| work.item() != item)
                || agent
                    .turn
                    .as_ref()
                    .is_some_and(|turn| turn.done.clone().now_or_never().is_none())
                || matches!(
                    agent.handle.phase(),
                    agentor_protocol::SessionPhase::Running
                        | agentor_protocol::SessionPhase::WaitingForAnswer(_)
                        | agentor_protocol::SessionPhase::AnswerRecorded(_)
                )
            {
                return Err("stop the assigned worker before returning the item; use agent_status, then agent_wait or agent_cancel".into());
            }
        }
        let root = WorkspaceRoot::new(workspace.root())?;
        let _lease = if agents.contains_key(id) {
            None
        } else {
            Some(checkout_lease(&root, scope, id)?)
        };
        let _publication = IsolatedWorkItemRun::lock_unpublished(&root, scope, item)
            .map_err(|error| format!("{error}; team_rework requires unpublished work. Check agent_status and session_actions; for a completed publication review integration with agent_accept"))?;
        let team = self.team().shared_team()?;
        let reference = team.work_item(item)?.goal.map(|goal| {
            (
                agentor_core::GoalId(goal.id),
                agentor_core::GoalRevision(goal.revision),
            )
        });
        let unresolved = scope.unresolved_workers(id.0.as_str(), reference)?;
        if let Some(action) = unresolved
            .iter()
            .find(|action| action.status != ExternalActionStatus::NeedsInput)
        {
            return Err(format!("attempt #{}: {}", action.id, action.reconciliation_hint()).into());
        }
        // The checkout and publication leases exclude a competing worker or transfer.
        // Only an explicit return of this exact assignment may abandon its questions.
        team.unassign_expected(team.coordinator(), item, id)?;
        for action in &unresolved {
            scope.reconcile_worker_question(action)?;
        }
        Ok(json!({"status":"ready", "item":item.0}))
    }

    pub(crate) fn cleanup_worker(
        &self,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        scope: &ExternalActions,
        confirmed: &Path,
    ) -> Result<Value> {
        authorize(policy)?;
        let agents = self.agents()?;
        if agents.contains_key(id) {
            return Err("close the worker session before cleanup".into());
        }
        let root = WorkspaceRoot::new(workspace.root())?;
        let _lease = checkout_lease(&root, scope, id)?;
        let work: OwnedCheckout = load_record(&record_path(&root, scope, id, "checkout")?)?;
        if work.checkout != confirmed {
            return Err("approved checkout changed".into());
        }
        work.clean(&root, true)?;
        Ok(json!({"status":"removed", "checkout":work.checkout}))
    }

    pub(crate) fn cleanup_target(
        &self,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        scope: &ExternalActions,
    ) -> Result<PathBuf> {
        authorize(policy)?;
        if self.agents()?.contains_key(id) {
            return Err("close the worker session before cleanup".into());
        }
        let root = WorkspaceRoot::new(workspace.root())?;
        let work: OwnedCheckout = load_record(&record_path(&root, scope, id, "checkout")?)?;
        if work.git.is_some() == work.plain.is_some() {
            return Err("checkout has no verified cleanup baseline".into());
        }
        Ok(work.checkout)
    }

    pub(crate) fn saved_worker(
        &self,
        id: &AgentInstanceId,
        workspace: &Workspace,
        scope: &ExternalActions,
        policy: PermissionPolicy,
    ) -> Option<Value> {
        authorize(policy).ok()?;
        self.reconcile_workers(scope, policy);
        let root = WorkspaceRoot::new(workspace.root()).ok()?;
        let checkout_status = self.checkout_status(&root, scope, id);
        let review = match recovery::Review::read(&root, scope, id) {
            Ok(review) => review,
            Err(error) => {
                let owned: OwnedCheckout =
                    load_record(&record_path(&root, scope, id, "checkout").ok()?).ok()?;
                return Some(
                    json!({"checkout":owned.checkout, "checkout_status":checkout_status, "ready":false, "review":"unavailable", "reason":error.to_string()}),
                );
            }
        };
        let work = &review.work;
        let actions = scope.actions().ok()?;
        let action = actions.iter().rev().find(|action| {
            action.executor.as_deref() == Some(&id.0)
                && action
                    .publication
                    .as_ref()
                    .is_some_and(|p| p.work_item == work.item.0)
        });
        let change_set = action
            .filter(|a| a.status == ExternalActionStatus::Completed)
            .and_then(|a| a.publication.as_ref())
            .map(|p| p.change_set.as_str());
        let mut details = work.details(change_set);
        details["checkout_status"] = json!(checkout_status);
        details["source"] = json!(review.source);
        details["partial"] = json!(review.partial());
        details["execution"] = json!(review.execution);
        details["ready"] = json!(false);
        details["review"] = json!("unassigned");
        if let Ok(team) = self.team().shared_team()
            && let Ok(item) = team.work_item(&work.item)
        {
            let accepted = item.status == crate::team::WorkStatus::Completed(id.clone());
            let submitted = item.status == crate::team::WorkStatus::Submitted(id.clone());
            let assigned = item.status == crate::team::WorkStatus::Assigned(id.clone());
            details["ready"] = json!(submitted && !review.partial() && action.is_none());
            details["review"] = json!(if accepted {
                "accepted"
            } else if submitted && !review.partial() {
                "submitted"
            } else if assigned && review.partial() {
                "partial"
            } else if assigned || submitted {
                "reconciliation_required"
            } else {
                "returned"
            });
            details["accepted"] = json!(accepted);
            details["manual_integration"] =
                json!(accepted && item.artifacts.iter().any(|s| s.starts_with("manual:")));
        }
        details["publication_status"] = json!(action.map(|a| &a.status));
        if let Some(action) = action.filter(|a| {
            matches!(
                a.status,
                ExternalActionStatus::OutcomeUnknown | ExternalActionStatus::Failed
            )
        }) && let Some(publication) = &action.publication
        {
            let mut unknown_paths = Vec::new();
            let result = agentor_storage::ChangeSetId::new(&publication.change_set)
                .map_err(|error| Box::new(error) as Box<dyn Error>)
                .and_then(|id| {
                    if authorize(policy).is_ok() {
                        unknown_paths =
                            crate::work_item::recover_publication(&root, &id)?.unknown_paths;
                    }
                    project_local::recorded_publication(&root, &id)
                });
            details["publication_history"] = match result {
                Ok(entries) if entries.is_empty() => {
                    json!({"status":"not_recorded", "retry_safe":false})
                }
                Ok(entries) => json!({"status":"recorded", "change_set":publication.change_set,
                    "paths":entries.iter().filter_map(|entry| entry.change.after().or_else(|| entry.change.before())).map(|revision| revision.path.as_str()).collect::<Vec<_>>(), "retry_safe":false}),
                Err(error) => {
                    json!({"status":"unavailable", "reason":error.to_string(), "retry_safe":false})
                }
            };
            if !unknown_paths.is_empty() {
                details["publication_history"]["unknown_paths"] = json!(
                    unknown_paths
                        .iter()
                        .map(SnapshotPath::as_str)
                        .collect::<Vec<_>>()
                );
            }
        }
        Some(details)
    }

    pub(crate) fn prepare_worker_publication(
        &self,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        scope: &ExternalActions,
        additional: Vec<String>,
        resolutions: Vec<agentor_tools::builtin::delegation::Resolution>,
    ) -> Result<agentor_workspace_change::snapshot_preview::PreparedSnapshotTransfer> {
        authorize(policy)?;
        let root = WorkspaceRoot::new(workspace.root())?;
        let work = SavedWork::load(&root, scope, id)?;
        let _publication = IsolatedWorkItemRun::lock_unpublished(&root, scope, &work.item)?;
        work.ensure_submitted(self.team().shared_team()?.as_ref(), id)?;
        work.check_scope(additional)?;
        if work.snapshot.paths().next().is_none() {
            return Err("no changes to publish; use team_rework and assign a fresh worker".into());
        }
        let plan = work.snapshot.prepare(workspace, resolutions)?;
        if plan.paths().len() == 0 {
            return Err("all changes already present; check integration and use agent_accept for reviewed manual integration".into());
        }
        Ok(plan)
    }

    pub(crate) fn publish_worker(
        &self,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        cancellation: &CancellationToken,
        scope: &ExternalActions,
        transfer: agentor_workspace_change::snapshot_preview::PreparedSnapshotTransfer,
    ) -> Result<Value> {
        authorize(policy)?;
        let mut agents = self.agents()?;
        let live = agents.get_mut(id).and_then(|agent| agent.coding.as_mut());
        if live
            .as_ref()
            .is_some_and(|work| !work.ready || work.cancelled)
        {
            return Err("worker has no publishable normal completion; wait for it first".into());
        }
        let root = WorkspaceRoot::new(workspace.root())?;
        let work = SavedWork::load(&root, scope, id)?;
        let plan = IsolatedWorkItemRun::from_managed(
            root,
            scope,
            &work.item,
            id,
            work.checkout.clone(),
            transfer,
        )?;
        let result = match plan.publish_to(workspace, policy, cancellation) {
            Ok(result) => result,
            Err(crate::work_item::WorkItemRunError::Publication(error))
                if !error.confirmed().is_empty() || error.unknown_path().is_some() =>
            {
                return Ok(json!({
                    "error": error.to_string(),
                    "status": "partial_publication",
                    "retry_safe": false,
                    "checkout": work.checkout,
                    "confirmed_paths": error.confirmed().iter().map(SnapshotPath::as_path).collect::<Vec<_>>(),
                    "unknown_paths": error.unknown_path().into_iter().map(SnapshotPath::as_str).collect::<Vec<_>>(),
                    "recorded_change_set": error.recorded_change_set().map(|id| id.as_str()),
                    "publication_stop": error.publication_stop().map(ToString::to_string),
                }));
            }
            Err(error) => return Err(error.into()),
        };
        let change_set = result.recorded_change_set.map(|id| id.as_str().to_owned());
        if let Some(live) = live {
            live.publication = Some(change_set.clone());
        }
        Ok(
            json!({"work":work.details(change_set.as_deref()),"paths":result.confirmed.iter().map(SnapshotPath::as_path).collect::<Vec<_>>() }),
        )
    }

    pub(crate) fn accept_worker(
        &self,
        id: &AgentInstanceId,
        policy: PermissionPolicy,
        scope: &ExternalActions,
        workspace: &Workspace,
        reviewed_revision: Option<&str>,
        additional: Vec<String>,
    ) -> Result<Value> {
        authorize(policy)?;
        let root = WorkspaceRoot::new(workspace.root())?;
        let work = SavedWork::load_for_review(&root, scope, id)?;
        let goal = scope.owner_goal()?;
        let revised = work
            .goal
            .zip(scope.goal_reference())
            .filter(|(a, b)| a != b);
        if goal.as_ref().map(|goal| (goal.id, goal.revision)) != scope.goal_reference()
            || goal.is_some_and(|goal| goal.status != agentor_core::GoalStatus::Active)
        {
            return Err("coordinator goal changed".into());
        }
        let actions = scope.actions()?;
        let mut publications = actions.iter().filter(|action| {
            action
                .publication
                .as_ref()
                .is_some_and(|p| p.work_item == work.item.0)
        });
        let publication = publications.next();
        // The publication must belong to the worker and follow its recorded turn.
        let turn_seq = actions.iter().find(|a| a.id == work.attempt).map(|a| a.seq);
        if publications.next().is_some()
            || publication.is_some_and(|action| {
                action.executor.as_deref() != Some(&id.0)
                    || action.goal != work.goal
                    || turn_seq.is_none_or(|seq| action.seq <= seq)
                    || action.status != ExternalActionStatus::Completed
            })
        {
            return Err(
                "ambiguous or incomplete publication; reconcile history without replaying it"
                    .into(),
            );
        }
        let change_set = publication
            .and_then(|p| p.publication.as_ref())
            .map(|p| p.change_set.as_str());
        if revised.is_some() && change_set.is_none() {
            return Err("only published work can be reviewed after a goal revision".into());
        }
        let _manual_lock = if change_set.is_none() {
            work.check_scope(additional)?;
            Some(IsolatedWorkItemRun::lock_unpublished(
                &root, scope, &work.item,
            )?)
        } else {
            None
        };
        let current = integration::revision(&root, &work)?;
        let review = work.snapshot.review_paths(workspace)?;
        let team = self.team().shared_team()?;
        if let Some(change_set) = change_set {
            integration::validate_publication(&root, change_set)?;
        } else {
            if !review.is_empty() || work.snapshot.prepare(workspace, vec![])?.paths().len() != 0 {
                return Err("manual integration must already contain all changes; use agent_diff and agent_publish or team_rework".into());
            }
            if reviewed_revision != Some(current.as_str()) {
                return Err(format!("No publication. Inspect all manually integrated changes using agent_diff and confirm reviewed_revision={current}").into());
            }
        }
        if let Some(((goal_id, old), (_, new))) = revised {
            let token =
                blake3::hash(format!("{}:{}:{current}", goal_id.0, new.0).as_bytes()).to_hex();
            if reviewed_revision != Some(token.as_str()) {
                let paths: Vec<_> = work.snapshot.paths().collect();
                return Err(format!("Goal {} changed from revision {} to {}. Inspect {paths:?} against the new requirements, then confirm reviewed_revision={token}. Do not republish.",goal_id.0,old.0,new.0).into());
            }
        }
        if revised.is_none() && !review.is_empty() && reviewed_revision != Some(current.as_str()) {
            agentor_diagnostics::info!(event = "integration_review_required", files = review.len());
            return Err(format!("Published lines changed during integration in {review:?}. Inspect the merged files and confirm the worker result is preserved with reviewed_revision={current}. Never reapply the old snapshot.").into());
        }
        if integration::revision(&root, &work)? != current {
            return Err("integration changed during review; recheck".into());
        }
        work.ensure_submitted(&team, id)?;
        let evidence = change_set.map_or_else(
            || format!("manual:{}:{current}", work.attempt),
            str::to_owned,
        );
        if let Some(((goal, old), (_, new))) = revised {
            let at = |revision| agentor_agents::WorkGoal {
                id: goal.0,
                revision,
            };
            team.accept_rechecked_publication(
                team.coordinator(),
                &work.item,
                id,
                evidence,
                (at(old.0), at(new.0)),
            )?;
        } else {
            team.accept_publication(team.coordinator(), &work.item, id, evidence)?;
        }
        let mut details = work.details(change_set);
        details["accepted"] = json!(true);
        details["ready"] = json!(false);
        details["review"] = json!("accepted");
        details["manual_integration"] = json!(change_set.is_none());
        Ok(details)
    }
}

const MAX_SAVED_BYTES: u64 =
    agentor_workspace_change::snapshot_preview::MANAGED_RECORD_BYTES as u64;

pub(super) struct FreezeResult {
    // The runtime may close while the observer is still persisting the result.
    _lease: Arc<CheckoutLease>,
    team: Arc<Team>,
    root: WorkspaceRoot,
    dispatch: ExternalActions,
    item: WorkItemId,
    checkout: PathBuf,
    baseline: Arc<SnapshotBaseline>,
    id: AgentInstanceId,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedWork {
    additional: Vec<String>,
    version: u8,
    attempt: AttemptId,
    item: WorkItemId,
    checkout: PathBuf,
    goal: Option<(agentor_core::GoalId, agentor_core::GoalRevision)>,
    snapshot: FrozenSnapshot,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct OwnedCheckout {
    checkout: PathBuf,
    git: Option<GitCheckout>,
    plain: Option<PlainCheckout>,
    /// The directory Agentor created the checkout in.
    storage: PathBuf,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct GitCheckout {
    git_dir: PathBuf,
    commit: String,
}

impl FreezeResult {
    pub(super) fn submit(self) -> Result<()> {
        self.team.submit_implementation(&self.id, &self.item)?;
        Ok(())
    }

    pub(super) fn save(&self, attempt: &AttemptId, ready: bool) -> Result<()> {
        let kind = if ready {
            "result".to_owned()
        } else {
            format!("checkpoint-{attempt}")
        };
        let path = record_path(&self.root, &self.dispatch, &self.id, &kind)?;
        let saved: SavedBaseline = load_record(&record_path(
            &self.root,
            &self.dispatch,
            &self.id,
            "baseline",
        )?)?;
        let owned: OwnedCheckout = load_record(&record_path(
            &self.root,
            &self.dispatch,
            &self.id,
            "checkout",
        )?)?;
        if owned.checkout != self.checkout
            || saved.item != self.item
            || saved.goal != self.dispatch.goal_reference()
        {
            return Err("worker checkout or assignment changed".into());
        }
        let mut snapshot = changes::freeze(&self.root, &owned, &self.baseline)?;
        snapshot.save_versions(&mut project_local::open_versions(&self.root)?)?;
        let additional = saved.additional(&snapshot);
        agentor_diagnostics::info!(
            event = "worker_change_scope",
            changed = snapshot.paths().count(),
            additional = additional.len()
        );
        let data = SavedWork {
            version: 1,
            attempt: attempt.clone(),
            item: self.item.clone(),
            checkout: self.checkout.clone(),
            goal: self.dispatch.goal_reference(),
            snapshot,
            additional,
        };
        save_record(&path, &data)
    }
}

fn save_record(path: &Path, data: &impl serde::Serialize) -> Result<()> {
    use std::io::Write;
    let parent = path.parent().ok_or("missing project data directory")?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut temp, data)?;
    if temp.as_file().metadata()?.len() > MAX_SAVED_BYTES {
        return Err("worker record exceeds recovery size limit".into());
    }
    temp.flush()?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(path)?;
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(())
}

impl SavedWork {
    fn check_scope(&self, mut additional: Vec<String>) -> Result<()> {
        additional.sort();
        let mut expected = self.additional.clone();
        expected.sort();
        if additional != expected {
            agentor_diagnostics::info!(event = "publication_scope_review", count = expected.len());
            return Err(format!(
                "Review worker scope. Retry with additional_paths={} or use team_rework",
                serde_json::to_string(&expected)?
            )
            .into());
        }
        Ok(())
    }
    // A crash or upgrade may leave the completed tape record ahead of the
    // board. Only a result verified by load() can finish this transition.
    fn ensure_submitted(&self, team: &Team, id: &AgentInstanceId) -> Result<()> {
        use crate::team::WorkStatus;
        match team.work_item(&self.item)?.status {
            WorkStatus::Assigned(owner) if owner == *id => {
                team.submit_implementation(id, &self.item)?
            }
            WorkStatus::Submitted(owner) if owner == *id => (),
            WorkStatus::Completed(_) => return Err("item already accepted; use team_add for follow-up work".into()),
            _ => return Err("worker no longer owns this submission; check team_board for the current assignment".into()),
        }
        Ok(())
    }

    fn load(root: &WorkspaceRoot, scope: &ExternalActions, id: &AgentInstanceId) -> Result<Self> {
        let work = Self::load_for_review(root, scope, id)?;
        if work.goal != scope.goal_reference() {
            return Err("goal revision changed; review the existing publication with agent_accept instead of republishing".into());
        }
        Ok(work)
    }

    fn load_for_review(
        root: &WorkspaceRoot,
        scope: &ExternalActions,
        id: &AgentInstanceId,
    ) -> Result<Self> {
        let path = record_path(root, scope, id, "result")?;
        let mut result: Self = load_record(&path)?;
        if result.version != 1 {
            return Err(format!("unsupported coding result format {}", result.version).into());
        }
        let current = scope.goal_reference();
        if result.goal != current {
            if !matches!((result.goal,current), (Some((a,old)),Some((b,new))) if a==b && old.0 < new.0)
            {
                return Err(format!("saved coding result belongs to a different goal: saved={:?}, current={current:?}; create a new work item", result.goal).into());
            }
            let actions = scope.actions()?;
            let turn_seq = actions
                .iter()
                .find(|a| a.id == result.attempt)
                .map(|a| a.seq);
            if !actions.iter().any(|a| {
                a.goal == result.goal
                    && turn_seq.is_none_or(|seq| a.seq > seq)
                    && a.executor.as_deref() == Some(id.0.as_str())
                    && a.publication
                        .as_ref()
                        .is_some_and(|p| p.work_item == result.item.0)
                    && a.status == ExternalActionStatus::Completed
            }) {
                return Err(format!("goal revision changed: saved={:?}, current={current:?}; only completed publications can be reviewed. Create a new work item",result.goal).into());
            }
        }
        let owned: OwnedCheckout = load_record(&record_path(root, scope, id, "checkout")?)?;
        let baseline: SavedBaseline = load_record(&record_path(root, scope, id, "baseline")?)?;
        if owned.checkout != result.checkout
            || baseline.item != result.item
            || baseline.goal != result.goal
            || baseline.session != super::worker_session_id(id)?.as_str()
        {
            return Err("saved result does not match the worker checkout and assignment".into());
        }
        if scope.latest_agent(&id.0)?.is_none_or(|action| {
            action.id != result.attempt
                || action.goal != result.goal
                || action.status != ExternalActionStatus::Completed
        }) || !scope.unresolved_workers(&id.0, result.goal)?.is_empty()
        {
            return Err("coding completion was not recorded on the owner tape".into());
        }
        result
            .snapshot
            .load_versions(&project_local::open_versions(root)?)?;
        Ok(result)
    }

    fn details(&self, change_set: Option<&str>) -> Value {
        json!({
            "item": self.item.0, "attempt": self.attempt, "checkout": self.checkout,
            "ready": change_set.is_none(), "review": "submitted", "accepted": false,
            "partial": false, "published": change_set.is_some(), "change_set": change_set,
            "changed_paths": self.snapshot.paths().collect::<Vec<_>>(),
            "additional_paths": self.additional,
        })
    }
}

fn load_record<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let metadata = path.symlink_metadata().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            std::io::Error::other("worker has no publishable normal completion; check agent_status and team_board. Wait for running implementation with agent_wait; research requires team_submit and team_accept, not publication")
        } else {
            error
        }
    })?;
    if !metadata.is_file() || metadata.len() > MAX_SAVED_BYTES {
        return Err("invalid saved coding result".into());
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_SAVED_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_SAVED_BYTES {
        return Err("saved coding result exceeds size limit".into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

struct CheckoutLease(File);

impl Drop for CheckoutLease {
    fn drop(&mut self) {
        // On Unix a subprocess can briefly inherit the open file description
        // between fork and exec. Release the lock explicitly on close.
        if let Err(error) = self.0.unlock() {
            agentor_diagnostics::warn!(event = "worker_unlock_failed", %error);
        }
    }
}

fn checkout_lease(
    root: &WorkspaceRoot,
    scope: &ExternalActions,
    id: &AgentInstanceId,
) -> Result<CheckoutLease> {
    let path = record_path(root, scope, id, "lease")?.with_extension("lock");
    match path.symlink_metadata() {
        Ok(metadata) if !metadata.is_file() => return Err("invalid checkout lease file".into()),
        Ok(_) => (),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.try_lock()
        .map_err(|error| format!("cannot acquire checkout lease: {error}"))?;
    Ok(CheckoutLease(file))
}

/// A coding record of one worker of one owner conversation, under the
/// project-local directory: `<root>/.agentor/local/coding-<kind>-<hash>.json`.
/// Only a conversation bound to this project owns records here; the key is the
/// owner conversation and the worker instance, so a new conversation starts
/// clean.
fn record_path(
    root: &WorkspaceRoot,
    scope: &ExternalActions,
    id: &AgentInstanceId,
    kind: &str,
) -> Result<PathBuf> {
    if !scope.project_owner(root)? {
        return Err("coding records require a conversation saved for this project".into());
    }
    let parent = project_local::prepare_local_directory(root)?;
    let key = serde_json::to_vec(&(scope.tape().conversation_id(), &id.0))?;
    Ok(parent.join(format!("coding-{kind}-{}.json", blake3::hash(&key))))
}
