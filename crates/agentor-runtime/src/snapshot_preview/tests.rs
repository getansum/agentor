use std::fs;
use std::path::PathBuf;

use agentor_storage::{
    ChangeSetId, FileChange, FileHistoryError, FileHistoryStore, FileVersionStore, HistoryPath,
    HistoryWorkspaceId,
};
use agentor_tools::MutationError;

use super::*;
use crate::tools::HistoryRecording;
use SnapshotTransferMode::{AutoMerge, Strict};
use history::{SnapshotApplyWithHistory, SnapshotApplyWithHistoryError, SnapshotHistoryError};

fn reopened(
    directory: &Path,
) -> Result<crate::file_history::FileHistory, Box<dyn std::error::Error>> {
    crate::file_history::FileHistory::open(
        directory.join("history.sqlite3"),
        directory.join("versions.sqlite3"),
        HistoryWorkspaceId::new("current workspace")?,
    )
}

#[test]
fn restart_between_write_and_ack_recovers_only_confirmed_undo()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::file_history::{HistoryMutation, Reversal};
    use agentor_core::{DeletionPolicy, PermissionMode, PermissionPolicy, WorkspaceTrust};
    const CHILD: &str = "AGENTOR_TEST_SNAPSHOT_ABORT_ROOT";
    let id = ChangeSetId::new("interrupted")?;
    let paths = paths_for(&["a-create", "b-modify", "c-delete", "d-unknown", "e-pending"]);
    let small = "ю".repeat(64 * 1024);
    let medium = "é".repeat(512 * 1024);
    let large = "ю\"\\\n".repeat(2 * 1024 * 1024);
    assert!(large.len() + medium.len() > 9 * 1024 * 1024);
    if let Some(parent) = std::env::var_os(CHILD) {
        let parent = PathBuf::from(parent);
        let root = WorkspaceRoot::new(parent.join("current"))?;
        let workspace = Workspace::new(&root)?;
        let mut history = reopened(&parent)?;
        let mut recording = history.recording(&id);
        let (directory, _lock) = receipts::reserve(&root, &recording)?;
        let pending = std::array::from_fn::<_, 5, _>(|index| SnapshotDifference {
            path: &paths[index],
            transition: match index {
                0 => SnapshotTransition::Create {
                    after: medium.as_bytes(),
                },
                1 => SnapshotTransition::Modify {
                    before: small.as_bytes(),
                    after: large.as_bytes(),
                },
                2 => SnapshotTransition::Delete {
                    before: medium.as_bytes(),
                },
                _ => SnapshotTransition::Create {
                    after: b"published",
                },
            },
        });
        let receipts = receipts::Receipts::prepare(&root, &directory, &pending, &mut recording)?;
        for (index, edit) in pending.into_iter().take(4).enumerate() {
            receipts.start(index)?;
            publish_managed_edit(&workspace, edit)?;
            if index == 3 {
                // No destructors, no history append, and no acknowledgement for this write.
                std::process::exit(73);
            }
            receipts.confirm(index)?;
        }
        return Err("child did not reach the crash boundary".into());
    }
    let trees = Trees::new()?;
    let parent = trees._directory.path();
    fs::write(trees.current.join("b-modify"), &small)?;
    fs::write(trees.current.join("c-delete"), &medium)?;
    // Stage versions different from the eventual worktree, and verify the actual index bytes.
    let git = |args: &[&str]| -> Result<(), Box<dyn std::error::Error>> {
        let result = std::process::Command::new("git")
            .args(args)
            .current_dir(&trees.current)
            .output()?;
        if !result.status.success() {
            return Err(format!("git {args:?}: {result:?}").into());
        }
        Ok(())
    };
    git(&["init", "-q"])?;
    git(&["add", "--", "b-modify", "c-delete"])?;
    let index = trees.current.join(".git/index");
    let original_index = fs::read(&index)?;
    let status = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "snapshot_preview::tests::restart_between_write_and_ack_recovers_only_confirmed_undo",
        ])
        .env(CHILD, parent)
        .status()?;
    assert_eq!(status.code(), Some(73));
    let root = WorkspaceRoot::new(&trees.current)?;
    let workspace = Workspace::new(&root)?;
    let policy = PermissionPolicy::new(
        PermissionMode::ReadWrite,
        DeletionPolicy::Allow,
        WorkspaceTrust::Trusted,
    );
    let assert_published = |created: &str| -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(fs::read_to_string(trees.current.join("a-create"))?, created);
        assert!(fs::read(trees.current.join("b-modify"))? == large.as_bytes());
        assert!(!trees.current.join("c-delete").exists());
        assert_eq!(fs::read(trees.current.join("d-unknown"))?, b"published");
        assert!(!trees.current.join("e-pending").exists());
        assert_eq!(fs::read(&index)?, original_index);
        Ok(())
    };
    assert_published(&medium)?;
    fs::write(trees.current.join("a-create"), "manual")?;
    for _ in 0..2 {
        let mut history = reopened(parent)?;
        let results = history.recover_snapshot_publications(&root)?;
        let [result] = results.as_slice() else {
            return Err("missing recovery".into());
        };
        assert_eq!(result.change_set, id);
        assert_eq!(result.confirmed, paths[..3]);
        assert_eq!(result.unknown_paths, paths[3..4]);
        assert!(matches!(
            history.reverse(Reversal::Undo, &workspace, policy, id.clone(), &paths[0]),
            Err(crate::file_history::ReversalError::Mutation(_))
        ));
        for path in &paths[3..] {
            assert!(
                history
                    .recent_history(&HistoryPath::new(path.as_str())?, 1)?
                    .entries
                    .is_empty()
            );
        }
        assert_published("manual")?;
    }
    fs::write(trees.current.join("a-create"), &medium)?;
    let mut undone = Vec::new();
    for path in &paths[..3] {
        let HistoryMutation::Applied(undo) =
            reopened(parent)?.reverse(Reversal::Undo, &workspace, policy, id.clone(), path)?
        else {
            return Err("expected undo".into());
        };
        undone.push((path, undo));
    }
    assert!(!trees.current.join("a-create").exists());
    assert_eq!(fs::read_to_string(trees.current.join("b-modify"))?, small);
    assert_eq!(fs::read_to_string(trees.current.join("c-delete"))?, medium);
    assert_eq!(fs::read(&index)?, original_index);
    for (path, undo) in undone {
        assert!(matches!(
            reopened(parent)?.reverse(Reversal::Redo, &workspace, policy, undo, path)?,
            HistoryMutation::Applied(_)
        ));
    }
    assert_published(&medium)?;
    Ok(())
}

