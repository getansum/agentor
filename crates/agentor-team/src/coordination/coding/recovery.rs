//! Inspection never creates a publishable result. Only the observer can freeze
//! one, before recording the matching normal completion on the owner's tape.
use agentor_protocol::ExternalActionStatus;

use super::{
    AgentInstanceId, Coordination, ExternalActions, FrozenSnapshot, IsolatedWorkItemRun,
    OwnedCheckout, PermissionPolicy, Result, SavedBaseline, SavedWork, SnapshotBaseline,
    WorkRequirement, WorkspaceRoot, authorize, changes, checkout_lease, load_record, record_path,
};
use agentor_storage::project_local;

use crate::team::WorkStatus;

impl SavedBaseline {
    pub(super) fn additional(&self, snapshot: &FrozenSnapshot) -> Vec<String> {
        let selected =
            std::collections::BTreeSet::from_iter(self.selected.iter().map(String::as_str));
        snapshot
            .paths()
            .filter(|path| !selected.contains(path))
            .map(str::to_owned)
            .collect()
    }
}

#[derive(Clone, Copy, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Source {
    Result,
    Checkpoint,
    /// A point-in-time preview. Files may change between pages, even if the
    /// owner tape still says OutcomeUnknown. Never infer liveness from that state.
    Checkout,
}

pub(super) struct Review {
    pub work: SavedWork,
    pub source: Source,
    pub execution: ExternalActionStatus,
}

impl Review {
    pub(super) fn partial(&self) -> bool {
        self.source != Source::Result
    }

    pub(super) fn read(
        root: &WorkspaceRoot,
        scope: &ExternalActions,
        id: &AgentInstanceId,
    ) -> Result<Self> {
        let attempt = scope
            .latest_agent(&id.0)?
            .ok_or("no recorded worker attempt")?;
        if attempt.goal != scope.goal_reference() {
            return Err("worker belongs to another goal revision".into());
        }
        let execution = attempt.status;
        if execution == ExternalActionStatus::Completed
            && record_path(root, scope, id, "result")?
                .symlink_metadata()
                .is_ok()
        {
            return Ok(Self {
                work: SavedWork::load(root, scope, id)?,
                source: Source::Result,
                execution,
            });
        }

        let mut saved: SavedBaseline = load_record(&record_path(root, scope, id, "baseline")?)?;
        let owned: OwnedCheckout = load_record(&record_path(root, scope, id, "checkout")?)?;
        if saved.goal != attempt.goal
            || super::super::worker_session_id(id)?.as_str() != saved.session
        {
            return Err("worker baseline does not match this session".into());
        }
        let checkpoint = record_path(root, scope, id, &format!("checkpoint-{}", attempt.id))?;
        match checkpoint.symlink_metadata() {
            Ok(_) => {
                let mut work: SavedWork = load_record(&checkpoint)?;
                if work.version != 1
                    || work.attempt != attempt.id
                    || work.goal != saved.goal
                    || work.checkout != owned.checkout
                    || work.item != saved.item
                {
                    return Err("checkpoint does not match this worker attempt".into());
                }
                work.snapshot
                    .load_versions(&project_local::open_versions(root)?)?;
                return Ok(Self {
                    work,
                    source: Source::Checkpoint,
                    execution,
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }

        // Live workers, interrupted observers and older sessions without a
        // checkpoint all use the original startup bytes, never the source HEAD.
        saved
            .initial
            .load_versions(&project_local::open_versions(root)?)?;
        let baseline = SnapshotBaseline::restore(
            WorkspaceRoot::new(&owned.checkout)?,
            std::mem::take(&mut saved.initial),
            saved.empty_initial,
        )?;
        let snapshot = changes::freeze(root, &owned, &baseline)?;
        let work = SavedWork {
            version: 1,
            attempt: attempt.id,
            additional: saved.additional(&snapshot),
            item: saved.item,
            checkout: owned.checkout,
            goal: saved.goal,
            snapshot,
        };
        Ok(Self {
            work,
            source: Source::Checkout,
            execution,
        })
    }
}

impl Coordination {
    /// Return the assignment's changed paths, or a page of original, current
    /// project and proposed text for one changed path. The host supplies its
    /// current permission policy, including while the foreground actor is busy.
    /// `source=checkout` is provisional: compare revisions between pages.
    pub fn worker_review(
        &self,
        id: &AgentInstanceId,
        policy: PermissionPolicy,
        page: Option<(&str, usize)>,
    ) -> std::result::Result<serde_json::Value, super::super::CoordinationError> {
        let read = || -> Result<_> {
            authorize(policy)?;
            let mut scope = self
                .1
                .clone()
                .ok_or("worker review requires a saved conversation")?
                .without_goal();
            let root = scope
                .tape()
                .project_root()?
                .ok_or("worker review requires a conversation saved for a project")?;
            if let Some(goal) = scope.owner_goal()? {
                scope.set_goal(goal.id, goal.revision);
            }
            let workspace = agentor_tools::Workspace::new(&root)?;
            match page {
                Some((path, offset)) => {
                    super::worker_diff(id, &workspace, policy, &scope, path, offset)
                }
                None => self
                    .saved_worker(id, &workspace, &scope, policy)
                    .ok_or_else(|| "no recorded coding worker".into()),
            }
        };
        read().map_err(|error| crate::WorkerError::Persistence(error.to_string()).into())
    }

    /// Repair only the crash window after the recorded completion and before
    /// board submission. Neither a quiet worker nor an abandoned lease proves
    /// success.
    pub fn reconcile_workers(&self, scope: &ExternalActions, policy: PermissionPolicy) {
        if authorize(policy).is_err() {
            return;
        }
        let Ok(team) = self.team().shared_team() else {
            return;
        };
        let Ok(items) = team.work_items() else {
            return;
        };
        let Ok(Some(root)) = scope.tape().project_root() else {
            return;
        };
        let root = &root;
        for item in items {
            let WorkStatus::Assigned(id) = item.status else {
                continue;
            };
            if item.requirement != WorkRequirement::Implementation
                || item.goal.map(|g| (g.id, g.revision))
                    != scope.goal_reference().map(|(g, r)| (g.0, r.0))
            {
                continue;
            }
            let Ok(_lease) = checkout_lease(root, scope, &id) else {
                continue;
            };
            let Ok(work) = SavedWork::load(root, scope, &id) else {
                continue;
            };
            if work.item != item.spec.id {
                continue;
            }
            let Ok(_publication) = IsolatedWorkItemRun::lock_unpublished(root, scope, &work.item)
            else {
                continue;
            };
            if let Err(error) = work.ensure_submitted(&team, &id) {
                agentor_diagnostics::warn!(event = "submission_recovery_deferred", %error, attempt = work.attempt.as_str());
            }
        }
    }
}
