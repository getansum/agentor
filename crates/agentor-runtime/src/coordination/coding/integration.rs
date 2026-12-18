//! Bind a command attempt to the versions it actually started against. Never
//! infer that the current files were checked merely from a successful exit.
use super::{ExternalActions, Path, Result, SnapshotPath, WorkspaceRoot};
use crate::{
    project_data,
    snapshot_preview::MANAGED_RECORD_BYTES,
    team::{WorkRequirement, WorkStatus},
};
use agentor_workspace::{SnapshotChange, SnapshotPlan};
use std::collections::BTreeMap;

pub(crate) fn integration_versions(
    scope: &ExternalActions,
    path: &Path,
    mailbox: Option<&crate::agents::AgentMailbox>,
) -> BTreeMap<String, String> {
    let mut versions = BTreeMap::new();
    if scope
        .project_owner(&path.join(project_data::SESSION_PATH))
        .is_none()
    {
        return versions;
    }
    let Some(items) = mailbox.and_then(|m| m.work_items().ok()) else {
        return versions;
    };
    let Ok(root) = WorkspaceRoot::new(path) else {
        return versions;
    };
    // Only outstanding submissions need checks. Acceptance authenticates the
    // saved attempt against the journal and verifies publication history.
    for item in items {
        if let WorkStatus::Submitted(id) = item.status
            && item.requirement == WorkRequirement::Implementation
            && let Ok(record) = super::record_path(&root, scope, &id, "result")
            && let Ok(work) = super::load_record::<super::SavedWork>(&record)
            && work.item == item.spec.id
            && work.goal == scope.goal_reference()
            && let Ok(version) = revision(&root, &work)
        {
            versions.insert(work.attempt.to_string(), version);
        }
    }
    versions
}

pub(super) fn revision(root: &WorkspaceRoot, work: &super::SavedWork) -> Result<String> {
    let paths = work
        .snapshot
        .paths()
        .map(SnapshotPath::new)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if paths.is_empty() {
        return Err("no valid worker changes to check".into());
    }
    let current = SnapshotPlan::capture(root, paths, MANAGED_RECORD_BYTES)?;
    let mut digest = blake3::Hasher::new();
    digest.update(&work.attempt.to_le_bytes());
    digest.update(blake3::hash(&serde_json::to_vec(&work.snapshot)?).as_bytes());
    for entry in current.entries() {
        digest.update(entry.path.as_str().as_bytes());
        digest.update(&[0]);
        match &entry.change {
            SnapshotChange::Delete => {
                digest.update(&[0]);
            }
            SnapshotChange::Contents(data) => {
                digest.update(&[1]);
                digest.update(blake3::hash(data).as_bytes());
            }
        }
    }
    Ok(digest.finalize().to_hex().to_string())
}

pub(super) fn validate_publication(root: &WorkspaceRoot, change_set: &str) -> Result<()> {
    let records =
        project_data::recorded_publication(root, &agentor_storage::ChangeSetId::new(change_set)?)?;
    if records.is_empty() {
        return Err("missing publication history".into());
    }
    let mut paths = BTreeMap::new();
    for entry in &records {
        let revision = entry
            .change
            .after()
            .or_else(|| entry.change.before())
            .ok_or("missing publication path")?;
        paths.insert(SnapshotPath::new(revision.path.as_str())?, &entry.change);
    }
    let current = SnapshotPlan::capture(root, paths.keys().cloned(), MANAGED_RECORD_BYTES)?;
    for entry in current.entries() {
        let change = paths[&entry.path];
        match &entry.change {
            SnapshotChange::Delete if change.after().is_none() => (),
            SnapshotChange::Contents(data) if change.after().is_some() => {
                let hash = blake3::hash(data);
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
