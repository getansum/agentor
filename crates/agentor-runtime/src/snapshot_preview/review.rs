//! Inspect frozen bytes, never a live worker directory. A resolution is valid
//! for one conflicting triple only. Publication rechecks the destination again.
use super::{FrozenSnapshot, MANAGED_RECORD_BYTES, PendingModification, SnapshotPath, Workspace};
use agentor_tools::{MergeSnapshots, builtin::delegation::Resolution, merge_text};
use agentor_workspace::{SnapshotChange, SnapshotEntry, SnapshotPlan, WorkspaceRoot};
use serde_json::{Value, json};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn revision(path: &str, versions: [Option<&[u8]>; 3]) -> String {
    let mut hash = blake3::Hasher::new();
    hash.update(path.as_bytes());
    hash.update(&[0]);
    for bytes in versions {
        if let Some(bytes) = bytes {
            hash.update(&[1]);
            hash.update(blake3::hash(bytes).as_bytes());
        } else {
            hash.update(&[0]);
        }
    }
    hash.finalize().to_hex().to_string()
}

impl FrozenSnapshot {
    pub(crate) fn review_page(
        &self,
        workspace: &Workspace,
        path: &str,
        offset: usize,
    ) -> Result<Value> {
        let saved = self
            .0
            .iter()
            .find(|entry| entry.path == path)
            .ok_or("not a worker change")?;
        let key = SnapshotPath::new(path)?;
        workspace.check_snapshot_source(&key)?;
        let current = SnapshotPlan::capture(
            &WorkspaceRoot::new(workspace.root())?,
            [key],
            MANAGED_RECORD_BYTES,
        )?;
        let current = match &current.entries()[0].change {
            SnapshotChange::Delete => None,
            SnapshotChange::Contents(bytes) => Some(bytes.as_slice()),
        };
        let versions = [saved.before.as_deref(), current, saved.after.as_deref()];
        let mut data = json!({"path":path,"revision":revision(path,versions)});
        const PAGE: usize = 2048;
        for (name, bytes) in ["base", "current", "proposed"].into_iter().zip(versions) {
            if let Some(bytes) = bytes {
                let mut chars = std::str::from_utf8(bytes)?.chars().skip(offset);
                data[name] = Value::String(chars.by_ref().take(PAGE).collect());
                if chars.next().is_some() {
                    data["next_offset"] = json!(offset + PAGE);
                }
            } else {
                data[name] = Value::Null;
            }
        }
        Ok(data)
    }
}

pub(super) fn resolve(
    base: &SnapshotEntry,
    proposed: &SnapshotEntry,
    current: &SnapshotEntry,
    resolution: Resolution,
) -> Result<PendingModification> {
    let [
        SnapshotChange::Contents(base),
        SnapshotChange::Contents(now),
        SnapshotChange::Contents(worker),
    ] = [&base.change, &current.change, &proposed.change]
    else {
        return Err("only existing text files can be merged".into());
    };
    if resolution.revision != revision(&resolution.path, [Some(base), Some(now), Some(worker)]) {
        return Err("stale conflict; inspect agent_diff again".into());
    }
    let merged = resolution.merged.into_bytes();
    if [&merged, base, now, worker].iter().any(|v| v.contains(&0))
        || merged == *base
        || merged == *now
        || merged == *worker
        || merged.is_empty()
    {
        return Err("expected a merged text preserving both edits".into());
    }
    if merge_text(MergeSnapshots {
        base: std::str::from_utf8(base)?,
        current: std::str::from_utf8(now)?,
        proposed: std::str::from_utf8(worker)?,
    })
    .is_ok()
    {
        return Err("manual resolution requires a genuine text conflict".into());
    }
    Ok(PendingModification {
        path: current.path.clone(),
        before: Some(now.clone()),
        after: Some(merged),
    })
}
