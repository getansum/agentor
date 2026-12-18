use std::{error::Error, fs, path::Path};

use agentor_core::{DeletionPolicy, PermissionMode, PermissionPolicy, WorkspaceTrust};
use agentor_storage::{FileRevision, HistoryPath, HistoryWorkspaceId};

use super::{
    ChangeSetId, ChangeSetOrigin, FileChange, FileHistory, HistoryMutation, MAX_EDIT_BYTES,
    Reversal, ReversalError, SnapshotPath, Workspace,
};

fn open_history(directory: &Path) -> Result<FileHistory, Box<dyn Error>> {
    FileHistory::open(
        directory.join("history.db"),
        directory.join("versions.db"),
        HistoryWorkspaceId::new("fixture")?,
    )
}

fn revision(
    history: &mut FileHistory,
    path: &str,
    bytes: &[u8],
) -> Result<FileRevision, Box<dyn Error>> {
    Ok(FileRevision {
        path: HistoryPath::new(path)?,
        version: history.versions.put(bytes)?,
    })
}

fn prepare(
    argument: &str,
    history: &FileHistory,
    workspace: &Workspace,
) -> Result<super::ReversalPlan, ReversalError> {
    let (source, path) = arguments(argument);
    history.prepare_reversal(Reversal::Undo, &source, &path, workspace)
}

fn arguments(argument: &str) -> (ChangeSetId, SnapshotPath) {
    let (source, path) = argument.split_once(' ').unwrap();
    (
        ChangeSetId::new(source).unwrap(),
        SnapshotPath::new(path).unwrap(),
    )
}

fn policy(mode: PermissionMode) -> PermissionPolicy {
    PermissionPolicy::new(mode, DeletionPolicy::Deny, WorkspaceTrust::Undecided)
}

fn publish(
    reversal: Reversal,
    argument: &str,
    history: &mut FileHistory,
    workspace: &Workspace,
) -> Result<HistoryMutation, ReversalError> {
    let (source, path) = arguments(argument);
    history.reverse(
        reversal,
        workspace,
        policy(PermissionMode::ReadWrite),
        source,
        &path,
    )
}

#[test]
fn reverses_large_presence_transitions_with_exact_versions_and_permissions()
-> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let workspace = Workspace::new(directory.path())?;
    let mut history = open_history(directory.path())?;
    let name = "large.txt";
    let path = SnapshotPath::new(name)?;
    let live = directory.path().join(name);
    let content = "\"ю\n".repeat(300_000);
    let saved = revision(&mut history, name, content.as_bytes())?;
    let source = ChangeSetId::new("delete")?;
    history.journal.record(
        &source,
        &history.workspace,
        &[FileChange::Deleted {
            before: saved.clone(),
        }],
    )?;
    let (page, next) = history.version_preview_page(&saved, 0)?;
    let next = next.ok_or("expected preview continuation")?;
    let (rest, end) = history.version_preview_page(&saved, next)?;
    assert!(end.is_none());
    assert_eq!([page, rest].concat(), content.as_bytes());
    let HistoryMutation::Applied(undo) =
        publish(Reversal::Undo, "delete large.txt", &mut history, &workspace)?
    else {
        return Err("expected Undo result".into());
    };
    assert_eq!(fs::read_to_string(&live)?, content);
    assert!(matches!(
        publish(
            Reversal::Redo,
            &format!("{} {name}", undo.as_str()),
            &mut history,
            &workspace
        ),
        Err(ReversalError::PermissionDenied(_))
    ));
    let allow = PermissionPolicy::new(
        PermissionMode::ReadWrite,
        DeletionPolicy::Allow,
        WorkspaceTrust::Trusted,
    );
    fs::write(&live, "manual edit")?;
    assert!(
        history
            .reverse(Reversal::Redo, &workspace, allow, undo.clone(), &path)
            .is_err()
    );
    assert_eq!(fs::read_to_string(&live)?, "manual edit");
    fs::write(&live, &content)?;
    history.reverse(Reversal::Redo, &workspace, allow, undo, &path)?;
    assert!(!live.exists());
    Ok(())
}

