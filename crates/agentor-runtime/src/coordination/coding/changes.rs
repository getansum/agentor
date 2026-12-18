//! Dirty startup paths use actual checkout bytes. For additional Git paths the
//! baseline is the pinned commit, never the coordinator's later working tree.
use super::{
    CommitOid, FrozenSnapshot, OwnedCheckout, Path, PathBuf, Repository, Result, SnapshotBaseline,
    SnapshotPath, Workspace, WorkspaceRoot,
};
use crate::{
    git_startup_check::capture_commit,
    snapshot_preview::{MANAGED_RECORD_BYTES, seed_checkout},
};
use agentor_workspace::{SnapshotChange, SnapshotEntry, SnapshotPlan};

pub(super) fn seed(
    repository: &Repository,
    commit: &CommitOid,
    destination: &Path,
    paths: &[SnapshotPath],
) -> Result<PathBuf> {
    let source = SnapshotPlan::capture(
        &WorkspaceRoot::new(repository.root())?,
        paths.iter().cloned(),
        MANAGED_RECORD_BYTES,
    )?;
    let base = capture_commit(repository, commit, &source, MANAGED_RECORD_BYTES)?;
    for entry in source.entries().iter().chain(base.entries()) {
        if let SnapshotChange::Contents(bytes) = &entry.change
            && std::str::from_utf8(bytes)?.contains('\0')
        {
            return Err("binary startup file".into());
        }
    }
    let checkout = repository.add_detached_worktree(commit, destination)?;
    let target = repository.check_detached_worktree(commit, &checkout)?;
    let root = WorkspaceRoot::new(&target)?;
    let current = SnapshotPlan::capture(&root, paths.iter().cloned(), MANAGED_RECORD_BYTES)?;
    let pending = base.preflight_startup_transfer(&source, &current)?;
    if repository.check_detached_worktree(commit, &checkout)? != target {
        return Err("checkout identity changed".into());
    }
    // Git omits empty directories. Recreate missing parents only in this
    // private checkout, never while previewing a publication to the user.
    let workspace = Workspace::new(&root)?;
    for entry in source.entries() {
        if let SnapshotChange::Contents(_) = entry.change
            && let Some(parent) = entry.path.as_path().parent()
        {
            let mut prefix = PathBuf::new();
            for part in parent.components() {
                prefix.push(part);
                if !target.join(&prefix).try_exists()? {
                    workspace.create_directory(&prefix)?;
                }
            }
        }
    }
    seed_checkout(&root, &pending).map_err(|e| {
        format!(
            "startup transfer stopped; retained {}: {e}",
            target.display()
        )
    })?;
    Ok(target)
}

pub(super) fn freeze(
    root: &WorkspaceRoot,
    owned: &OwnedCheckout,
    baseline: &SnapshotBaseline,
) -> Result<FrozenSnapshot> {
    let checkout = WorkspaceRoot::new(&owned.checkout)?;
    if checkout.as_path() != owned.checkout {
        return Err("worker root changed".into());
    }
    let workspace = Workspace::new(&checkout)?;
    let mut paths = std::collections::BTreeSet::new();
    let mut include = |path: &Path| -> Result<()> {
        if path.starts_with(".agentor/local") {
            return Ok(());
        }
        let path = SnapshotPath::new(path)?;
        workspace.check_snapshot_source(&path)?;
        if !baseline.contains(&path) {
            paths.insert(path);
        }
        Ok(())
    };
    let extra = match (&owned.git, &owned.plain) {
        (Some(git), None) => {
            let commit = git.commit.parse()?;
            Repository::discover(root.as_path())?
                .ok_or("missing source repository")?
                .check_detached_worktree(&commit, &owned.checkout)?;
            let repo = Repository::discover(&owned.checkout)?.ok_or("missing worker repository")?;
            if repo.git_dir() != git.git_dir {
                return Err("worker Git directory changed".into());
            }
            for entry in repo.status()?.entries() {
                include(entry.path())?;
                if let agentor_git::StatusEntry::RenamedOrCopied { original_path, .. } = entry {
                    include(original_path)?;
                }
                if matches!(entry, agentor_git::StatusEntry::Unmerged { .. }) {
                    return Err("unresolved worker index conflict".into());
                }
            }
            if paths.is_empty() {
                Vec::new()
            } else {
                let proposed = SnapshotPlan::capture(&checkout, paths, MANAGED_RECORD_BYTES)?;
                capture_commit(&repo, &commit, &proposed, MANAGED_RECORD_BYTES)?
                    .entries()
                    .to_vec()
            }
        }
        (None, Some(plain)) => {
            plain.check_root(&owned.checkout)?;
            let dir =
                cap_std::fs::Dir::open_ambient_dir(&owned.checkout, cap_std::ambient_authority())?;
            collect(dir, &mut include)?;
            paths
                .into_iter()
                .map(|path| SnapshotEntry {
                    path,
                    change: SnapshotChange::Delete,
                })
                .collect()
        }
        _ => return Err("invalid worker ownership".into()),
    };
    baseline.freeze(extra)
}

fn collect(root: cap_std::fs::Dir, include: &mut impl FnMut(&Path) -> Result<()>) -> Result<()> {
    use cap_fs_ext::DirExt;
    // Keep only the active ancestry open. Avoid recursion and never follow
    // symlinks while traversing a worker-controlled directory.
    let mut stack = vec![(PathBuf::new(), root.entries()?, root)];
    while let Some((parent, entries, dir)) = stack.last_mut() {
        let Some(entry) = entries.next().transpose()? else {
            stack.pop();
            continue;
        };
        let path = parent.join(entry.file_name());
        if path.starts_with(".agentor/local") {
            continue;
        }
        if entry.file_type()?.is_dir() {
            let child = dir.open_dir_nofollow(entry.file_name())?;
            stack.push((path, child.entries()?, child));
        } else {
            #[cfg(windows)]
            let path = PathBuf::from(
                path.to_str()
                    .ok_or("non-UTF8 checkout path")?
                    .replace('\\', "/"),
            );
            include(&path)?;
        }
    }
    Ok(())
}
