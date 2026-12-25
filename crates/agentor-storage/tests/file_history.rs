use agentor_storage::{
    ChangeSetId, FileChange, FileHistoryError, FileHistoryStore, FileRevision, FileVersionId,
    HistoryCoverage, HistoryPath, HistoryWorkspaceId, RecordedFileChange, WorkspaceTrustStore,
};
use rusqlite::Connection;

fn revision(path: &str, version: &str) -> Result<FileRevision, FileHistoryError> {
    Ok(FileRevision {
        path: HistoryPath::new(path)?,
        version: FileVersionId::new(version)?,
    })
}

#[test]
fn history_survives_reopen_and_preserves_transaction_and_batch_order()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("history.sqlite3");
    let workspace = HistoryWorkspaceId::new("workspace")?;
    let other_workspace = HistoryWorkspaceId::new("workspace-alt")?;
    let before = revision("src/файл'1", "blob1")?;
    let after = revision(before.path.as_str(), "blob2")?;
    let renamed = revision("src/renamed", after.version.as_str())?;
    let created = FileChange::Created {
        after: before.clone(),
    };
    let edited = FileChange::Modified {
        before: before.clone(),
        after: after.clone(),
    };
    let moved = FileChange::Modified {
        before: after,
        after: renamed.clone(),
    };
    let deleted = FileChange::Deleted {
        before: renamed.clone(),
    };
    let first = ChangeSetId::new(" z' ")?;
    let second = ChangeSetId::new("a")?;
    let other_id = ChangeSetId::new("m")?;

    assert!(FileHistoryStore::read_existing_change_set(&database, &workspace, &first)?.is_empty());
    assert!(!database.exists());
    {
        let mut store = FileHistoryStore::open(&database)?;
        store.record(&first, &workspace, &[created.clone(), edited.clone()])?;
        store.record(&other_id, &other_workspace, std::slice::from_ref(&created))?;
        store.record(&second, &workspace, &[moved.clone(), deleted.clone()])?;
    }

    let store = FileHistoryStore::open(&database)?;
    let entry = |id: &ChangeSetId, change| RecordedFileChange {
        change_set_id: id.clone(),
        workspace: workspace.clone(),
        change,
    };
    assert_eq!(
        store.change_set(&workspace, &first)?,
        [
            entry(&first, created.clone()),
            entry(&first, edited.clone())
        ],
    );
    assert_eq!(
        store.change_set(&workspace, &second)?,
        [
            entry(&second, moved.clone()),
            entry(&second, deleted.clone())
        ],
    );
    assert_eq!(
        FileHistoryStore::read_existing_change_set(&database, &workspace, &second)?,
        store.change_set(&workspace, &second)?,
    );
    assert!(
        FileHistoryStore::read_existing_change_set(&database, &other_workspace, &second)?
            .is_empty()
    );
    assert!(store.change_set(&workspace, &other_id)?.is_empty());
    assert!(store.change_set(&other_workspace, &first)?.is_empty());
    assert!(
        store
            .change_set(&HistoryWorkspaceId::new("Workspace")?, &first)?
            .is_empty()
    );
    for missing_id in [" z'", " Z' ", "unknown"] {
        assert!(
            store
                .change_set(&workspace, &ChangeSetId::new(missing_id)?)?
                .is_empty()
        );
    }
    assert_eq!(
        store.history(&workspace, &before.path)?,
        [
            entry(&first, created.clone()),
            entry(&first, edited),
            entry(&second, moved.clone()),
        ],
    );
    assert_eq!(
        store.history(&workspace, &renamed.path)?,
        [entry(&second, moved), entry(&second, deleted)],
    );
    assert_eq!(
        store.history(&other_workspace, &before.path)?,
        [RecordedFileChange {
            change_set_id: other_id,
            workspace: other_workspace,
            change: created,
        }],
    );
    assert!(
        store
            .history(&workspace, &HistoryPath::new("src/RENAMED")?)?
            .is_empty()
    );
    Ok(())
}

