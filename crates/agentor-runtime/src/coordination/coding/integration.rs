//! An explicit project check is a versioned command contract, not an exit
//! code inferred from the last arbitrary process in a conversation.
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::PathBuf,
};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, File, OpenOptions},
};
use serde::{Deserialize, Serialize};

use super::{ExternalActions, Path, Result, SnapshotPath, WorkspaceRoot};
use crate::{
    journal::{ExternalAction, ExternalActionStatus},
    project_data,
    team::{WorkRequirement, WorkStatus},
};

const CONFIG: &str = ".agentor/checks.json";

mod approval;
pub(crate) use approval::has_approval as has_check_approval;
pub use approval::{approve_check_contract, inspect_check_contract};

fn read_contract(root: &WorkspaceRoot) -> Result<(String, BTreeMap<String, Profile>)> {
    let file =
        open_input(root, &SnapshotPath::new(CONFIG)?)?.ok_or("missing .agentor/checks.json")?;
    let text = io::read_to_string(file)?;
    let profiles = serde_json::from_str(&text)?;
    Ok((text, profiles))
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProjectCheck {
    pub name: String,
    pub criteria: BTreeSet<usize>,
    pub worker_attempt: Option<i64>,
    pub worker: Option<String>,
    pub(crate) inputs: Vec<String>,
    pub input_version: String,
    pub command_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    contract_version: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    program: Option<PathBuf>,
    #[serde(default)]
    args: Vec<String>,
    shell: Option<PathBuf>,
    script: Option<String>,
    #[serde(default)]
    criteria: BTreeSet<usize>,
    #[serde(default)]
    inputs: Vec<String>,
    #[serde(default)]
    scripts: BTreeSet<String>,
}

pub(crate) enum CheckInvocation<'a> {
    Exec(&'a Path, &'a [String]),
    Shell(Option<&'a Path>, &'a str),
}

pub(crate) fn project_check(
    scope: &ExternalActions,
    root: &Path,
    mailbox: Option<&crate::agents::AgentMailbox>,
    name: &str,
    worker: Option<&str>,
    invocation: CheckInvocation<'_>,
    command: &crate::process::LocalCommand,
) -> Result<ProjectCheck> {
    let root = WorkspaceRoot::new(root)?;
    let (definitions, profiles) = read_contract(&root)?;
    let contract_version = blake3::hash(definitions.as_bytes()).to_hex().to_string();
    approval::require_approval(&root, scope.operator_home(), &contract_version)?;
    let profile = profiles
        .get(name)
        .ok_or_else(|| format!("unknown project check {name:?} in {CONFIG}"))?;
    let matches = match invocation {
        CheckInvocation::Exec(program, args) => {
            profile.script.is_none()
                && profile.shell.is_none()
                && profile.program.as_deref().map(Path::as_os_str) == Some(program.as_os_str())
                && profile.args == args
        }
        CheckInvocation::Shell(shell, script) => {
            profile.program.is_none()
                && profile.args.is_empty()
                && profile.shell.as_deref().map(Path::as_os_str) == shell.map(Path::as_os_str)
                && profile.script.as_deref() == Some(script)
        }
    };
    if !matches || name.trim().is_empty() {
        return Err(format!("project check {name:?} does not match this invocation").into());
    }
    let goal = scope.owner_goal(&root)?;
    if goal.as_ref().map(|goal| (goal.id, goal.revision)) != scope.goal_reference()
        || goal
            .as_ref()
            .is_some_and(|goal| goal.status != agentor_core::GoalStatus::Active)
    {
        return Err("coordinator goal changed".into());
    }
    let count = goal
        .as_ref()
        .map_or(0, |goal| goal.acceptance().constraints.len());
    if profile.criteria.iter().any(|&criterion| criterion > count) {
        return Err(format!(
            "check {name:?} criteria must be within 0..={count} (0 is the outcome)"
        )
        .into());
    }
    let mut inputs = profile.inputs.clone();
    inputs.extend(profile.scripts.iter().cloned());
    inputs.push(CONFIG.into());
    let worker_attempt = if let Some(worker) = worker {
        if scope
            .project_owner(&root.as_path().join(project_data::SESSION_PATH))
            .is_none()
        {
            return Err("integration checks must run in the owning coordinator workspace".into());
        }
        let id = crate::team::AgentInstanceId(worker.into());
        let work = super::SavedWork::load_for_review(&root, scope, &id)?;
        let checkable = mailbox
            .ok_or("no coordinator work board")?
            .work_items()?
            .into_iter()
            .any(|item| {
                item.spec.id == work.item
                    && item.requirement == WorkRequirement::Implementation
                    && (item.status == WorkStatus::Submitted(id.clone())
                        || (item.status == WorkStatus::Completed(id.clone())
                            && !item.check_ids.is_empty()))
            });
        if !checkable {
            return Err(
                format!("worker {worker:?} has no submitted or checked implementation").into(),
            );
        }
        inputs.extend(work.snapshot.paths().map(str::to_owned));
        Some(work.attempt)
    } else {
        None
    };
    inputs.sort_unstable();
    inputs.dedup();
    let input_version = inputs_version(&root, &inputs)?;
    validate_contract_version(&root, &contract_version)?;
    let mut digest = blake3::Hasher::new();
    hash_field(
        &mut digest,
        command.program().as_os_str().as_encoded_bytes(),
    );
    for arg in command.args() {
        hash_field(&mut digest, arg.as_encoded_bytes());
    }
    Ok(ProjectCheck {
        name: name.into(),
        criteria: profile.criteria.clone(),
        worker_attempt,
        worker: worker.map(str::to_owned),
        inputs,
        input_version,
        command_version: digest.finalize().to_hex().to_string(),
        contract_version: Some(contract_version),
    })
}

