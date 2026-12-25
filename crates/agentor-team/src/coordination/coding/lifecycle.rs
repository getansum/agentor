//! Persistent checkout placement and conservative reclamation. Assignment
//! records and frozen results stay in the project data directory after
//! reclamation; the worker's completion is read from the owner's tape.
use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

use agentor_protocol::{ExternalActionKind, ExternalActionStatus};

use super::{
    AgentInstanceId, CodingWork, Coordination, ExternalActions, OwnedCheckout, PermissionPolicy,
    Repository, Result, SavedWork, WorkspaceRoot, authorize, checkout_lease, load_record,
    record_path,
};
use agentor_storage::project_local;

pub(super) const GIT_PREFIX: &str = "agentor-work-";

pub(in crate::coordination) fn may_collect(policy: PermissionPolicy) -> bool {
    policy.workspace_trust() == agentor_core::WorkspaceTrust::Trusted && authorize(policy).is_ok()
}

fn project_key(root: &WorkspaceRoot) -> String {
    blake3::hash(root.as_path().as_os_str().as_encoded_bytes())
        .to_hex()
        .to_string()
}

pub(super) fn storage(root: &WorkspaceRoot, home: Option<&Path>) -> Result<PathBuf> {
    let override_path = std::env::var_os("AGENTOR_WORKTREE_ROOT").map(PathBuf::from);
    let base = match override_path {
        Some(path) => {
            if !path.is_absolute() {
                return Err("AGENTOR_WORKTREE_ROOT must be absolute".into());
            }
            path.canonicalize()?
        }
        None => {
            let home = home
                .map(Path::to_owned)
                .or_else(std::env::home_dir)
                .ok_or("no home directory for Agentor worktrees")?;
            let mut base = home.canonicalize()?;
            for component in [".local", "state", "agentor", "worktrees"] {
                base.push(component);
            }
            base
        }
    };
    if base.starts_with(root.as_path()) {
        return Err("Agentor worktree storage must be outside the source workspace".into());
    }
    // Check even existing parents; do not traverse symlinks while creating a
    // private managed directory under the (canonical) user-selected root.
    fn ensure(path: &Path) -> io::Result<()> {
        match path.symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                ensure(path.parent().ok_or(error)?)?;
                project_local::ensure_directory(path)
            }
            result => {
                if !result?.is_dir() || path.canonicalize()? != path {
                    return Err(io::Error::other(
                        "invalid Agentor worktree storage directory",
                    ));
                }
                Ok(())
            }
        }
    }
    ensure(&base)?;
    if Repository::discover(&base)?.is_some() {
        return Err("Agentor worktree storage must be outside Git repositories".into());
    }
    let project = base.join(project_key(root));
    ensure(&project)?;
    Ok(project)
}

impl OwnedCheckout {
    pub(super) fn clean(&self, root: &WorkspaceRoot, remove: bool) -> Result<()> {
        if let Some(storage) = &self.storage
            && (storage.file_name() != Some(std::ffi::OsStr::new(&project_key(root)))
                || storage.canonicalize()? != *storage
                || storage.starts_with(root.as_path()))
        {
            return Err("checkout storage identity changed".into());
        }
        match (&self.git, &self.plain) {
            (Some(git), None) => {
                let parent = self.checkout.parent().ok_or("missing worktree wrapper")?;
                if let Some(storage) = &self.storage
                    && (parent.parent() != Some(storage)
                        || self.checkout.file_name() != Some(std::ffi::OsStr::new("checkout"))
                        || !parent
                            .file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| name.starts_with(GIT_PREFIX)))
                {
                    return Err("checkout is outside its recorded worktree storage".into());
                }
                let repository =
                    Repository::discover(root.as_path())?.ok_or("missing source repository")?;
                let commit = git.commit.parse()?;
                if remove {
                    repository.remove_clean_detached(&commit, &self.checkout, &git.git_dir)?;
                    let _ = fs::remove_dir(parent);
                } else {
                    repository.check_clean_detached(&commit, &self.checkout, &git.git_dir)?;
                }
            }
            (None, Some(plain)) => {
                let parent = self
                    .storage
                    .as_deref()
                    .or_else(|| root.as_path().parent())
                    .ok_or("missing copy storage")?;
                plain.inspect(parent, &self.checkout, remove)?;
            }
            _ => return Err("checkout has no verified cleanup baseline".into()),
        }
        Ok(())
    }

    fn exists(&self) -> io::Result<bool> {
        match self.checkout.symlink_metadata() {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }
}

fn eligibility(
    root: &WorkspaceRoot,
    scope: &ExternalActions,
    id: &AgentInstanceId,
    owned: &OwnedCheckout,
) -> Result<()> {
    if owned.storage.is_none() {
        return Err("legacy checkout; manual cleanup only".into());
    }
    let attempt = scope
        .latest_agent(&id.0)?
        .ok_or("no recorded worker completion")?;
    if attempt.status != ExternalActionStatus::Completed {
        return Err(format!("worker completion unconfirmed ({:?})", attempt.status).into());
    }
    let mut scope = scope.clone().without_goal();
    if let Some((goal, revision)) = attempt.goal {
        scope.set_goal(goal, revision);
    }
    let work = SavedWork::load(root, &scope, id)?;
    if work.snapshot.paths().next().is_some() {
        return Err("saved result contains worker changes; manual review required".into());
    }
    Ok(())
}