#[test]
fn change_set_for_path_preserves_batch_order_and_both_sides_of_renames()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let mut store = FileHistoryStore::open(directory.path().join("history.sqlite3"))?;
    let workspace = HistoryWorkspaceId::new("workspace")?;
    let other_workspace = HistoryWorkspaceId::new("Workspace")?;
    let id = ChangeSetId::new(" operation ")?;
    let old = revision("src/файл'1 ", "blob1")?;
    let edited = revision(old.path.as_str(), "blob2")?;
    let new = revision("src/new", "blob3")?;
    let changes = [
        FileChange::Created { after: old.clone() },
        FileChange::Modified {
            before: old.clone(),
            after: edited.clone(),
        },
        FileChange::Created {
            after: revision("src/unrelated", "other")?,
        },
        FileChange::Modified {
            before: edited,
            after: new.clone(),
        },
        FileChange::Deleted {
            before: new.clone(),
        },
    ];
    store.record(&id, &workspace, &changes)?;
    store.record(&ChangeSetId::new("newer")?, &workspace, &changes[..1])?;
    store.record(
        &ChangeSetId::new("foreign")?,
        &other_workspace,
        &changes[..1],
    )?;

    let entry = |index: usize| RecordedFileChange {
        change_set_id: id.clone(),
        workspace: workspace.clone(),
        change: changes[index].clone(),
    };
    assert_eq!(
        store.change_set_for_path(&workspace, &id, &old.path)?,
        [entry(0), entry(1), entry(3)],
    );
    assert_eq!(
        store.change_set_for_path(&workspace, &id, &new.path)?,
        [entry(3), entry(4)],
    );
    for (scope, id, path) in [
        (&other_workspace, " operation ", old.path.as_str()),
        (&workspace, "foreign", old.path.as_str()),
        (&workspace, "operation", old.path.as_str()),
        (&workspace, " Operation ", old.path.as_str()),
        (&workspace, " operation ", "src/файл'1"),
        (&workspace, " operation ", "src/NEW"),
    ] {
        assert!(
            store
                .change_set_for_path(scope, &ChangeSetId::new(id)?, &HistoryPath::new(path)?)?
                .is_empty()
        );
    }
    Ok(())
}

#[test]
fn version_membership_matches_workspace_and_path_on_the_same_side()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let mut store = FileHistoryStore::open(directory.path().join("history.sqlite3"))?;
    let workspace = HistoryWorkspaceId::new("workspace")?;
    let other_workspace = HistoryWorkspaceId::new("Workspace")?;
    let original = revision("src/old", "blob1")?;
    let before_rename = revision("src/old", "blob2")?;
    let after_rename = revision("src/new", "blob3")?;
    store.record(
        &ChangeSetId::new("create")?,
        &workspace,
        &[FileChange::Created {
            after: original.clone(),
        }],
    )?;
    store.record(
        &ChangeSetId::new("rename")?,
        &workspace,
        &[FileChange::Modified {
            before: before_rename.clone(),
            after: after_rename.clone(),
        }],
    )?;
    store.record(
        &ChangeSetId::new("other")?,
        &other_workspace,
        &[FileChange::Created {
            after: revision(original.path.as_str(), after_rename.version.as_str())?,
        }],
    )?;

    let old = &original.path;
    let new = &after_rename.path;
    let first = &original.version;
    let before = &before_rename.version;
    let after = &after_rename.version;
    let different_case = HistoryPath::new("src/OLD")?;
    for (scope, path, left, right, expected) in [
        (&workspace, old, first, before, (true, true)),
        (&workspace, old, before, after, (true, false)),
        (&workspace, new, before, after, (false, true)),
        (&other_workspace, old, first, after, (false, true)),
        (&workspace, &different_case, first, before, (false, false)),
        (&workspace, new, after, after, (true, true)),
        (&workspace, old, after, after, (false, false)),
    ] {
        assert_eq!(store.contains_versions(scope, path, left, right)?, expected);
    }
    Ok(())
}