fn validate_contract_version(root: &WorkspaceRoot, version: &str) -> Result<()> {
    let current = open_input(root, &SnapshotPath::new(CONFIG)?)?
        .map(|mut file| file_version(&mut file))
        .transpose()?;
    if !current.is_some_and(|hash| hash.to_hex().as_str() == version) {
        return Err(
            "check definition changed; inspect, approve and rerun the project check".into(),
        );
    }
    Ok(())
}

impl ProjectCheck {
    pub(crate) fn validate(&self, scope: &ExternalActions) -> Result<()> {
        let root = scope.workspace_root();
        let version = self.contract_version.as_deref().ok_or(
            "older project check has no authenticated contract; approve the current contract and rerun",
        )?;
        approval::require_approval(root, scope.operator_home(), version)?;
        validate_contract_version(root, version)?;
        self.validate_inputs(root)
    }

    pub(crate) fn validate_inputs(&self, root: &WorkspaceRoot) -> Result<()> {
        if inputs_version(root, &self.inputs)? != self.input_version {
            return Err("check inputs changed; rerun the project check".into());
        }
        Ok(())
    }
}

impl ExternalAction {
    pub(crate) fn validate_project_check(&self, scope: &ExternalActions) -> Result<()> {
        if let Some(error) = &self.check_error {
            return Err(format!("check #{}: {error}", self.id).into());
        }
        let check = self
            .project_check
            .as_ref()
            .ok_or("ordinary command is not a project check")?;
        check
            .validate(scope)
            .map_err(|error| format!("check #{}: {error}", self.id).into())
    }
}

pub(super) fn acceptance_checks(
    scope: &ExternalActions,
    actions: &[ExternalAction],
    goal: Option<(agentor_core::GoalId, agentor_core::GoalRevision)>,
    after: i64,
    work: &super::SavedWork,
) -> Result<Vec<i64>> {
    // Only the latest attempt of each named check for this worker can be used.
    // Unrelated ordinary commands and other workers' checks are never evidence.
    let mut latest = BTreeMap::new();
    for action in actions {
        if action.id > after
            && let Some(check) = &action.project_check
            && check.worker_attempt == Some(work.attempt)
        {
            latest.insert(check.name.as_str(), action);
        }
    }
    if work.goal != goal && latest.is_empty() {
        // No named profile: require a new successful coordinator command plus
        // explicit file review. Do not invent a project check ID.
        use crate::journal::{ExternalActionExecution, ExternalActionKind};
        let command = actions.iter().rev().find(|a| {
            a.id > after
                && a.goal == goal
                && a.executor.is_none()
                && a.execution == ExternalActionExecution::Foreground
                && matches!(a.kind, ExternalActionKind::Exec | ExternalActionKind::Shell)
                && a.project_check
                    .as_ref()
                    .is_none_or(|c| c.worker_attempt.is_none())
        });
        if !matches!(
            command.map(|a| a.status),
            Some(ExternalActionStatus::Exited {
                success: true,
                exit_code: Some(0)
            })
        ) {
            return Err("Run a successful foreground shell or exec integration test under the current goal revision before confirming agent_accept".into());
        }
    }
    let mut checks = Vec::new();
    for (name, action) in latest {
        if action.goal != goal {
            return Err(format!("Rerun linked check {name:?} with check_worker under the current goal revision before accepting").into());
        }
        action.validate_project_check(scope)?;
        if !matches!(
            action.status,
            ExternalActionStatus::Exited {
                success: true,
                exit_code: Some(0)
            }
        ) {
            return Err(format!(
                "integration check #{} did not pass; fix and rerun it",
                action.id
            )
            .into());
        }
        checks.push(action.id);
    }
    Ok(checks)
}