#[test]
fn failed_ack_reports_unknown_without_journaling_that_path()
-> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    for path in ["a", "b", "c"] {
        trees.modified_file(path)?;
    }
    let snapshots = trees.capture(&["a", "b", "c"])?;
    let plan = prepare_transfer(&snapshots.base, &snapshots.proposed, &trees.current, Strict)?;
    let workspace = Workspace::new(&trees.current)?;
    let mut journal = Journal::open(&trees)?;
    let id = ChangeSetId::new("ack failure")?;
    let directory = workspace.root().join("receipts");
    fs::create_dir(&directory)?;
    let obstruction = directory.join("1.confirmed");
    let error = plan
        .publish_with_workspace_history(
            &workspace,
            || {
                if directory.join("0.confirmed").exists() {
                    fs::create_dir(&obstruction).unwrap();
                }
                true
            },
            journal.recording(&id),
            &directory,
        )
        .unwrap_err();
    assert_eq!(error.confirmed(), paths_for(&["a"]));
    assert_eq!(error.unknown_path(), Some(&SnapshotPath::new("b")?));
    assert_eq!(error.recorded_change_set(), Some(&id));
    fs::remove_dir(obstruction)?;
    drop(journal);
    let mut journal = Journal::open(&trees)?;
    let recovered = recover_receipts(
        &snapshots.current_root,
        &directory,
        journal.recording(&id),
        true,
    )?;
    assert_eq!(recovered.unknown_paths, paths_for(&["b"]));
    assert_eq!(fs::read(trees.current.join("b"))?, b"proposed contents\n");
    assert_eq!(fs::read(trees.current.join("c"))?, b"original contents\r\n");
    Ok(())
}

#[test]
fn corrupt_version_blocks_recovery_and_undo_without_touching_live_text()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::file_history::{Reversal, ReversalError, VersionReadError};
    use agentor_core::{DeletionPolicy, PermissionMode, PermissionPolicy, WorkspaceTrust};
    let trees = Trees::new()?;
    trees.modified_file("a")?;
    let parent = trees._directory.path();
    let root = WorkspaceRoot::new(&trees.current)?;
    let workspace = Workspace::new(&root)?;
    let id = ChangeSetId::new("corrupt")?;
    Journal::open(&trees)?.apply(&trees, &["a"], &id)?;
    // Corrupt the stored payload in place, preserving the referenced ID and size.
    let database = parent.join("versions.sqlite3");
    let mut bytes = fs::read(&database)?;
    let text = b"proposed contents\n";
    let position = bytes
        .windows(text.len())
        .position(|chunk| chunk == text)
        .ok_or("version missing from database")?;
    bytes[position] ^= 1;
    fs::write(database, bytes)?;
    let mut history = reopened(parent)?;
    let error = history.recover_snapshot_publications(&root).unwrap_err();
    assert!(matches!(
        error.downcast_ref::<agentor_storage::FileVersionError>(),
        Some(agentor_storage::FileVersionError::ContentMismatch { .. })
    ));
    let policy = PermissionPolicy::new(
        PermissionMode::ReadWrite,
        DeletionPolicy::Allow,
        WorkspaceTrust::Trusted,
    );
    assert!(matches!(
        history.reverse(
            Reversal::Undo,
            &workspace,
            policy,
            id,
            &SnapshotPath::new("a")?
        ),
        Err(ReversalError::Version(VersionReadError::Load {
            source: agentor_storage::FileVersionError::ContentMismatch { .. },
            ..
        }))
    ));
    assert_eq!(fs::read(trees.current.join("a"))?, text);
    Ok(())
}

#[test]
fn standalone_sqlite_write_failures_before_and_after_publication()
-> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    trees.modified_file("a")?;
    let parent = trees._directory.path();
    let mut journal = Journal::open(&trees)?;
    // A directory in place of the SQLite rollback journal prevents committing
    // changes without relying on platform-specific disk quotas or permissions.
    let versions = parent.join("versions.sqlite3-journal");
    fs::create_dir(&versions)?;
    assert!(matches!(
        journal.apply(&trees, &["a"], &ChangeSetId::new("before")?),
        Err(SnapshotApplyWithHistoryError::Setup(_))
    ));
    assert_eq!(fs::read(trees.current.join("a"))?, b"original contents\r\n");
    fs::remove_dir(versions)?;
    let history = parent.join("history.sqlite3-journal");
    let id = ChangeSetId::new("after")?;
    let snapshots = trees.capture(&["a"])?;
    let plan = prepare_transfer(&snapshots.base, &snapshots.proposed, &trees.current, Strict)?;
    let workspace = Workspace::new(&trees.current)?;
    let (directory, lock) = receipts::reserve(&snapshots.current_root, &journal.recording(&id))?;
    fs::create_dir(&history)?;
    let error = plan
        .publish_with_workspace_history(&workspace, || true, journal.recording(&id), &directory)
        .unwrap_err();
    assert!(matches!(
        error,
        SnapshotApplyWithHistoryError::History { .. }
    ));
    assert_eq!(error.confirmed(), paths_for(&["a"]));
    drop(lock);
    drop(journal);
    fs::remove_dir(history)?;
    fs::write(trees.current.join("a"), "manual")?;
    let results = reopened(parent)?.recover_snapshot_publications(&snapshots.current_root)?;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].confirmed, paths_for(&["a"]));
    assert_eq!(fs::read(trees.current.join("a"))?, b"manual");
    Ok(())
}