#[test]
fn recent_history_returns_the_ordered_tail_for_either_side_of_a_rename()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let mut store = FileHistoryStore::open(directory.path().join("history.sqlite3"))?;
    let workspace = HistoryWorkspaceId::new("workspace")?;
    let other_workspace = HistoryWorkspaceId::new("Workspace")?;
    let original = revision("src/old", "blob1")?;
    let edited = revision("src/old", "blob2")?;
    let renamed = revision("src/new", "blob2")?;
    let created = FileChange::Created {
        after: original.clone(),
    };
    let modified = FileChange::Modified {
        before: original.clone(),
        after: edited.clone(),
    };
    let moved = FileChange::Modified {
        before: edited,
        after: renamed.clone(),
    };
    let deleted = FileChange::Deleted {
        before: renamed.clone(),
    };
    let first = ChangeSetId::new("z")?;
    let second = ChangeSetId::new("a")?;
    store.record(&first, &workspace, std::slice::from_ref(&created))?;
    store.record(
        &second,
        &workspace,
        &[modified.clone(), moved.clone(), deleted.clone()],
    )?;
    store.record(
        &ChangeSetId::new("other")?,
        &other_workspace,
        std::slice::from_ref(&created),
    )?;

    let entry = |id: &ChangeSetId, change| RecordedFileChange {
        change_set_id: id.clone(),
        workspace: workspace.clone(),
        change,
    };
    let expected = [
        entry(&first, created),
        entry(&second, modified),
        entry(&second, moved.clone()),
    ];
    for (limit, start, coverage) in [
        (0, 3, HistoryCoverage::HasOlder),
        (1, 2, HistoryCoverage::HasOlder),
        (2, 1, HistoryCoverage::HasOlder),
        (3, 0, HistoryCoverage::Complete),
        (u32::MAX, 0, HistoryCoverage::Complete),
    ] {
        let recent = store.recent_history(&workspace, &original.path, limit)?;
        assert_eq!(recent.entries, expected[start..]);
        assert_eq!(recent.coverage, coverage);
    }
    let recent = store.recent_history(&workspace, &renamed.path, 2)?;
    assert_eq!(
        recent.entries,
        [entry(&second, moved), entry(&second, deleted)]
    );
    assert_eq!(recent.coverage, HistoryCoverage::Complete);

    let recent = store.recent_history(&other_workspace, &original.path, 1)?;
    assert_eq!(recent.entries.len(), 1);
    assert_eq!(recent.entries[0].change_set_id.as_str(), "other");
    assert_eq!(recent.coverage, HistoryCoverage::Complete);
    let missing = HistoryPath::new("src/OLD")?;
    for limit in [0, 1] {
        let recent = store.recent_history(&workspace, &missing, limit)?;
        assert!(recent.entries.is_empty());
        assert_eq!(recent.coverage, HistoryCoverage::Complete);
    }
    Ok(())
}

#[test]
fn recent_history_does_not_decode_rows_omitted_by_the_limit()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("history.sqlite3");
    let mut store = FileHistoryStore::open(&database)?;
    let workspace = HistoryWorkspaceId::new("workspace")?;
    let id = ChangeSetId::new("operation")?;
    let path = HistoryPath::new("file")?;
    let newest = FileChange::Modified {
        before: revision("file", "blob1")?,
        after: revision("file", "blob2")?,
    };
    store.record(
        &id,
        &workspace,
        &[
            FileChange::Created {
                after: revision("file", "blob1")?,
            },
            newest.clone(),
        ],
    )?;
    let connection = Connection::open(&database)?;
    connection.execute(
        "UPDATE file_changes SET after_version = '' WHERE before_path IS NULL",
        [],
    )?;

    let recent = store.recent_history(&workspace, &path, 1)?;
    assert_eq!(
        recent.entries,
        [RecordedFileChange {
            change_set_id: id,
            workspace: workspace.clone(),
            change: newest,
        }]
    );
    assert_eq!(recent.coverage, HistoryCoverage::HasOlder);
    assert!(matches!(
        store.recent_history(&workspace, &path, 2),
        Err(FileHistoryError::InvalidVersionId)
    ));
    Ok(())
}

#[test]
fn change_set_queries_only_decode_selected_rows() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("history.sqlite3");
    let mut store = FileHistoryStore::open(&database)?;
    let workspace = HistoryWorkspaceId::new("workspace")?;
    let other_workspace = HistoryWorkspaceId::new("other")?;
    let id = ChangeSetId::new("operation")?;
    let first = FileChange::Created {
        after: revision("first", "blob1")?,
    };
    let second = FileChange::Created {
        after: revision("second", "blob2")?,
    };
    store.record(&id, &workspace, &[first.clone(), second])?;

    let connection = Connection::open(&database)?;
    connection.execute(
        "UPDATE file_changes SET after_version = '' WHERE after_path = 'second'",
        [],
    )?;

    assert!(matches!(
        store.change_set(&workspace, &id),
        Err(FileHistoryError::InvalidVersionId)
    ));
    assert!(store.change_set(&other_workspace, &id)?.is_empty());
    assert_eq!(
        store.change_set_for_path(&workspace, &id, &HistoryPath::new("first")?)?,
        [RecordedFileChange {
            change_set_id: id.clone(),
            workspace: workspace.clone(),
            change: first,
        }],
    );
    assert!(matches!(
        store.change_set_for_path(&workspace, &id, &HistoryPath::new("second")?),
        Err(FileHistoryError::InvalidVersionId)
    ));
    assert!(
        store
            .change_set_for_path(&other_workspace, &id, &HistoryPath::new("second")?)?
            .is_empty()
    );
    Ok(())
}