pub(super) fn revision(root: &WorkspaceRoot, work: &super::SavedWork) -> Result<String> {
    let mut paths: Vec<_> = work.snapshot.paths().map(str::to_owned).collect();
    if paths.is_empty() {
        return Err("no valid worker changes to check".into());
    }
    paths.sort_unstable();
    let mut digest = blake3::Hasher::new();
    digest.update(&work.attempt.to_le_bytes());
    digest.update(inputs_version(root, &paths)?.as_bytes());
    Ok(digest.finalize().to_hex().to_string())
}

fn hash_field(digest: &mut blake3::Hasher, bytes: &[u8]) {
    digest.update(&(bytes.len() as u64).to_le_bytes());
    digest.update(bytes);
}

fn inputs_version(root: &WorkspaceRoot, paths: &[String]) -> Result<String> {
    let mut digest = blake3::Hasher::new();
    for name in paths {
        let path = SnapshotPath::new(name)?;
        hash_field(&mut digest, name.as_bytes());
        match open_input(root, &path)? {
            None => {
                digest.update(&[0]);
            }
            Some(mut file) => {
                digest.update(&[1]);
                digest.update(
                    file_version(&mut file)
                        .map_err(|e| format!("cannot hash check input {name:?}: {e}"))?
                        .as_bytes(),
                );
            }
        }
    }
    Ok(digest.finalize().to_hex().to_string())
}

fn file_version(file: &mut File) -> io::Result<blake3::Hash> {
    let before = file.metadata()?;
    let mut digest = blake3::Hasher::new();
    digest.update_reader(&mut *file)?;
    let after = file.metadata()?;
    if before.modified()? != after.modified()? || before.len() != after.len() {
        return Err(io::Error::other("input changed while being hashed"));
    }
    Ok(digest.finalize())
}

fn open_input(root: &WorkspaceRoot, path: &SnapshotPath) -> Result<Option<File>> {
    fn open(root: &WorkspaceRoot, path: &SnapshotPath) -> io::Result<File> {
        let mut dir = Dir::open_ambient_dir(root.as_path(), ambient_authority())?;
        let mut components = path.as_str().split('/');
        let file = components
            .next_back()
            .ok_or_else(|| io::Error::other("snapshot path has no filename"))?;
        for component in components {
            dir = dir.open_dir_nofollow(component)?;
        }
        if !dir.symlink_metadata(file)?.is_file() {
            return Err(io::Error::other(
                "not a regular file (links are not followed)",
            ));
        }
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        let file = dir.open_with(file, &options)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        Ok(file)
    }
    match open(root, path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("cannot version input {:?}: {error}", path.as_str()).into()),
    }
}

pub(super) fn validate_publication(root: &WorkspaceRoot, change_set: &str) -> Result<()> {
    let records =
        project_data::recorded_publication(root, &agentor_storage::ChangeSetId::new(change_set)?)?;
    if records.is_empty() {
        return Err("missing publication history".into());
    }
    let mut paths = BTreeMap::new();
    for entry in &records {
        let change = &entry.change;
        let revision = change
            .after()
            .or_else(|| change.before())
            .ok_or("missing publication path")?;
        paths.insert(SnapshotPath::new(revision.path.as_str())?, change);
    }
    for (path, change) in paths {
        match open_input(root, &path)? {
            None if change.after().is_none() => (),
            Some(mut file) if change.after().is_some() => {
                let hash = file_version(&mut file)?;
                if change
                    .before()
                    .is_some_and(|before| before.version.as_str() == hash.to_hex().as_str())
                {
                    return Err(
                        "published content was reverted; restore the worker change before checking"
                            .into(),
                    );
                }
            }
            _ => return Err("published creation or deletion was reversed".into()),
        }
    }
    Ok(())
}