#[test]
fn managed_publication_roundtrips_large_escaped_versions() -> Result<(), Box<dyn std::error::Error>>
{
    let trees = Trees::new()?;
    let paths = paths_for(&["a-create", "b-modify", "c-delete"]);
    let small = "x".repeat(128 * 1024);
    let medium = "m".repeat(1024 * 1024);
    let large = "\\\"\n".repeat(3_300_000);
    for tree in [&trees.proposed, &trees.current] {
        fs::write(tree.join("b-modify"), &small)?;
        fs::write(tree.join("c-delete"), &medium)?;
    }
    let index = |args: &[&str]| -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(&trees.current)
            .output()?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
        }
        Ok(output.stdout)
    };
    index(&["init", "-q"])?;
    index(&["add", "--", "b-modify", "c-delete"])?;
    let before_index = index(&["ls-files", "--stage", "-z"])?;
    let baseline = SnapshotBaseline::managed(&trees.proposed, &paths)?;
    fs::write(trees.proposed.join("a-create"), &medium)?;
    fs::write(trees.proposed.join("b-modify"), &large)?;
    fs::remove_file(trees.proposed.join("c-delete"))?;
    let mut journal = Journal::open(&trees)?;
    let mut frozen = baseline.freeze(Vec::new())?;
    frozen.save_versions(&mut journal.versions)?;
    let serialized = serde_json::to_vec(&frozen)?;
    assert!(serialized.len() < 1024);
    let mut frozen: FrozenSnapshot = serde_json::from_slice(&serialized)?;
    frozen.load_versions(&journal.versions)?;
    let workspace = Workspace::new(&trees.current)?;
    let root = WorkspaceRoot::new(&trees.current)?;
    let receipts = root.as_path().join("receipts");
    fs::create_dir(&receipts)?;
    let plan = frozen.prepare(&workspace, Vec::new())?;
    plan.check_current()?;
    let id = ChangeSetId::new("large")?;
    assert_eq!(
        plan.publish_with_workspace_history(
            &workspace,
            || true,
            journal.recording(&id),
            &receipts
        )?
        .confirmed,
        paths
    );
    assert_eq!(fs::read_to_string(trees.current.join("a-create"))?, medium);
    assert_eq!(fs::read_to_string(trees.current.join("b-modify"))?, large);
    assert!(!trees.current.join("c-delete").exists());
    assert_eq!(index(&["ls-files", "--stage", "-z"])?, before_index);
    let rows = journal.history.change_set(&journal.workspace, &id)?;
    assert_eq!(rows.len(), 3);
    let rev = rows[1].change.after().unwrap();
    assert_eq!(
        journal.versions.load(&rev.version)?.as_deref(),
        Some(large.as_bytes())
    );
    drop(journal);
    use crate::file_history::{HistoryMutation, Reversal};
    use agentor_core::{DeletionPolicy, PermissionMode, PermissionPolicy, WorkspaceTrust};
    let policy = PermissionPolicy::new(
        PermissionMode::ReadWrite,
        DeletionPolicy::Allow,
        WorkspaceTrust::Trusted,
    );
    let mut undo_ids = Vec::new();
    for path in &paths {
        let HistoryMutation::Applied(undo) = reopened(trees._directory.path())?.reverse(
            Reversal::Undo,
            &workspace,
            policy,
            id.clone(),
            path,
        )?
        else {
            return Err("expected undo".into());
        };
        undo_ids.push(undo);
    }
    assert!(!trees.current.join("a-create").exists());
    assert_eq!(fs::read_to_string(trees.current.join("b-modify"))?, small);
    assert_eq!(fs::read_to_string(trees.current.join("c-delete"))?, medium);
    assert_eq!(index(&["ls-files", "--stage", "-z"])?, before_index);
    for (path, undo) in paths.iter().zip(undo_ids) {
        reopened(trees._directory.path())?.reverse(
            Reversal::Redo,
            &workspace,
            policy,
            undo,
            path,
        )?;
    }
    assert_eq!(fs::read_to_string(trees.current.join("a-create"))?, medium);
    assert_eq!(fs::read_to_string(trees.current.join("b-modify"))?, large);
    assert!(!trees.current.join("c-delete").exists());
    assert_eq!(index(&["ls-files", "--stage", "-z"])?, before_index);
    Ok(())
}

#[test]
fn recovers_large_acknowledged_prefix_without_assuming_started_write_completed()
-> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    let workspace = Workspace::new(&trees.current)?;
    let root = WorkspaceRoot::new(&trees.current)?;
    let directory = root.as_path().join("receipts");
    fs::create_dir(&directory)?;
    let paths = paths_for(&["a", "b", "c"]);
    let bytes = "\\\"Ю\n".repeat(250_000);
    let pending = paths
        .iter()
        .map(|path| SnapshotDifference {
            path,
            transition: SnapshotTransition::Create {
                after: bytes.as_bytes(),
            },
        })
        .collect::<Vec<_>>();
    let id = ChangeSetId::new("crash")?;
    {
        let mut journal = Journal::open(&trees)?;
        let receipts =
            receipts::Receipts::prepare(&root, &directory, &pending, &mut journal.recording(&id))?;
        receipts.start(0)?;
        publish_managed_edit(&workspace, pending[0])?;
        receipts.confirm(0)?;
        receipts.start(1)?;
        publish_managed_edit(&workspace, pending[1])?;
        // Simulate failure between the second filesystem write and acknowledgement.
    }
    fs::write(trees.current.join("a"), "manual")?;
    let mut journal = Journal::open(&trees)?;
    let recovered = recover_receipts(&root, &directory, journal.recording(&id), false)?;
    assert_eq!(recovered.unknown_paths, paths_for(&["b"]));
    let rows = journal.history.change_set(&journal.workspace, &id)?;
    assert_eq!(rows.len(), 1);
    let rev = rows[0].change.after().unwrap();
    assert_eq!(
        journal.versions.load(&rev.version)?.as_deref(),
        Some(bytes.as_bytes())
    );
    assert_eq!(fs::read_to_string(trees.current.join("a"))?, "manual");
    assert_eq!(fs::read_to_string(trees.current.join("b"))?, bytes);
    assert!(!trees.current.join("c").exists());

    fs::remove_file(directory.join("1.started"))?;
    let recovered = recover_receipts(&root, &directory, journal.recording(&id), true)?;
    assert_eq!(recovered.unknown_paths, paths_for(&["b"]));
    fs::remove_file(directory.join("0.confirmed"))?;
    let error = recover_receipts(&root, &directory, journal.recording(&id), true)
        .err()
        .ok_or("accepted history without corresponding confirmation")?;
    assert!(error.to_string().contains("does not match"), "{error}");
    fs::remove_file(directory.join("manifest.json"))?;
    let error = recover_receipts(&root, &directory, journal.recording(&id), true)
        .err()
        .ok_or("accepted markers without a manifest")?;
    assert!(error.to_string().contains("manifest is missing"), "{error}");
    assert_eq!(fs::read_to_string(trees.current.join("a"))?, "manual");
    Ok(())
}

#[test]
fn legacy_recovery_rejects_a_gap_without_recording_a_partial_history()
-> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    let root = WorkspaceRoot::new(&trees.current)?;
    let directory = root.as_path().join("receipts");
    fs::create_dir(&directory)?;
    for (index, path) in [(0, "first"), (2, "third")] {
        let receipt = serde_json::json!({"path": path, "before": null, "after": [65]});
        fs::write(directory.join(format!("{index}.json")), receipt.to_string())?;
    }
    let mut journal = Journal::open(&trees)?;
    let id = ChangeSetId::new("legacy gap")?;
    let error = recover_receipts(&root, &directory, journal.recording(&id), false)
        .err()
        .ok_or("accepted a gap in the legacy receipts")?;
    assert!(error.to_string().contains("complete prefix"), "{error}");
    assert!(
        journal
            .history
            .change_set(&journal.workspace, &id)?
            .is_empty()
    );
    assert!(!trees.current.join("first").exists());
    Ok(())
}