fn collect(root: &WorkspaceRoot, scope: &ExternalActions, id: &AgentInstanceId) -> Result<()> {
    let _lease = checkout_lease(root, scope, id)?;
    let owned: OwnedCheckout = load_record(&record_path(root, scope, id, "checkout")?)?;
    if !owned.exists()? {
        return Ok(());
    }
    eligibility(root, scope, id, &owned)?;
    owned.clean(root, true)
}

impl CodingWork {
    pub(in crate::coordination) fn collect_after_close(self, id: &AgentInstanceId) {
        let root = self.root.clone();
        let scope = self.dispatch.clone();
        drop(self);
        let _ = collect(&root, &scope, id);
    }
}

#[derive(Debug, serde::Serialize)]
pub struct WorkerCheckoutStatus {
    pub id: String,
    pub path: PathBuf,
    pub reason: String,
}

impl Coordination {
    pub fn collect_worker_checkouts(&self, scope: &ExternalActions, policy: PermissionPolicy) {
        if !may_collect(policy) {
            return;
        }
        let Ok(agents) = self.agents() else {
            return;
        };
        let Ok(Some(root)) = scope.tape().project_root() else {
            return;
        };
        for id in completed_worker_ids(scope).unwrap_or_default() {
            if !agents.contains_key(&id) {
                let _ = collect(&root, scope, &id);
            }
        }
    }

    /// List recorded checkouts still on disk in this saved conversation. This
    /// inspection does not remove any checkouts.
    pub fn worker_checkouts(
        &self,
        policy: PermissionPolicy,
    ) -> std::result::Result<Vec<WorkerCheckoutStatus>, super::super::CoordinationError> {
        let inspect = || -> Result<_> {
            authorize(policy)?;
            let scope = self
                .1
                .as_ref()
                .ok_or("checkout listing requires a saved session")?;
            let root = scope
                .tape()
                .project_root()?
                .ok_or("checkout listing requires a conversation saved for a project")?;
            let mut ids = worker_ids(scope)?;
            if let Ok(team) = self.team().shared_team() {
                ids.extend(team.members()?.into_iter().map(|member| member.instance_id));
            }
            let agents = self.agents()?;
            Ok(ids
                .into_iter()
                .filter_map(|id| {
                    let owned: OwnedCheckout =
                        load_record(&record_path(&root, scope, &id, "checkout").ok()?).ok()?;
                    if matches!(owned.exists(), Ok(false)) {
                        return None;
                    }
                    let reason = if agents.contains_key(&id) {
                        "worker session is open".to_owned()
                    } else {
                        checkout_reason(&root, scope, &id, &owned)
                    };
                    Some(WorkerCheckoutStatus {
                        id: id.0,
                        path: owned.checkout,
                        reason,
                    })
                })
                .collect())
        };
        inspect().map_err(|error| crate::WorkerError::Persistence(error.to_string()).into())
    }

    pub(super) fn checkout_status(
        &self,
        root: &WorkspaceRoot,
        scope: &ExternalActions,
        id: &AgentInstanceId,
    ) -> Option<serde_json::Value> {
        let owned: OwnedCheckout =
            load_record(&record_path(root, scope, id, "checkout").ok()?).ok()?;
        let reason = match owned.exists() {
            Ok(false) => return Some(serde_json::json!({"status":"missing_or_removed"})),
            Err(error) => error.to_string(),
            Ok(true) if self.agents().is_ok_and(|agents| agents.contains_key(id)) => {
                "worker session is open".into()
            }
            Ok(true) => checkout_reason(root, scope, id, &owned),
        };
        Some(serde_json::json!({"status":"retained", "reason":reason}))
    }
}

fn checkout_reason(
    root: &WorkspaceRoot,
    scope: &ExternalActions,
    id: &AgentInstanceId,
    owned: &OwnedCheckout,
) -> String {
    let check = || -> Result<()> {
        let _lease = checkout_lease(root, scope, id)?;
        eligibility(root, scope, id, owned)?;
        owned.clean(root, false)
    };
    match check() {
        Ok(()) => "eligible for automatic cleanup".into(),
        Err(error) => error.to_string(),
    }
}

fn worker_ids(scope: &ExternalActions) -> Result<BTreeSet<AgentInstanceId>> {
    Ok(scope
        .actions()?
        .into_iter()
        .filter(|action| action.kind == ExternalActionKind::AgentTurn)
        .filter_map(|action| action.executor.map(AgentInstanceId))
        .collect())
}

fn completed_worker_ids(scope: &ExternalActions) -> Result<BTreeSet<AgentInstanceId>> {
    Ok(scope
        .actions()?
        .into_iter()
        .filter(|action| {
            action.kind == ExternalActionKind::AgentTurn
                && action.status == ExternalActionStatus::Completed
        })
        .filter_map(|action| action.executor.map(AgentInstanceId))
        .collect())
}
