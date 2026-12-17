use std::error::Error;
use std::io;

use agentor_workspace::{
    InvalidWorkspaceId, Workspace, WorkspaceId, WorkspacePlacement, WorkspacePlacementError,
    WorkspaceRoot, WorkspaceRootError, WorkspaceStrategy,
};

#[test]
fn id_preserves_the_application_value_across_roots() -> Result<(), Box<dyn Error>> {
    let original = tempfile::tempdir()?;
    let moved = tempfile::tempdir()?;
    let id = WorkspaceId::new("Project/Рабочая-2")?;
    let original = Workspace::new(id.clone(), WorkspaceRoot::new(original.path())?);
    let restored_id = WorkspaceId::new(id.to_string())?;
    let moved = Workspace::new(restored_id, WorkspaceRoot::new(moved.path())?);

    assert_eq!(original.id(), moved.id());
    assert_ne!(original.root(), moved.root());
    assert_eq!(id.as_str(), "Project/Рабочая-2");
    assert_ne!(id, WorkspaceId::new("project/Рабочая-2")?);
    Ok(())
}

#[test]
fn id_rejects_empty_whitespace_and_control_characters() {
    for value in ["", "a b", "a\u{00a0}b", "a\u{007f}b", "a\0b"] {
        assert_eq!(
            WorkspaceId::new(value),
            Err(InvalidWorkspaceId {
                value: value.to_owned(),
            })
        );
    }
}

#[test]
fn root_is_canonical_and_accepts_a_relative_directory() -> Result<(), Box<dyn Error>> {
    let root = WorkspaceRoot::new(".")?;

    assert!(root.as_path().is_absolute());
    assert_eq!(root.as_path(), std::env::current_dir()?.canonicalize()?);
    assert_eq!(WorkspaceRoot::new(root.as_path().join("."))?, root);
    Ok(())
}

#[test]
fn root_distinguishes_missing_paths_from_existing_files() -> Result<(), Box<dyn Error>> {
    let file = tempfile::NamedTempFile::new()?;
    let file_path = file.path().canonicalize()?;
    assert!(matches!(
        WorkspaceRoot::new(file.path()),
        Err(WorkspaceRootError::NotDirectory { path }) if path == file_path
    ));

    let directory = tempfile::tempdir()?;
    let missing = directory.path().join("missing");
    assert!(matches!(
        WorkspaceRoot::new(&missing),
        Err(WorkspaceRootError::Inspect { path, source })
            if path == missing && source.kind() == io::ErrorKind::NotFound
    ));
    Ok(())
}

#[cfg(unix)]
#[test]
fn root_resolves_directory_symlinks() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let link = directory.path().join("link");
    std::os::unix::fs::symlink(directory.path(), &link)?;

    assert_eq!(
        WorkspaceRoot::new(link)?,
        WorkspaceRoot::new(directory.path())?
    );
    Ok(())
}

#[test]
fn strategy_controls_placement_and_hybrid_accepts_both() -> Result<(), Box<dyn Error>> {
    let source = tempfile::tempdir()?;
    let worktree = tempfile::tempdir()?;
    let workspace = Workspace::new(
        WorkspaceId::new("project")?,
        WorkspaceRoot::new(source.path())?,
    );
    let worktree_root = WorkspaceRoot::new(worktree.path())?;
    let shared = WorkspacePlacement::Shared;
    let isolated = WorkspacePlacement::Isolated {
        root: worktree_root.clone(),
    };

    for strategy in [WorkspaceStrategy::Shared, WorkspaceStrategy::Hybrid] {
        assert_eq!(workspace.working_root(strategy, &shared)?, workspace.root());
    }
    for strategy in [WorkspaceStrategy::Isolated, WorkspaceStrategy::Hybrid] {
        assert_eq!(workspace.working_root(strategy, &isolated)?, &worktree_root);
    }
    for (strategy, placement) in [
        (WorkspaceStrategy::Shared, isolated),
        (WorkspaceStrategy::Isolated, shared),
    ] {
        assert_eq!(
            workspace.working_root(strategy, &placement),
            Err(WorkspacePlacementError::StrategyMismatch {
                strategy,
                placement: placement.clone(),
            })
        );
    }
    Ok(())
}

#[test]
fn isolated_placement_cannot_reuse_the_canonical_source_root() -> Result<(), Box<dyn Error>> {
    let source = tempfile::tempdir()?;
    let root = WorkspaceRoot::new(source.path())?;
    let workspace = Workspace::new(WorkspaceId::new("project")?, root.clone());
    let placement = WorkspacePlacement::Isolated {
        root: WorkspaceRoot::new(source.path().join("."))?,
    };

    assert_eq!(
        workspace.working_root(WorkspaceStrategy::Hybrid, &placement),
        Err(WorkspacePlacementError::SameRoot { root })
    );
    Ok(())
}
