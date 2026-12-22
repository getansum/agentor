//! Dirty startup paths use actual checkout bytes. For additional Git paths the
//! baseline is the pinned commit, never the coordinator's later working tree.
use super::{
    CommitOid, FrozenSnapshot, OwnedCheckout, Path, PathBuf, Repository, Result, SnapshotBaseline,
    SnapshotPath, Workspace, WorkspaceRoot,
};
use agentor_workspace::{SnapshotChange, SnapshotEntry, SnapshotPlan};
use agentor_workspace_change::{
    git_startup_check::capture_commit,
    snapshot_preview::{MANAGED_RECORD_BYTES, seed_checkout},
};
use cap_fs_ext::DirExt;
use cap_std::fs::Dir;
use std::collections::BTreeSet;

/// Freeze directory selections as exact file names before the worker starts.
/// Files created later still require the coordinator's additional-path review.
pub(super) struct Selection {
    pub files: Vec<SnapshotPath>,
    /// Clean Git descendants already have a baseline in the pinned commit.
    /// Only explicitly named files and dirty paths need startup transfer.
    pub explicit: Vec<SnapshotPath>,
    pub directories: BTreeSet<SnapshotPath>,
    scope: BTreeSet<PathBuf>,
    pub omitted: usize,
}

pub(super) fn select(
    workspace: &Workspace,
    repository: Option<&Repository>,
    paths: Vec<String>,
) -> Result<Selection> {
    let mut files = BTreeSet::new();
    let mut directories = BTreeSet::new();
    let mut create = BTreeSet::new();
    if paths.is_empty() && repository.is_none() {
        return Err("outside Git, supply the files or directories to copy in paths".into());
    }
    for raw in paths {
        let raw = raw.strip_prefix("./").unwrap_or(&raw);
        let path = SnapshotPath::new(raw.strip_suffix('/').unwrap_or(raw))?;
        workspace.check_snapshot_source(&path)?;
        match workspace.root().join(path.as_path()).symlink_metadata() {
            Ok(meta) if meta.is_dir() => {
                directories.insert(path.as_path().to_owned());
                create.insert(path);
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            Err(_) if raw.ends_with('/') => {
                create.insert(path);
            }
            Err(_) => {
                if let Some((parent, _)) = path.as_str().rsplit_once('/') {
                    create.insert(SnapshotPath::new(parent)?);
                }
                files.insert(path);
            }
            _ if raw.ends_with('/') => {
                return Err(format!("expected an existing project directory: {raw}").into());
            }
            _ => {
                files.insert(path);
            }
        }
    }
    let explicit = files.iter().cloned().collect();
    let mut include = |path: &Path| -> Result<()> {
        if !agentor_tools::is_private_state(path) {
            let path = SnapshotPath::new(path)?;
            workspace.check_snapshot_source(&path)?;
            files.insert(path);
        }
        Ok(())
    };
    if !directories.is_empty() {
        let root = Dir::open_ambient_dir(workspace.root(), cap_std::ambient_authority())?;
        let mut specs = Vec::new();
        for path in &directories {
            // Open one component at a time: no links even in intermediate prefixes.
            let mut dir = root.try_clone()?;
            for name in path {
                dir = dir.open_dir_nofollow(name)?;
            }
            if path.ancestors().skip(1).any(|p| directories.contains(p)) {
                continue;
            }
            if repository.is_some() {
                specs.push(agentor_git::RepositoryPath::new(path.as_os_str())?);
            } else {
                collect(dir, path.clone(), &mut include)?;
            }
        }
        if let Some(repo) = repository {
            for path in repo.tracked_files_under(&specs)? {
                include(&path)?;
            }
        }
    }
    Ok(Selection {
        files: Vec::from_iter(files),
        explicit,
        directories: create,
        scope: directories,
        omitted: 0,
    })
}

/// Incidental untracked files must not crowd out tracked edits or explicit
/// inputs. Never silently discard a tracked edit or an explicitly named file.
pub(super) fn startup(
    root: &WorkspaceRoot,
    workspace: &Workspace,
    repository: &Repository,
    selected: &mut Selection,
    record_overhead: usize,
) -> Result<SnapshotPlan> {
    use agentor_git::StatusEntry;
    let mut required = BTreeSet::from_iter(selected.explicit.iter().cloned());
    let mut candidates = Vec::new();
    for entry in repository.status()?.entries() {
        let path = entry.path();
        if agentor_tools::is_private_state(path) {
            continue;
        }
        match entry {
            StatusEntry::Unmerged { .. } => {
                return Err("resolve Git index conflicts before delegating writes".into());
            }
            StatusEntry::Untracked { .. } => {
                if generated(path) {
                    continue;
                }
                let Ok(path) = SnapshotPath::new(path) else {
                    selected.omitted += 1;
                    continue;
                };
                let in_scope = path
                    .as_path()
                    .ancestors()
                    .skip(1)
                    .any(|p| selected.scope.contains(p));
                candidates.push((!in_scope, path));
                continue;
            }
            StatusEntry::RenamedOrCopied { original_path, .. } => {
                required.insert(SnapshotPath::new(original_path)?);
            }
            StatusEntry::Tracked { .. } => (),
        }
        required.insert(SnapshotPath::new(path)?);
    }
    for path in &required {
        workspace.check_snapshot_source(path)?;
    }
    let mandatory = SnapshotPlan::capture(root, required.iter().cloned(), MANAGED_RECORD_BYTES)?;
    let mut entries = mandatory.entries().to_vec();
    // Account for JSON escaping and paths in the recovery journal, not just
    // file sizes: a large incidental file must not invalidate the whole record.
    let mut remaining = MANAGED_RECORD_BYTES
        .saturating_sub(record_overhead)
        .saturating_sub(
            serde_json::to_vec(
                &selected
                    .files
                    .iter()
                    .map(|p| p.as_str())
                    .collect::<Vec<_>>(),
            )?
            .len(),
        );
    for entry in &entries {
        if let SnapshotChange::Contents(bytes) = &entry.change
            && (bytes.contains(&0) || std::str::from_utf8(bytes).is_err())
        {
            return Err(
                format!("binary or non-UTF-8 startup file: {}", entry.path.as_str()).into(),
            );
        }
        remaining = remaining
            .saturating_sub(agentor_workspace_change::snapshot_preview::saved_entry_size(entry)?);
    }
    candidates.sort_unstable();
    for (outside, path) in candidates {
        if required.contains(&path) {
            continue;
        }
        let snapshot = workspace
            .check_snapshot_source(&path)
            .ok()
            .and_then(|()| SnapshotPlan::capture(root, [path.clone()], remaining).ok());
        let Some(entry) = snapshot.as_ref().and_then(|s| s.entries().first()) else {
            selected.omitted += 1;
            continue;
        };
        let SnapshotChange::Contents(bytes) = &entry.change else {
            continue;
        };
        if bytes.contains(&0) || std::str::from_utf8(bytes).is_err() {
            selected.omitted += 1;
            continue;
        }
        let cost = agentor_workspace_change::snapshot_preview::saved_entry_size(entry)?
            + if outside {
                0
            } else {
                serde_json::to_vec(path.as_str())?.len() + 1
            };
        if cost > remaining {
            selected.omitted += 1;
            continue;
        }
        remaining -= cost;
        if !outside {
            selected.files.push(path);
        }
        entries.push(entry.clone());
    }
    Ok(SnapshotPlan::new(entries)?)
}

fn generated(path: &Path) -> bool {
    path.iter().any(|part| {
        matches!(
            part.to_str(),
            Some(
                "__pycache__"
                    | ".pytest_cache"
                    | ".mypy_cache"
                    | ".ruff_cache"
                    | "node_modules"
                    | ".venv"
                    | ".DS_Store"
                    | "Thumbs.db"
            )
        )
    }) || path.extension().is_some_and(|ext| ext == "pyc")
}

pub(super) fn seed(
    repository: &Repository,
    commit: &CommitOid,
    destination: &Path,
    source: &SnapshotPlan,
) -> Result<PathBuf> {
    let base = capture_commit(repository, commit, source, MANAGED_RECORD_BYTES)?;
    for entry in base.entries() {
        if let SnapshotChange::Contents(bytes) = &entry.change
            && (bytes.contains(&0) || std::str::from_utf8(bytes).is_err())
        {
            return Err(
                format!("binary or non-UTF-8 startup file: {}", entry.path.as_str()).into(),
            );
        }
    }
    let checkout = repository.add_detached_worktree(commit, destination)?;
    let target = repository.check_detached_worktree(commit, &checkout)?;
    let root = WorkspaceRoot::new(&target)?;
    let current = SnapshotPlan::capture(
        &root,
        source.entries().iter().map(|e| e.path.clone()),
        MANAGED_RECORD_BYTES,
    )?;
    let pending = base.preflight_startup_transfer(source, &current)?;
    if repository.check_detached_worktree(commit, &checkout)? != target {
        return Err("checkout identity changed".into());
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
        if agentor_tools::is_private_state(path) {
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
                if matches!(entry, agentor_git::StatusEntry::Untracked { .. })
                    && generated(entry.path())
                {
                    continue;
                }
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
                let proposed = SnapshotPlan::new(paths.into_iter().map(|path| SnapshotEntry {
                    path,
                    change: SnapshotChange::Delete,
                }))?;
                capture_commit(&repo, &commit, &proposed, usize::MAX)?
                    .entries()
                    .to_vec()
            }
        }
        (None, Some(plain)) => {
            plain.check_root(&owned.checkout)?;
            let dir =
                cap_std::fs::Dir::open_ambient_dir(&owned.checkout, cap_std::ambient_authority())?;
            collect(dir, PathBuf::new(), &mut include)?;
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

fn collect(
    root: Dir,
    prefix: PathBuf,
    include: &mut impl FnMut(&Path) -> Result<()>,
) -> Result<()> {
    // Keep only the active ancestry open. Avoid recursion and never follow
    // symlinks while traversing a worker-controlled directory.
    let mut stack = vec![(prefix, root.entries()?, root)];
    while let Some((parent, entries, dir)) = stack.last_mut() {
        let Some(entry) = entries.next().transpose()? else {
            stack.pop();
            continue;
        };
        let path = parent.join(entry.file_name());
        if agentor_tools::is_private_state(&path)
            || entry.file_name().eq_ignore_ascii_case(".git")
            || generated(&path)
        {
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