#[test]
fn prepares_undo_and_preserves_a_later_edit_without_writing() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let workspace = Workspace::new(directory.path())?;
    let mut history = open_history(directory.path())?;
    let path = "file with spaces.txt";
    let before = revision(
        &mut history,
        path,
        b"timeout=30\r\nother\r\ntheme=light\r\n",
    )?;
    let after = revision(
        &mut history,
        path,
        b"timeout=60\r\nother\r\ntheme=light\r\n",
    )?;
    let unrelated = revision(&mut history, "other.txt", b"unrelated")?;
    let id = ChangeSetId::new("source")?;
    history.journal.record(
        &id,
        &history.workspace,
        &[
            FileChange::Created { after: unrelated },
            FileChange::Modified { before, after },
        ],
    )?;
    let current = "timeout=60\r\nother\r\ntheme=dark\r\n";
    let live_path = directory.path().join(path);
    fs::write(&live_path, current)?;
    let plan = prepare("source file with spaces.txt", &history, &workspace)?;
    assert_eq!(plan.history_path.as_str(), path);
    assert_eq!(plan.snapshot.text(), current);
    assert_eq!(plan.text, "timeout=30\r\nother\r\ntheme=dark\r\n");
    assert_eq!(fs::read_to_string(&live_path)?, current);

    let conflict = "timeout=90\r\nother\r\ntheme=dark\r\n";
    fs::write(&live_path, conflict)?;
    assert!(matches!(
        prepare("source file with spaces.txt", &history, &workspace),
        Err(ReversalError::Conflict("Undo", _))
    ));
    assert_eq!(fs::read_to_string(live_path)?, conflict);
    Ok(())
}

#[test]
fn rejects_ambiguous_or_unsupported_entries_and_foreign_workspaces() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let workspace = Workspace::new(directory.path())?;
    let mut history = open_history(directory.path())?;
    let before = revision(&mut history, "file.txt", b"old")?;
    let after = revision(&mut history, "file.txt", b"new")?;
    let renamed = revision(&mut history, "File.txt", b"new")?;
    let modified = FileChange::Modified {
        before: before.clone(),
        after: after.clone(),
    };
    let created = FileChange::Created { after };
    let deleted = FileChange::Deleted {
        before: before.clone(),
    };
    let rename = FileChange::Modified {
        before,
        after: renamed,
    };
    for (id, change) in [("create", created), ("delete", deleted), ("rename", rename)] {
        history.journal.record(
            &ChangeSetId::new(id)?,
            &history.workspace,
            std::slice::from_ref(&change),
        )?;
        assert!(matches!(
            prepare(&format!("{id} file.txt"), &history, &workspace),
            Err(ReversalError::UnsupportedChange("Undo"))
        ));
        let mixed_id = format!("mixed-{id}");
        history.journal.record(
            &ChangeSetId::new(mixed_id.as_str())?,
            &history.workspace,
            &[modified.clone(), change],
        )?;
        assert!(matches!(
            prepare(&format!("{mixed_id} file.txt"), &history, &workspace),
            Err(ReversalError::MultipleChanges)
        ));
    }
    history.journal.record(
        &ChangeSetId::new("foreign")?,
        &HistoryWorkspaceId::new("different")?,
        std::slice::from_ref(&modified),
    )?;
    history
        .journal
        .record(&ChangeSetId::new("case")?, &history.workspace, &[modified])?;
    for argument in ["foreign file.txt", "missing file.txt", "case File.txt"] {
        assert!(matches!(
            prepare(argument, &history, &workspace),
            Err(ReversalError::NoMatchingChange)
        ));
    }
    Ok(())
}