#[test]
fn recovery_preparation_failure_leaves_workspace_untouched()
-> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    let path = SnapshotPath::new("file")?;
    fs::write(trees.current.join("file"), "before")?;
    let root = WorkspaceRoot::new(&trees.current)?;
    let workspace = Workspace::new(&root)?;
    let directory = root.as_path().join("receipts");
    fs::create_dir(&directory)?;
    // Fail after the first pending marker is allocated, before installing the manifest.
    let obstruction = directory.join("1.pending");
    fs::create_dir(&obstruction)?;
    let plan = PreparedSnapshotTransfer {
        current_root: root.clone(),
        edits: vec![
            PendingModification {
                path,
                before: Some(b"before".to_vec()),
                after: Some(b"after".to_vec()),
            },
            PendingModification {
                path: SnapshotPath::new("second")?,
                before: None,
                after: Some(b"created".to_vec()),
            },
        ],
    };
    let mut journal = Journal::open(&trees)?;
    let id = ChangeSetId::new("setup failure")?;
    assert!(matches!(
        plan.publish_with_workspace_history(
            &workspace,
            || true,
            journal.recording(&id),
            &directory
        ),
        Err(SnapshotApplyWithHistoryError::Setup(_))
    ));
    assert!(directory.join("0.pending").is_file());
    assert!(!directory.join("manifest.json").exists());
    fs::remove_dir(obstruction)?;
    drop(journal);
    let mut journal = Journal::open(&trees)?;
    let recovered = recover_receipts(&root, &directory, journal.recording(&id), false)?;
    assert!(recovered.confirmed.is_empty() && recovered.unknown_paths.is_empty());
    // A legacy acknowledgement in the same directory no longer proves failed setup.
    fs::write(
        directory.join("0.json"),
        r#"{"path":"file","before":null,"after":[65]}"#,
    )?;
    let error = recover_receipts(&root, &directory, journal.recording(&id), false)
        .err()
        .ok_or("accepted mixed publication receipts without a manifest")?;
    assert!(error.to_string().contains("mixed legacy"), "{error}");
    assert_eq!(fs::read_to_string(trees.current.join("file"))?, "before");
    assert!(!trees.current.join("second").exists());
    assert!(
        journal
            .history
            .change_set(&journal.workspace, &id)?
            .is_empty()
    );
    Ok(())
}

struct Trees {
    _directory: tempfile::TempDir,
    base: PathBuf,
    proposed: PathBuf,
    current: PathBuf,
}

impl Trees {
    fn new() -> std::io::Result<Self> {
        let directory = tempfile::tempdir()?;
        let base = directory.path().join("base");
        let proposed = directory.path().join("proposed");
        let current = directory.path().join("current");
        for tree in [&base, &proposed, &current] {
            fs::create_dir(tree)?;
        }
        Ok(Self {
            _directory: directory,
            base,
            proposed,
            current,
        })
    }

    fn check(&self, paths: &[&str]) -> Result<SnapshotPreview, SnapshotPreviewError> {
        check(
            &self.base,
            &self.proposed,
            &self.current,
            paths_for(paths),
            Strict,
        )
    }

    fn check_publication(&self, paths: &[&str]) -> Result<usize, SnapshotCheckError> {
        check_publication(&self.base, &self.proposed, &self.current, paths_for(paths))
    }

    fn apply(&self, paths: &[&str]) -> Result<Vec<SnapshotPath>, SnapshotApplyError> {
        apply(
            &self.base,
            &self.proposed,
            &self.current,
            paths_for(paths),
            Strict,
        )
    }

    fn capture(&self, paths: &[&str]) -> Result<TransferSnapshots, SnapshotPreviewError> {
        TransferSnapshots::capture(&self.base, &self.proposed, &self.current, &paths_for(paths))
    }

    fn modified_file(&self, path: &str) -> io::Result<()> {
        fs::write(self.base.join(path), b"original contents\r\n")?;
        fs::write(self.current.join(path), b"original contents\r\n")?;
        fs::write(self.proposed.join(path), b"proposed contents\n")
    }
}

fn paths_for(paths: &[&str]) -> Vec<SnapshotPath> {
    paths
        .iter()
        .map(|path| SnapshotPath::new(path).unwrap())
        .collect()
}

struct Journal {
    history: FileHistoryStore,
    versions: FileVersionStore,
    workspace: HistoryWorkspaceId,
}

impl Journal {
    fn open(trees: &Trees) -> Result<Self, Box<dyn std::error::Error>> {
        Ok(Self {
            history: FileHistoryStore::open(trees._directory.path().join("history.sqlite3"))?,
            versions: FileVersionStore::open(trees._directory.path().join("versions.sqlite3"))?,
            workspace: HistoryWorkspaceId::new("current workspace")?,
        })
    }

    fn recording<'a>(&'a mut self, change_set: &'a ChangeSetId) -> HistoryRecording<'a> {
        HistoryRecording {
            history: &mut self.history,
            versions: &mut self.versions,
            workspace: &self.workspace,
            change_set,
        }
    }

    fn apply(
        &mut self,
        trees: &Trees,
        paths: &[&str],
        change_set: &ChangeSetId,
    ) -> Result<SnapshotApplyWithHistory, SnapshotApplyWithHistoryError> {
        history::apply_with_history(
            &trees.base,
            &trees.proposed,
            &trees.current,
            paths_for(paths),
            Strict,
            self.recording(change_set),
        )
    }
}

#[test]
fn returns_only_pending_changes_in_path_order() -> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    let created = "a new\u{202e}.bin";
    fs::write(trees.proposed.join(created), b"\0private bytes\xff")?;
    for tree in [&trees.base, &trees.current] {
        fs::write(tree.join("b"), b"before")?;
        fs::write(tree.join("c"), b"delete me")?;
    }
    fs::write(trees.proposed.join("b"), b"after")?;
    for tree in [&trees.proposed, &trees.current] {
        fs::write(tree.join("applied"), b"already applied")?;
    }
    fs::write(trees.current.join("unaffected"), b"current-only change")?;
    fs::create_dir(trees.proposed.join("not-listed"))?;

    let summary = trees.check(&["c", "applied", "unaffected", "b", created])?;
    assert_eq!(
        summary.changes(),
        [
            (SnapshotPath::new(created)?, ChangeKind::Create),
            (SnapshotPath::new("b")?, ChangeKind::Modify),
            (SnapshotPath::new("c")?, ChangeKind::Delete),
        ]
    );
    assert!(!trees.current.join(created).exists());
    assert_eq!(fs::read(trees.current.join("b"))?, b"before");
    assert_eq!(fs::read(trees.current.join("c"))?, b"delete me");

    assert!(
        trees
            .check(&["applied", "unaffected"])?
            .changes()
            .is_empty()
    );
    Ok(())
}

#[test]
fn reports_a_strict_conflict_in_current() -> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    fs::write(trees.proposed.join("a"), b"pending creation")?;
    fs::write(trees.base.join("b"), b"before")?;
    fs::write(trees.proposed.join("b"), b"after")?;
    fs::write(trees.current.join("b"), b"diverged")?;

    assert!(matches!(
        trees.check(&["b", "a"]),
        Err(SnapshotPreviewError::Transfer(StrictTransferError::Conflict { path }))
            if path.as_str() == "b"
    ));
    assert!(!trees.current.join("a").exists());
    assert_eq!(fs::read(trees.current.join("b"))?, b"diverged");
    Ok(())
}

