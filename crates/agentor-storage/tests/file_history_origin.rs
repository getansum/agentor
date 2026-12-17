use std::sync::Barrier;
use std::thread;

use agentor_storage::{
    ChangeSetId, ChangeSetOrigin, FileChange, FileHistoryError, FileHistoryStore, FileRevision,
    FileVersionId, HistoryPath, HistoryWorkspaceId,
};
use rusqlite::Connection;

fn created(path: &str) -> Result<FileChange, FileHistoryError> {
    Ok(FileChange::Created {
        after: FileRevision {
            path: HistoryPath::new(path)?,
            version: FileVersionId::new("blob")?,
        },
    })
}

#[test]
fn records_and_reads_undo_and_redo_with_distinct_ids() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("history.sqlite3");
    let mut store = FileHistoryStore::open(&database)?;
    let workspace = HistoryWorkspaceId::new("worktree")?;
    let other = HistoryWorkspaceId::new("Worktree")?;
    let source = ChangeSetId::new(" source ")?;
    let undo = ChangeSetId::new("undo")?;
    let redo = ChangeSetId::new("redo")?;
    let changes = [created("one")?, created("two")?];
    let undo_origin = ChangeSetOrigin::Undo {
        source: source.clone(),
    };
    let redo_origin = ChangeSetOrigin::Redo { undo: undo.clone() };

    store.record(&source, &workspace, &changes)?;
    store.record_with_origin(&undo, &workspace, &changes, &undo_origin)?;
    store.record_with_origin(&redo, &workspace, &changes, &redo_origin)?;
    store.record_with_origin(
        &ChangeSetId::new("another-undo")?,
        &workspace,
        &changes,
        &undo_origin,
    )?;
    store.record_with_origin(
        &ChangeSetId::new("another-redo")?,
        &workspace,
        &changes,
        &redo_origin,
    )?;
    drop(store);

    let mut store = FileHistoryStore::open(&database)?;
    assert!(matches!(
        store.record_with_origin(&undo, &workspace, &changes, &undo_origin),
        Err(FileHistoryError::DuplicateChangeSet)
    ));
    assert!(matches!(
        store.record_with_origin(&undo, &other, &changes, &undo_origin),
        Err(FileHistoryError::DuplicateChangeSet)
    ));
    assert_eq!(
        store.change_set_origin(&workspace, &source)?,
        Some(ChangeSetOrigin::Original)
    );
    assert_eq!(
        store.change_set_origin(&workspace, &undo)?,
        Some(undo_origin)
    );
    assert_eq!(
        store.change_set_origin(&workspace, &redo)?,
        Some(redo_origin)
    );
    assert_eq!(store.change_set_origin(&other, &undo)?, None);
    assert_eq!(
        store.change_set_origin(&workspace, &ChangeSetId::new("source")?)?,
        None
    );
    assert_eq!(
        store
            .change_set(&workspace, &redo)?
            .into_iter()
            .map(|entry| entry.change)
            .collect::<Vec<_>>(),
        changes
    );
    Ok(())
}

#[test]
fn invalid_origins_leave_the_operation_id_available() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let mut store = FileHistoryStore::open(directory.path().join("history.sqlite3"))?;
    let workspace = HistoryWorkspaceId::new("worktree")?;
    let other = HistoryWorkspaceId::new("other")?;
    let source = ChangeSetId::new("source")?;
    let foreign = ChangeSetId::new("foreign")?;
    let id = ChangeSetId::new("new")?;
    let changes = [created("file")?];
    store.record(&source, &workspace, &changes)?;
    store.record(&foreign, &other, &changes)?;

    for target in [&ChangeSetId::new("missing")?, &foreign, &id] {
        for origin in [
            ChangeSetOrigin::Undo {
                source: target.clone(),
            },
            ChangeSetOrigin::Redo {
                undo: target.clone(),
            },
        ] {
            assert!(matches!(
                store.record_with_origin(&id, &workspace, &changes, &origin),
                Err(FileHistoryError::ChangeSetSourceNotFound { source_id }) if &source_id == target
            ));
        }
    }
    assert!(matches!(
        store.record_with_origin(&id, &workspace, &changes, &ChangeSetOrigin::Redo { undo: source.clone() }),
        Err(FileHistoryError::RedoSourceNotUndo { source_id }) if source_id == source
    ));
    assert_eq!(store.change_set_origin(&workspace, &id)?, None);
    assert!(store.change_set(&workspace, &id)?.is_empty());
    store.record_with_origin(&id, &workspace, &changes, &ChangeSetOrigin::Undo { source })?;
    Ok(())
}

#[test]
fn failure_after_origin_insert_rolls_back_the_entire_packet()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("history.sqlite3");
    let mut store = FileHistoryStore::open(&database)?;
    let workspace = HistoryWorkspaceId::new("worktree")?;
    let source = ChangeSetId::new("source")?;
    let id = ChangeSetId::new("undo")?;
    store.record(&source, &workspace, &[created("original")?])?;
    let origin = ChangeSetOrigin::Undo { source };
    let changes = [created("one")?, created("two")?];
    let connection = Connection::open(&database)?;
    connection.execute_batch(
        "CREATE TRIGGER fail_second_change AFTER INSERT ON file_changes
         WHEN NEW.after_path = 'two'
         BEGIN SELECT RAISE(FAIL, 'test write failure'); END;",
    )?;

    assert!(matches!(
        store.record_with_origin(&id, &workspace, &changes, &origin),
        Err(FileHistoryError::Sqlite(_))
    ));
    let origin_count: i64 =
        connection.query_row("SELECT count(*) FROM change_set_origins", [], |row| {
            row.get(0)
        })?;
    assert_eq!(origin_count, 0);
    assert_eq!(store.change_set_origin(&workspace, &id)?, None);
    assert!(
        store
            .history(&workspace, &HistoryPath::new("one")?)?
            .is_empty()
    );

    connection.execute_batch("DROP TRIGGER fail_second_change;")?;
    store.record_with_origin(&id, &workspace, &changes, &origin)?;
    assert_eq!(store.change_set_origin(&workspace, &id)?, Some(origin));
    Ok(())
}

#[test]
fn concurrent_opens_preserve_origins_and_order() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("history.sqlite3");
    let workspace = HistoryWorkspaceId::new("worktree")?;
    let undo = ChangeSetId::new("undo")?;
    let origin = ChangeSetOrigin::Undo {
        source: ChangeSetId::new("old")?,
    };
    let changes = [created("z-first")?, created("a-second")?];
    let mut store = FileHistoryStore::open(&database)?;
    store.record(&ChangeSetId::new("old")?, &workspace, &changes)?;
    store.record_with_origin(&undo, &workspace, &changes, &origin)?;
    drop(store);
    let check_store = || -> Result<(), FileHistoryError> {
        let store = FileHistoryStore::open(&database)?;
        assert_eq!(
            store.change_set_origin(&workspace, &undo)?.as_ref(),
            Some(&origin)
        );
        assert_eq!(
            store
                .change_set(&workspace, &undo)?
                .into_iter()
                .map(|entry| entry.change)
                .collect::<Vec<_>>(),
            changes
        );
        Ok(())
    };

    let start = Barrier::new(2);
    thread::scope(|scope| -> Result<(), Box<dyn std::error::Error>> {
        let open = || {
            start.wait();
            check_store()
        };
        let first = scope.spawn(open);
        let second = open();
        first
            .join()
            .map_err(|_| std::io::Error::other("concurrent opener panicked"))??;
        second?;
        Ok(())
    })?;
    check_store()?;
    Ok(())
}