#[test]
fn redo_reverses_the_recorded_undo_without_reapplying_an_already_reverted_part()
-> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let workspace = Workspace::new(directory.path())?;
    let mut history = open_history(directory.path())?;
    let path = "file with spaces.txt";
    let live_path = directory.path().join(path);
    let before = revision(
        &mut history,
        path,
        b"timeout=30\nother\nretries=2\nother\ntheme=light\n",
    )?;
    let after = revision(
        &mut history,
        path,
        b"timeout=60\nother\nretries=5\nother\ntheme=light\n",
    )?;
    let original = ChangeSetId::new("original")?;
    history.journal.record(
        &original,
        &history.workspace,
        &[FileChange::Modified { before, after }],
    )?;
    fs::write(
        &live_path,
        "timeout=60\nother\nretries=2\nother\ntheme=light\n",
    )?;
    publish(
        Reversal::Undo,
        &format!("original {path}"),
        &mut history,
        &workspace,
    )?;
    assert_eq!(
        fs::read_to_string(&live_path)?,
        "timeout=30\nother\nretries=2\nother\ntheme=light\n"
    );
    let journal_path = HistoryPath::new(path)?;
    let entries = history.journal.history(&history.workspace, &journal_path)?;
    assert_eq!(entries.len(), 2);
    let undo = entries[1].change_set_id.clone();
    let argument = format!("{} {path}", undo.as_str());
    let later = "timeout=30\nother\nretries=2\nother\ntheme=dark\n";
    fs::write(&live_path, later)?;
    assert!(matches!(
        history.reverse(
            Reversal::Redo,
            &workspace,
            policy(PermissionMode::ReadOnly),
            undo.clone(),
            &SnapshotPath::new(path)?
        ),
        Err(ReversalError::PermissionDenied("Redo"))
    ));
    assert_eq!(fs::read_to_string(&live_path)?, later);
    assert_eq!(
        history
            .journal
            .history(&history.workspace, &journal_path)?
            .len(),
        2
    );

    let result = publish(Reversal::Redo, &argument, &mut history, &workspace)?;
    let entries = history.journal.history(&history.workspace, &journal_path)?;
    assert_eq!(entries.len(), 3);
    let redo = &entries[2].change_set_id;
    assert_eq!(result, HistoryMutation::Applied(redo.clone()));
    assert_eq!(
        history
            .journal
            .change_set_origin(&history.workspace, redo)?,
        Some(ChangeSetOrigin::Redo { undo })
    );
    let expected = "timeout=60\nother\nretries=2\nother\ntheme=dark\n";
    assert_eq!(fs::read_to_string(&live_path)?, expected);
    let FileChange::Modified { before, after } = &entries[2].change else {
        panic!("expected a modification");
    };
    assert_eq!(
        history.load_version("Before", &before.version, MAX_EDIT_BYTES)?,
        later.as_bytes()
    );
    assert_eq!(
        history.load_version("After", &after.version, MAX_EDIT_BYTES)?,
        expected.as_bytes()
    );
    assert_eq!(
        publish(Reversal::Redo, &argument, &mut history, &workspace)?,
        HistoryMutation::Unchanged
    );
    let overlapping = "timeout=90\nother\nretries=2\nother\ntheme=dark\n";
    fs::write(&live_path, overlapping)?;
    let error = publish(Reversal::Redo, &argument, &mut history, &workspace).unwrap_err();
    assert!(matches!(error, ReversalError::Conflict("Redo", _)));
    assert_eq!(fs::read_to_string(&live_path)?, overlapping);
    assert_eq!(
        history
            .journal
            .history(&history.workspace, &journal_path)?
            .len(),
        3
    );
    Ok(())
}

#[test]
fn redo_rejects_any_id_other_than_an_undo_in_the_current_workspace() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let workspace = Workspace::new(directory.path())?;
    let mut history = open_history(directory.path())?;
    let live_path = directory.path().join("file.txt");
    fs::write(&live_path, "old")?;
    let before = revision(&mut history, "file.txt", b"old")?;
    let after = revision(&mut history, "file.txt", b"new")?;
    let change = FileChange::Modified { before, after };
    for (area, original, undo) in [
        (history.workspace.clone(), "original", "undo"),
        (
            HistoryWorkspaceId::new("other")?,
            "foreign-original",
            "foreign-undo",
        ),
    ] {
        let source = ChangeSetId::new(original)?;
        history
            .journal
            .record(&source, &area, std::slice::from_ref(&change))?;
        history.journal.record_with_origin(
            &ChangeSetId::new(undo)?,
            &area,
            std::slice::from_ref(&change),
            &ChangeSetOrigin::Undo { source },
        )?;
    }
    history.journal.record_with_origin(
        &ChangeSetId::new("redo")?,
        &history.workspace,
        &[change],
        &ChangeSetOrigin::Redo {
            undo: ChangeSetId::new("undo")?,
        },
    )?;
    for argument in [
        "original file.txt",
        "missing file.txt",
        "foreign-undo file.txt",
        "redo file.txt",
    ] {
        let error = publish(Reversal::Redo, argument, &mut history, &workspace).unwrap_err();
        assert!(matches!(error, ReversalError::RedoRequiresUndo));
    }
    assert_eq!(fs::read_to_string(&live_path)?, "old");
    assert_eq!(history.next_operation, 0);
    Ok(())
}