#[test]
fn publication_check_counts_only_pending_modifications_without_writing()
-> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    trees.modified_file("pending")?;
    for tree in [&trees.proposed, &trees.current] {
        fs::write(tree.join("already-created"), b"\0\xff")?;
    }

    assert_eq!(trees.check_publication(&["pending", "already-created"])?, 1);
    assert_eq!(trees.check_publication(&["already-created"])?, 0);
    assert_eq!(
        fs::read(trees.current.join("pending"))?,
        b"original contents\r\n"
    );
    Ok(())
}

#[test]
fn publication_check_distinguishes_unsupported_changes() -> Result<(), Box<dyn std::error::Error>> {
    use SnapshotPublicationPreflightError::{Create, Delete, InvalidModify};

    let trees = Trees::new()?;
    fs::write(trees.proposed.join("added"), b"new")?;
    for tree in [&trees.base, &trees.current] {
        fs::write(tree.join("removed"), b"old")?;
        fs::write(tree.join("binary"), b"old")?;
    }
    fs::write(trees.proposed.join("binary"), b"with\0nul")?;

    assert!(matches!(
        trees.check_publication(&["added"]),
        Err(SnapshotCheckError::Publication(Create { path })) if path.as_str() == "added"
    ));
    assert!(matches!(
        trees.check_publication(&["removed"]),
        Err(SnapshotCheckError::Publication(Delete { path })) if path.as_str() == "removed"
    ));
    assert!(matches!(
        trees.check_publication(&["binary"]),
        Err(SnapshotCheckError::Publication(InvalidModify {
            path,
            reason: SnapshotPublicationError::InvalidText(_),
        })) if path.as_str() == "binary"
    ));
    Ok(())
}

#[test]
fn startup_publication_check_rejects_checkout_drift_on_an_unchanged_source_path()
-> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    trees.modified_file("pending")?;
    for tree in [&trees.base, &trees.proposed] {
        fs::write(tree.join("unchanged"), b"shared contents")?;
    }
    fs::write(trees.current.join("unchanged"), b"checkout drift")?;

    let paths = ["unchanged", "pending"];
    let startup_check = || {
        check_startup_publication(
            &trees.base,
            &trees.proposed,
            &trees.current,
            paths_for(&paths),
        )
    };
    assert_eq!(trees.check_publication(&paths)?, 1);
    assert!(matches!(
        startup_check(),
        Err(SnapshotCheckError::Transfer(SnapshotPreviewError::Transfer(
            StrictTransferError::Conflict { path }
        ))) if path.as_str() == "unchanged"
    ));
    assert_eq!(
        fs::read(trees.current.join("unchanged"))?,
        b"checkout drift"
    );

    fs::write(trees.current.join("unchanged"), b"shared contents")?;
    assert_eq!(startup_check()?, 1);
    assert_eq!(
        fs::read(trees.current.join("pending"))?,
        b"original contents\r\n"
    );

    fs::write(trees.proposed.join("pending"), b"with\0nul")?;
    assert!(matches!(
        startup_check(),
        Err(SnapshotCheckError::Publication(SnapshotPublicationPreflightError::InvalidModify {
            path,
            reason: SnapshotPublicationError::InvalidText(_),
        })) if path.as_str() == "pending"
    ));
    assert_eq!(
        fs::read(trees.current.join("pending"))?,
        b"original contents\r\n"
    );
    Ok(())
}

#[test]
fn rejects_empty_input_before_resolving_roots_and_labels_root_errors()
-> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    let missing = trees.base.join("missing");
    assert!(matches!(
        check(&missing, &missing, &missing, vec![], Strict),
        Err(SnapshotPreviewError::NoPaths)
    ));
    for (base, proposed, current, expected) in [
        (
            &missing,
            &trees.proposed,
            &trees.current,
            SnapshotTree::Base,
        ),
        (
            &trees.base,
            &missing,
            &trees.current,
            SnapshotTree::Proposed,
        ),
        (
            &trees.base,
            &trees.proposed,
            &missing,
            SnapshotTree::Current,
        ),
    ] {
        assert!(matches!(
            check(base, proposed, current, vec![SnapshotPath::new("file")?], Strict),
            Err(SnapshotPreviewError::Root { tree, source: WorkspaceRootError::Inspect { .. } })
                if tree == expected
        ));
    }
    Ok(())
}

#[test]
fn enforces_a_separate_aggregate_budget_per_tree() -> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    let half = vec![0; MAX_SNAPSHOT_BYTES / 2];
    for tree in [&trees.base, &trees.proposed, &trees.current] {
        fs::write(tree.join("a"), &half)?;
        fs::write(tree.join("b"), &half)?;
    }
    assert!(trees.check(&["b", "a"])?.changes().is_empty());

    let over = vec![0; half.len() + 1];
    for (root, expected) in [
        (&trees.base, SnapshotTree::Base),
        (&trees.proposed, SnapshotTree::Proposed),
        (&trees.current, SnapshotTree::Current),
    ] {
        fs::write(root.join("b"), &over)?;
        assert!(matches!(
            trees.check(&["b", "a"]),
            Err(SnapshotPreviewError::Capture {
                tree,
                source: SnapshotCaptureError::TooLarge { path, max_bytes: MAX_SNAPSHOT_BYTES },
            }) if tree == expected && path.as_str() == "b"
        ));
        fs::write(root.join("b"), &half)?;
    }
    Ok(())
}

#[test]
fn applies_pending_modifications_to_current_and_can_be_retried()
-> Result<(), Box<dyn std::error::Error>> {
    let mut trees = Trees::new()?;
    trees.current.push(".");
    for path in ["z", "a file", "applied"] {
        trees.modified_file(path)?;
    }
    fs::write(trees.current.join("applied"), b"proposed contents\n")?;
    fs::write(trees.current.join("unrelated"), b"local contents")?;

    let paths = ["z", "applied", "unrelated", "a file"];
    assert_eq!(trees.apply(&paths)?, paths_for(&["a file", "z"]));
    for path in ["a file", "z"] {
        assert_eq!(fs::read(trees.current.join(path))?, b"proposed contents\n");
        assert_eq!(fs::read(trees.base.join(path))?, b"original contents\r\n");
        assert_eq!(fs::read(trees.proposed.join(path))?, b"proposed contents\n");
    }
    assert_eq!(
        fs::read(trees.current.join("unrelated"))?,
        b"local contents"
    );
    assert!(trees.apply(&paths)?.is_empty());
    Ok(())
}

#[test]
fn apply_refuses_conflicts_before_writing() -> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    trees.modified_file("a")?;
    trees.modified_file("z")?;
    fs::write(trees.current.join("z"), b"conflicting contents")?;

    assert!(matches!(
        trees.apply(&["z", "a"]),
        Err(SnapshotApplyError::Preflight(SnapshotPreviewError::Transfer(
            StrictTransferError::Conflict { path }
        ))) if path.as_str() == "z"
    ));
    assert_eq!(fs::read(trees.current.join("a"))?, b"original contents\r\n");
    Ok(())
}