#[test]
fn prevents_reusing_a_committed_id_across_connections_and_workspaces()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("history.sqlite3");
    let mut first = FileHistoryStore::open(&database)?;
    let mut second = FileHistoryStore::open(&database)?;
    let workspace = HistoryWorkspaceId::new("workspace")?;
    let other_workspace = HistoryWorkspaceId::new("other")?;
    let id = ChangeSetId::new("operation")?;
    let original = revision("original", "blob1")?;
    let replacement = revision("replacement", "blob2")?;
    let created = FileChange::Created {
        after: original.clone(),
    };

    assert!(matches!(
        first.record(&id, &workspace, &[]),
        Err(FileHistoryError::EmptyChangeSet)
    ));
    first.record(&id, &workspace, std::slice::from_ref(&created))?;
    assert!(matches!(
        second.record(&id, &workspace, std::slice::from_ref(&created)),
        Err(FileHistoryError::DuplicateChangeSet)
    ));
    assert!(matches!(
        second.record(
            &id,
            &other_workspace,
            &[FileChange::Created {
                after: replacement.clone()
            }]
        ),
        Err(FileHistoryError::DuplicateChangeSet)
    ));
    assert_eq!(
        second.history(&workspace, &original.path)?,
        [RecordedFileChange {
            change_set_id: id,
            workspace: workspace.clone(),
            change: created,
        }]
    );
    assert!(
        first
            .history(&other_workspace, &replacement.path)?
            .is_empty()
    );
    Ok(())
}

#[test]
fn partial_sql_failure_discards_the_batch_and_leaves_the_id_available()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("history.sqlite3");
    let mut store = FileHistoryStore::open(&database)?;
    let connection = Connection::open(&database)?;
    let workspace = HistoryWorkspaceId::new("worktree")?;
    let id = ChangeSetId::new("operation")?;
    let first = revision("first", "blob1")?;
    let second = revision("second", "blob2")?;
    let changes = [
        FileChange::Created {
            after: first.clone(),
        },
        FileChange::Created {
            after: second.clone(),
        },
    ];

    // RAISE(FAIL) leaves the earlier rows in the transaction until rollback.
    connection.execute_batch(
        "CREATE TRIGGER fail_second_change AFTER INSERT ON file_changes
         WHEN NEW.after_path = 'second'
         BEGIN SELECT RAISE(FAIL, 'test write failure'); END;",
    )?;
    assert!(matches!(
        store.record(&id, &workspace, &changes),
        Err(FileHistoryError::Sqlite(_))
    ));
    assert!(store.history(&workspace, &first.path)?.is_empty());
    assert!(store.history(&workspace, &second.path)?.is_empty());

    connection.execute_batch("DROP TRIGGER fail_second_change;")?;
    store.record(&id, &workspace, &changes)?;
    assert_eq!(store.history(&workspace, &first.path)?.len(), 1);
    assert_eq!(store.history(&workspace, &second.path)?.len(), 1);
    Ok(())
}

#[test]
fn history_schema_is_separate_and_versioned() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let root = agentor_workspace::WorkspaceRoot::new(directory.path())?;
    let trust = directory.path().join("trust.sqlite3");
    WorkspaceTrustStore::record(
        &trust,
        &root,
        agentor_storage::WorkspaceTrustDecision::Trusted,
    )?;
    assert!(matches!(
        FileHistoryStore::open(&trust),
        Err(FileHistoryError::NotHistoryDatabase)
    ));

    let history = directory.path().join("history.sqlite3");
    drop(FileHistoryStore::open(&history)?);
    assert!(WorkspaceTrustStore::lookup(&history, &root).is_err());
    let connection = Connection::open(&history)?;
    connection.pragma_update(None, "user_version", 42)?;
    assert!(matches!(
        FileHistoryStore::open(&history),
        Err(FileHistoryError::UnsupportedSchemaVersion { found: 42 })
    ));
    Ok(())
}

#[test]
fn rejects_invalid_keys_and_temporary_database_paths() {
    for invalid in ["", "a\0b"] {
        assert!(matches!(
            ChangeSetId::new(invalid),
            Err(FileHistoryError::InvalidChangeSetId)
        ));
        assert!(matches!(
            HistoryWorkspaceId::new(invalid),
            Err(FileHistoryError::InvalidWorkspaceId)
        ));
        assert!(matches!(
            HistoryPath::new(invalid),
            Err(FileHistoryError::InvalidFilePath)
        ));
        assert!(matches!(
            FileVersionId::new(invalid),
            Err(FileHistoryError::InvalidVersionId)
        ));
    }
    for path in ["", ":memory:", "file::memory:?cache=shared"] {
        assert!(matches!(
            FileHistoryStore::open(path),
            Err(FileHistoryError::InvalidPath)
        ));
    }
}