#[test]
fn redo_reports_journal_failure_after_writing() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let workspace = Workspace::new(directory.path())?;
    let mut history = open_history(directory.path())?;
    let live_path = directory.path().join("file.txt");
    fs::write(&live_path, "new")?;
    let before = revision(&mut history, "file.txt", b"old")?;
    let after = revision(&mut history, "file.txt", b"new")?;
    let original = ChangeSetId::new("original")?;
    history.journal.record(
        &original,
        &history.workspace,
        &[FileChange::Modified { before, after }],
    )?;
    publish(
        Reversal::Undo,
        "original file.txt",
        &mut history,
        &workspace,
    )?;
    let journal_path = HistoryPath::new("file.txt")?;
    let entries = history.journal.history(&history.workspace, &journal_path)?;
    let undo = &entries[1].change_set_id;
    // Reuse the previous operation ID to force a recording error after the write.
    history.next_operation = 0;
    let argument = format!("{} file.txt", undo.as_str());
    let error = publish(Reversal::Redo, &argument, &mut history, &workspace).unwrap_err();
    assert!(
        matches!(&error, ReversalError::AfterPublication { operation, .. } if operation == undo)
    );
    let error = error.to_string();
    assert!(error.contains("Redo was applied, but recording operation"));
    assert!(error.contains(undo.as_str()));
    assert!(error.contains("Do not retry the write."));
    assert_eq!(fs::read_to_string(&live_path)?, "new");
    assert_eq!(
        history
            .journal
            .history(&history.workspace, &journal_path)?
            .len(),
        2
    );
    Ok(())
}

#[test]
fn reverses_large_saved_versions_without_losing_later_edits() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let workspace = Workspace::new(directory.path())?;
    let mut history = open_history(directory.path())?;
    let body = "\\\"ю\n".repeat(250_000);
    let before = format!("old\n{body}tail\n");
    let after = format!("new\n{body}tail\n");
    let before = revision(&mut history, "large.txt", before.as_bytes())?;
    let after = revision(&mut history, "large.txt", after.as_bytes())?;
    history.journal.record(
        &ChangeSetId::new("large")?,
        &history.workspace,
        &[FileChange::Modified { before, after }],
    )?;
    let live = directory.path().join("large.txt");
    fs::write(&live, format!("new\n{body}manual\n"))?;
    let HistoryMutation::Applied(undo) =
        publish(Reversal::Undo, "large large.txt", &mut history, &workspace)?
    else {
        return Err("expected an Undo record".into());
    };
    assert_eq!(fs::read_to_string(&live)?, format!("old\n{body}manual\n"));
    publish(
        Reversal::Redo,
        &format!("{} large.txt", undo.as_str()),
        &mut history,
        &workspace,
    )?;
    assert_eq!(fs::read_to_string(&live)?, format!("new\n{body}manual\n"));
    Ok(())
}

#[test]
fn rejects_non_text_and_preserves_unrelated_live_contents() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let workspace = Workspace::new(directory.path())?;
    let mut history = open_history(directory.path())?;
    let huge = vec![b'a'; MAX_EDIT_BYTES + 1];
    let oversized = revision(&mut history, "file.txt", &huge)?;
    let binary = revision(&mut history, "file.txt", b"old\0")?;
    let before = revision(&mut history, "file.txt", b"old")?;
    let after = revision(&mut history, "file.txt", b"new")?;
    for (id, before, after) in [
        ("big-before", oversized.clone(), after.clone()),
        ("big-after", before.clone(), oversized),
        ("binary", binary, after.clone()),
        ("regular", before, after),
    ] {
        history.journal.record(
            &ChangeSetId::new(id)?,
            &history.workspace,
            &[FileChange::Modified { before, after }],
        )?;
    }
    for argument in ["big-before file.txt", "big-after file.txt"] {
        assert!(matches!(
            prepare(argument, &history, &workspace),
            Err(ReversalError::MissingFile)
        ));
    }
    assert!(matches!(
        prepare("binary file.txt", &history, &workspace),
        Err(ReversalError::NonTextVersion("before"))
    ));
    assert!(matches!(
        prepare("regular file.txt", &history, &workspace),
        Err(ReversalError::MissingFile)
    ));
    let live = directory.path().join("file.txt");
    fs::write(&live, &huge)?;
    assert!(matches!(
        prepare("regular file.txt", &history, &workspace),
        Err(ReversalError::Conflict(..))
    ));
    assert_eq!(fs::read(live)?, huge);
    Ok(())
}