#[test]
fn apply_validates_every_pending_change_before_writing() -> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    trees.modified_file("a")?;
    fs::write(trees.proposed.join("z"), b"pending creation")?;
    assert!(matches!(
        trees.apply(&["z", "a"]),
        Err(SnapshotApplyError::InvalidChange {
            path,
            reason: SnapshotPublicationError::UnsupportedTransition,
        }) if path.as_str() == "z"
    ));
    assert!(!trees.current.join("z").exists());

    trees.modified_file("z")?;
    fs::write(trees.proposed.join("z"), b"binary\0contents")?;
    assert!(matches!(
        trees.apply(&["a", "z"]),
        Err(SnapshotApplyError::InvalidChange {
            path,
            reason: SnapshotPublicationError::InvalidText(_),
        }) if path.as_str() == "z"
    ));
    assert_eq!(fs::read(trees.current.join("a"))?, b"original contents\r\n");
    Ok(())
}

#[test]
fn auto_merge_previews_and_applies_independent_late_changes()
-> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    let base = b"old title\r\nunchanged\r\nold footer\r\n";
    let proposed = b"new title\r\nunchanged\r\nold footer\r\n";
    let current = b"old title\r\nunchanged\r\nlocal footer";
    let merged = b"new title\r\nunchanged\r\nlocal footer";
    for path in ["a", "b"] {
        fs::write(trees.base.join(path), base)?;
        fs::write(trees.proposed.join(path), proposed)?;
        fs::write(trees.current.join(path), current)?;
    }

    let summary = check(
        &trees.base,
        &trees.proposed,
        &trees.current,
        paths_for(&["b", "a"]),
        AutoMerge,
    )?;
    assert_eq!(
        summary.changes(),
        [
            (SnapshotPath::new("a")?, ChangeKind::Modify),
            (SnapshotPath::new("b")?, ChangeKind::Modify),
        ]
    );
    assert_eq!(fs::read(trees.current.join("a"))?, current);
    assert_eq!(fs::read(trees.current.join("b"))?, current);

    let apply_a = || {
        apply(
            &trees.base,
            &trees.proposed,
            &trees.current,
            paths_for(&["a"]),
            AutoMerge,
        )
    };
    assert_eq!(apply_a()?, paths_for(&["a"]));
    assert_eq!(fs::read(trees.current.join("a"))?, merged);
    assert!(apply_a()?.is_empty());

    let mut journal = Journal::open(&trees)?;
    let id = ChangeSetId::new("merged transfer")?;
    let result = history::apply_with_history(
        &trees.base,
        &trees.proposed,
        &trees.current,
        paths_for(&["b", "a"]),
        AutoMerge,
        journal.recording(&id),
    )?;
    assert_eq!(result.confirmed, paths_for(&["b"]));
    assert_eq!(result.recorded_change_set.as_ref(), Some(&id));
    assert_eq!(fs::read(trees.current.join("b"))?, merged);
    let entries = journal.history.change_set(&journal.workspace, &id)?;
    let [entry] = entries.as_slice() else {
        panic!("expected one confirmed entry");
    };
    let FileChange::Modified { before, after } = &entry.change else {
        panic!("expected a modification");
    };
    assert_eq!(before.path.as_str(), "b");
    assert_eq!(
        journal.versions.load(&before.version)?.as_deref(),
        Some(current.as_slice())
    );
    assert_eq!(
        journal.versions.load(&after.version)?.as_deref(),
        Some(merged.as_slice())
    );
    Ok(())
}

#[test]
fn auto_merge_reports_conflicts_before_publishing_any_change()
-> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    trees.modified_file("a")?;
    trees.modified_file("z")?;
    let conflict = b"late conflicting contents\r\n";
    fs::write(trees.current.join("z"), conflict)?;
    let paths = || paths_for(&["z", "a"]);

    assert!(matches!(
        check(&trees.base, &trees.proposed, &trees.current, paths(), AutoMerge),
        Err(SnapshotPreviewError::AutoMerge(SnapshotAutoMergeError::Conflict { path, .. }))
            if path.as_str() == "z"
    ));
    assert!(matches!(
        apply(&trees.base, &trees.proposed, &trees.current, paths(), AutoMerge),
        Err(SnapshotApplyError::Preflight(SnapshotPreviewError::AutoMerge(
            SnapshotAutoMergeError::Conflict { path, .. }
        ))) if path.as_str() == "z"
    ));
    assert_eq!(fs::read(trees.current.join("a"))?, b"original contents\r\n");
    assert_eq!(fs::read(trees.current.join("z"))?, conflict);
    Ok(())
}

#[test]
fn prepares_an_agents_delta_and_records_the_actual_destination_versions()
-> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    let initial = b"local title\nold middle\nunchanged\nold footer\n";
    let agent = b"local title\nagent middle\nunchanged\nold footer\n";
    let destination = b"local title\nold middle\nunchanged\nIDE footer\n";
    let merged = b"local title\nagent middle\nunchanged\nIDE footer\n";
    fs::write(trees.proposed.join("file"), initial)?;
    fs::write(trees.proposed.join("untouched"), b"initial")?;
    let baseline = SnapshotBaseline::capture(&trees.proposed, &paths_for(&["untouched", "file"]))?;
    fs::write(trees.proposed.join("file"), agent)?;
    fs::write(trees.current.join("file"), destination)?;
    fs::write(trees.current.join("untouched"), b"IDE change")?;

    assert!(matches!(
        baseline.prepare(&trees.current, Strict),
        Err(SnapshotApplyError::Preflight(SnapshotPreviewError::Transfer(
            StrictTransferError::Conflict { path }
        ))) if path.as_str() == "file"
    ));
    let plan = baseline.prepare(&trees.current, AutoMerge)?;
    assert_eq!(
        plan.paths().cloned().collect::<Vec<_>>(),
        paths_for(&["file"])
    );
    assert_eq!(fs::read(trees.current.join("file"))?, destination);
    fs::write(trees.proposed.join("file"), b"changed after prepare")?;

    let mut journal = Journal::open(&trees)?;
    let id = ChangeSetId::new("agent task")?;
    let result = plan.publish_with_history(journal.recording(&id))?;
    assert_eq!(result.confirmed, paths_for(&["file"]));
    assert_eq!(result.recorded_change_set, Some(id.clone()));
    assert_eq!(fs::read(trees.current.join("file"))?, merged);
    assert_eq!(fs::read(trees.current.join("untouched"))?, b"IDE change");
    let entries = journal.history.change_set(&journal.workspace, &id)?;
    let [entry] = entries.as_slice() else {
        panic!("expected one change for the task");
    };
    let FileChange::Modified { before, after } = &entry.change else {
        panic!("expected a modification");
    };
    assert_eq!(
        journal.versions.load(&before.version)?.as_deref(),
        Some(destination.as_slice())
    );
    assert_eq!(
        journal.versions.load(&after.version)?.as_deref(),
        Some(merged.as_slice())
    );

    fs::write(trees.proposed.join("file"), agent)?;
    let retry_id = ChangeSetId::new("retry agent task")?;
    let result = baseline
        .prepare(&trees.current, AutoMerge)?
        .publish_with_history(journal.recording(&retry_id))?;
    assert!(result.confirmed.is_empty());
    assert_eq!(result.recorded_change_set, None);
    assert!(
        journal
            .history
            .change_set(&journal.workspace, &retry_id)?
            .is_empty()
    );
    Ok(())
}

#[test]
fn prepared_transfer_stops_at_late_destination_drift_and_retries_from_baseline()
-> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    let paths = paths_for(&["z", "b", "a"]);
    for path in &paths {
        for root in [&trees.proposed, &trees.current] {
            fs::write(root.join(path.as_path()), b"baseline")?;
        }
    }
    let baseline = SnapshotBaseline::capture(&trees.proposed, &paths)?;
    for path in &paths {
        fs::write(trees.proposed.join(path.as_path()), b"agent")?;
    }

    let plan = baseline.prepare(&trees.current, Strict)?;
    fs::write(trees.current.join("b"), b"late IDE change")?;
    let mut journal = Journal::open(&trees)?;
    let id = ChangeSetId::new("partially published agent task")?;
    assert!(matches!(
        plan.publish_with_history(journal.recording(&id)),
        Err(SnapshotApplyWithHistoryError::Apply {
            source: SnapshotApplyError::Publication {
                confirmed, path, reason: SnapshotPublicationError::Mutation(MutationError::StaleRead), ..
            },
            recorded_change_set: Some(recorded),
        }) if confirmed == paths_for(&["a"]) && path.as_str() == "b" && recorded == id
    ));
    assert_eq!(
        journal.history.change_set(&journal.workspace, &id)?.len(),
        1
    );
    assert_eq!(fs::read(trees.current.join("b"))?, b"late IDE change");
    assert_eq!(fs::read(trees.current.join("z"))?, b"baseline");
    fs::write(trees.current.join("b"), b"baseline")?;
    assert_eq!(
        baseline.prepare(&trees.current, Strict)?.publish()?,
        paths_for(&["b", "z"])
    );
    Ok(())
}

#[test]
fn baseline_prepare_rejects_unsupported_transitions_before_publication()
-> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    for root in [&trees.proposed, &trees.current] {
        fs::write(root.join("a"), b"initial")?;
        fs::write(root.join("delete"), b"initial")?;
    }
    let baseline =
        SnapshotBaseline::capture(&trees.proposed, &paths_for(&["delete", "create", "a"]))?;
    fs::write(trees.proposed.join("a"), b"agent")?;
    fs::write(trees.proposed.join("create"), b"new file")?;
    fs::remove_file(trees.proposed.join("delete"))?;
    let rejected_transition = |path| {
        assert!(matches!(
            baseline.prepare(&trees.current, Strict),
            Err(SnapshotApplyError::InvalidChange {
                path: rejected,
                reason: SnapshotPublicationError::UnsupportedTransition,
            }) if rejected.as_str() == path
        ));
    };
    rejected_transition("create");
    assert!(!trees.current.join("create").exists());
    fs::write(trees.current.join("create"), b"new file")?;
    rejected_transition("delete");
    assert_eq!(fs::read(trees.current.join("a"))?, b"initial");
    assert_eq!(fs::read(trees.current.join("delete"))?, b"initial");
    Ok(())
}

#[test]
fn reports_only_the_confirmed_prefix_on_publication_failure()
-> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    for path in ["a", "b", "c", "z"] {
        trees.modified_file(path)?;
    }
    let snapshots = trees.capture(&["z", "c", "b", "a"])?;
    fs::write(trees.current.join("c"), b"changed after capture")?;

    let error = snapshots.publish(Strict)?.into_result().unwrap_err();
    assert!(!format!("{error:?}").contains("contents"));
    assert!(matches!(
        error,
        SnapshotApplyError::Publication {
            confirmed,
            path,
            reason: SnapshotPublicationError::Mutation(MutationError::StaleRead),
            ..
        } if confirmed == paths_for(&["a", "b"]) && path.as_str() == "c"
    ));
    for path in ["a", "b"] {
        assert_eq!(fs::read(trees.current.join(path))?, b"proposed contents\n");
    }
    assert_eq!(fs::read(trees.current.join("c"))?, b"changed after capture");
    assert_eq!(fs::read(trees.current.join("z"))?, b"original contents\r\n");

    fs::write(trees.current.join("c"), b"original contents\r\n")?;
    assert_eq!(trees.apply(&["z", "c", "b", "a"])?, paths_for(&["c", "z"]));
    Ok(())
}

#[test]
fn records_exact_confirmed_versions_in_one_change_set() -> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    let mut journal = Journal::open(&trees)?;
    let id = ChangeSetId::new("transfer")?;
    for path in ["a", "applied"] {
        trees.modified_file(path)?;
    }
    for tree in [&trees.base, &trees.proposed, &trees.current] {
        fs::create_dir(tree.join("dir"))?;
    }
    let before = b"\xef\xbb\xbfbefore\r\n";
    let after = b"\xef\xbb\xbfafter";
    fs::write(trees.base.join("dir/z"), before)?;
    fs::write(trees.current.join("dir/z"), before)?;
    fs::write(trees.proposed.join("dir/z"), after)?;
    fs::write(trees.current.join("applied"), b"proposed contents\n")?;

    let paths = ["dir/z", "applied", "a"];
    let result = journal.apply(&trees, &paths, &id)?;
    assert_eq!(result.confirmed, paths_for(&["a", "dir/z"]));
    assert_eq!(result.recorded_change_set.as_ref(), Some(&id));

    let retry_id = ChangeSetId::new("retry")?;
    let retry = journal.apply(&trees, &paths, &retry_id)?;
    assert!(retry.confirmed.is_empty());
    assert_eq!(retry.recorded_change_set, None);
    drop(journal);

    let journal = Journal::open(&trees)?;
    let entries = journal.history.change_set(&journal.workspace, &id)?;
    assert_eq!(entries.len(), 2);
    for (entry, (path, old, new)) in entries.iter().zip([
        (
            "a",
            b"original contents\r\n".as_slice(),
            b"proposed contents\n".as_slice(),
        ),
        ("dir/z", before.as_slice(), after.as_slice()),
    ]) {
        assert_eq!(entry.change_set_id, id);
        assert_eq!(entry.workspace, journal.workspace);
        let FileChange::Modified { before, after } = &entry.change else {
            panic!("expected a modification");
        };
        assert_eq!(before.path.as_str(), path);
        assert_eq!(after.path, before.path);
        assert_eq!(
            journal.versions.load(&before.version)?.as_deref(),
            Some(old)
        );
        assert_eq!(journal.versions.load(&after.version)?.as_deref(), Some(new));
        assert_eq!(fs::read(trees.current.join(path))?, new);
    }
    assert!(
        journal
            .history
            .change_set(&journal.workspace, &retry_id)?
            .is_empty()
    );
    assert!(
        journal
            .history
            .history(&journal.workspace, &HistoryPath::new("applied")?)?
            .is_empty()
    );
    assert!(
        journal
            .history
            .change_set(&HistoryWorkspaceId::new("other workspace")?, &id)?
            .is_empty()
    );
    Ok(())
}

#[test]
fn records_a_partial_publication_but_not_a_failure_before_confirmation()
-> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    let mut journal = Journal::open(&trees)?;
    let id = ChangeSetId::new("partial")?;
    for path in ["a", "b", "z"] {
        trees.modified_file(path)?;
    }
    let snapshots = trees.capture(&["z", "b", "a"])?;
    fs::write(trees.current.join("b"), b"changed after capture")?;

    assert!(matches!(
        history::publish(&snapshots, Strict, journal.recording(&id)),
        Err(SnapshotApplyWithHistoryError::Apply {
            source: SnapshotApplyError::Publication {
                confirmed, path, reason: SnapshotPublicationError::Mutation(MutationError::StaleRead), ..
            },
            recorded_change_set: Some(recorded),
        }) if confirmed == paths_for(&["a"]) && path.as_str() == "b" && recorded == id
    ));
    let entries = journal.history.change_set(&journal.workspace, &id)?;
    assert_eq!(entries.len(), 1);
    let FileChange::Modified { before, after } = &entries[0].change else {
        panic!("expected a modification");
    };
    assert_eq!(before.path.as_str(), "a");
    assert_eq!(after.path, before.path);
    assert_eq!(
        journal.versions.load(&before.version)?.as_deref(),
        Some(b"original contents\r\n".as_slice())
    );
    assert_eq!(
        journal.versions.load(&after.version)?.as_deref(),
        Some(b"proposed contents\n".as_slice())
    );
    assert_eq!(fs::read(trees.current.join("b"))?, b"changed after capture");
    assert_eq!(fs::read(trees.current.join("z"))?, b"original contents\r\n");

    let fresh = ChangeSetId::new("fresh attempt")?;
    assert!(matches!(
        history::publish(&snapshots, Strict, journal.recording(&fresh)),
        Err(SnapshotApplyWithHistoryError::Apply {
            source: SnapshotApplyError::Publication { confirmed, path, outcome_unknown: false, .. },
            recorded_change_set: None,
        }) if confirmed.is_empty() && path.as_str() == "a"
    ));
    assert_eq!(
        journal.history.change_set(&journal.workspace, &id)?,
        entries
    );
    Ok(())
}

#[test]
fn journal_failure_preserves_complete_and_partial_publication_results()
-> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    let mut journal = Journal::open(&trees)?;
    let id = ChangeSetId::new("already in use")?;
    for path in ["seed", "a", "b", "z"] {
        trees.modified_file(path)?;
    }
    journal.apply(&trees, &["seed"], &id)?;
    let existing = journal.history.change_set(&journal.workspace, &id)?;

    assert!(matches!(
        journal.apply(&trees, &["a"], &id),
        Err(SnapshotApplyWithHistoryError::Setup(_))
    ));
    assert_eq!(fs::read(trees.current.join("a"))?, b"original contents\r\n");
    // Bypass the standalone reservation to inject an append failure after
    // preflight, as if another connection had claimed the ID in the meantime.
    let workspace = Workspace::new(&trees.current)?;
    let snapshots = trees.capture(&["a", "b", "z"])?;
    let plan = prepare_transfer(&snapshots.base, &snapshots.proposed, &trees.current, Strict)?;
    let first = workspace.root().join("first");
    fs::create_dir(&first)?;
    fs::write(trees.current.join("b"), b"changed after capture")?;
    let error = plan
        .publish_with_workspace_history(&workspace, || true, journal.recording(&id), &first)
        .unwrap_err();
    assert_eq!(error.confirmed(), paths_for(&["a"]));
    assert!(error.recorded_change_set().is_none());
    assert!(error.publication_stop().is_some());
    assert!(matches!(
        error,
        SnapshotApplyWithHistoryError::History {
            change_set,
            publication: Err(SnapshotApplyError::Publication {
                confirmed, path, reason: SnapshotPublicationError::Mutation(MutationError::StaleRead), ..
            }),
            source,
        } if change_set == id && confirmed == paths_for(&["a"]) && path.as_str() == "b"
            && matches!(*source, SnapshotHistoryError::Journal(FileHistoryError::DuplicateChangeSet))
    ));
    assert_eq!(fs::read(trees.current.join("a"))?, b"proposed contents\n");
    assert_eq!(fs::read(trees.current.join("b"))?, b"changed after capture");
    assert_eq!(fs::read(trees.current.join("z"))?, b"original contents\r\n");

    let second = workspace.root().join("second");
    fs::create_dir(&second)?;
    let snapshots = trees.capture(&["z"])?;
    let plan = prepare_transfer(&snapshots.base, &snapshots.proposed, &trees.current, Strict)?;
    assert!(matches!(
        plan.publish_with_workspace_history(&workspace, || true, journal.recording(&id), &second),
        Err(SnapshotApplyWithHistoryError::History {
            change_set,
            publication: Ok(confirmed),
            source,
        }) if change_set == id && confirmed == paths_for(&["z"])
            && matches!(*source, SnapshotHistoryError::Journal(FileHistoryError::DuplicateChangeSet))
    ));
    assert_eq!(fs::read(trees.current.join("z"))?, b"proposed contents\n");
    let retry = journal.apply(&trees, &["a", "z"], &id)?;
    assert!(retry.confirmed.is_empty());
    assert_eq!(retry.recorded_change_set, None);
    assert_eq!(
        journal.history.change_set(&journal.workspace, &id)?,
        existing
    );
    Ok(())
}

#[cfg(any(unix, windows))]
#[test]
fn rejects_redirection_of_the_captured_canonical_root() -> Result<(), Box<dyn std::error::Error>> {
    let trees = Trees::new()?;
    trees.modified_file("file")?;
    let snapshots = trees.capture(&["file"])?;
    let moved = trees.current.with_file_name("moved");
    fs::rename(&trees.current, &moved)?;

    #[cfg(unix)]
    let link = std::os::unix::fs::symlink(&moved, &trees.current);
    #[cfg(windows)]
    let link = std::os::windows::fs::symlink_dir(&moved, &trees.current);
    #[cfg(windows)]
    if link
        .as_ref()
        .is_err_and(|error| error.raw_os_error() == Some(1314))
    {
        return Ok(()); // Windows may require Developer Mode or elevated privileges.
    }
    link?;

    assert!(matches!(
        snapshots.publish(Strict),
        Err(SnapshotApplyError::CurrentRootChanged)
    ));
    assert_eq!(fs::read(moved.join("file"))?, b"original contents\r\n");
    Ok(())
}
