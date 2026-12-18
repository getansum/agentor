use std::num::NonZeroU32;

use agentor_memory::{
    MemoryDeleteOutcome, MemoryEntry, MemoryError, MemoryId, MemoryScope, MemorySource,
    MemoryStore, MemoryUpdateOutcome, Provenance, ScopeId,
};
use tempfile::tempdir;

fn entry(scope: MemoryScope, id: &str, text: &str) -> Result<MemoryEntry, MemoryError> {
    Ok(MemoryEntry {
        scope,
        id: MemoryId::new(id)?,
        text: text.to_owned(),
        provenance: Provenance {
            source: MemorySource::User,
            reference: Some("session-1/message-2".to_owned()),
            recorded_at_unix_ms: 42,
        },
    })
}

#[test]
fn persists_edits_and_deletion_across_reopens() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempdir()?;
    let path = directory.path().join("memory.sqlite");
    let scope = MemoryScope::User;
    let mut note = entry(scope.clone(), "review", "Старый совет")?;
    {
        let store = MemoryStore::open(&path)?;
        store.insert(&note)?;
    }
    {
        let store = MemoryStore::open(&path)?;
        assert_eq!(store.get(&scope, &note.id)?, Some(note.clone()));

        note.text = "Новый совет".to_owned();
        note.provenance = Provenance {
            source: MemorySource::Code,
            reference: Some("src/lib.rs:7".to_owned()),
            recorded_at_unix_ms: 49,
        };
        assert!(store.update(&note)?);
        assert_eq!(store.get(&scope, &note.id)?, Some(note.clone()));
        assert!(store.search(&scope, "старый", NonZeroU32::MIN)?.is_empty());
        assert_eq!(
            store.search(&scope, "НОВЫЙ", NonZeroU32::MIN)?,
            [note.clone()]
        );
    }
    {
        let store = MemoryStore::open(&path)?;
        assert_eq!(store.get(&scope, &note.id)?, Some(note.clone()));
        assert!(store.delete(&scope, &note.id)?);
        assert!(!store.delete(&scope, &note.id)?);
    }

    let store = MemoryStore::open(&path)?;
    assert!(!store.update(&note)?);
    assert_eq!(store.get(&scope, &note.id)?, None);
    assert!(store.search(&scope, "совет", NonZeroU32::MIN)?.is_empty());
    Ok(())
}

#[test]
fn consolidation_retires_a_hypothesis_without_rewriting_the_retained_entry()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempdir()?;
    // SQLite NOFOLLOW also checks ancestors; macOS temp paths can start at /var.
    let path = directory.path().canonicalize()?.join("memory.sqlite");
    let scope = MemoryScope::Project(ScopeId::new("docs")?);
    let retained = entry(scope.clone(), "verified", "Use the new release channel")?;
    let mut retired = entry(scope.clone(), "stale", "Maybe use the old release channel")?;
    retired.provenance.source = MemorySource::Hypothesis;

    let mut store = MemoryStore::open(&path)?;
    store.insert(&retained)?;
    store.insert(&retired)?;
    assert!(matches!(
        store.preview_consolidation(&MemoryScope::User, &retained.id, &retired.id),
        Err(MemoryError::ProtectedConsolidationEntry)
    ));
    let first = store
        .preview_consolidation(&scope, &retained.id, &retired.id)?
        .ok_or("first preview")?;
    let repeated = store
        .preview_consolidation(&scope, &retained.id, &retired.id)?
        .ok_or("repeated preview")?;
    assert_eq!(first.retained(), &retained);
    assert_eq!(first.redundant(), &retired);
    assert_eq!(store.get(&scope, &retired.id)?, Some(retired.clone()));
    assert!(store.apply_consolidation(first)?);
    assert!(!store.apply_consolidation(repeated)?);
    drop(store);

    let store = MemoryStore::open_read_only(&path)?;
    assert_eq!(store.get(&scope, &retained.id)?, Some(retained));
    assert_eq!(store.get(&scope, &retired.id)?, None);
    assert!(store.recall(&scope, "old", NonZeroU32::MIN)?.is_empty());
    Ok(())
}

#[cfg(unix)]
#[test]
fn read_only_rejects_symlinked_database_and_parent() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::symlink;

    let directory = tempdir()?;
    let root = directory.path().canonicalize()?;
    let path = root.join("memory.sqlite");
    drop(MemoryStore::open(&path)?);
    drop(MemoryStore::open_read_only(&path)?);
    symlink(&path, root.join("link.sqlite"))?;
    symlink(&root, root.join("alias"))?;
    assert!(MemoryStore::open_read_only(root.join("link.sqlite")).is_err());
    assert!(MemoryStore::open_read_only(root.join("alias/memory.sqlite")).is_err());
    Ok(())
}

#[test]
fn every_operation_uses_the_exact_scope() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempdir()?;
    let store = MemoryStore::open(directory.path().join("memory.sqlite"))?;
    let first = ScopeId::new("project:main")?;
    let second = ScopeId::new("project")?;
    let subject = ScopeId::new("review")?;
    let scopes = [
        MemoryScope::User,
        MemoryScope::Project(subject.clone()),
        MemoryScope::Team(subject.clone()),
        MemoryScope::Worktree {
            project: first.clone(),
            worktree: subject.clone(),
        },
        MemoryScope::Worktree {
            project: second.clone(),
            worktree: ScopeId::new("main:review")?,
        },
        MemoryScope::Worktree {
            project: second.clone(),
            worktree: subject.clone(),
        },
        MemoryScope::Agent {
            project: first,
            agent: subject.clone(),
        },
        MemoryScope::Agent {
            project: second.clone(),
            agent: subject,
        },
        MemoryScope::Agent {
            project: second,
            agent: ScopeId::new("builder")?,
        },
    ];

    for scope in &scopes {
        store.insert(&entry(scope.clone(), "same-id", "same text")?)?;
    }

    let mut revised = entry(scopes[0].clone(), "same-id", "different text")?;
    revised.provenance.source = MemorySource::Hypothesis;
    revised.provenance.reference = None;
    assert!(store.update(&revised)?);
    assert_eq!(store.get(&scopes[0], &revised.id)?, Some(revised.clone()));
    assert!(store.delete(&scopes[0], &revised.id)?);
    assert!(store.search(&scopes[0], "", NonZeroU32::MIN)?.is_empty());

    let limit = NonZeroU32::new(10).ok_or("limit")?;
    for scope in &scopes[1..] {
        let expected = entry(scope.clone(), "same-id", "same text")?;
        assert_eq!(store.get(scope, &expected.id)?, Some(expected.clone()));
        assert_eq!(
            store.search(scope, "text", limit)?,
            std::slice::from_ref(&expected)
        );
        assert_eq!(
            store.recall(scope, "Where is the TEXT?", limit)?,
            [expected]
        );
    }
    Ok(())
}

#[test]
fn recall_ranks_by_distinct_terms_source_and_recency() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempdir()?;
    let store = MemoryStore::open(directory.path().join("memory.sqlite"))?;
    let scope = MemoryScope::Project(ScopeId::new("p")?);
    let limit = NonZeroU32::new(6).unwrap();
    for (id, text, source, timestamp) in [
        ("user-new", "РЕЛИЗ через зеркало", MemorySource::User, 3),
        ("user-old", "Для релиза своё зеркало", MemorySource::User, 2),
        (
            "observed",
            "Релиз использует зеркало",
            MemorySource::Code,
            4,
        ),
        ("one-match", "Релиз запланирован", MemorySource::User, 5),
        ("noise", "Please explain this", MemorySource::User, 6),
    ] {
        let mut note = entry(scope.clone(), id, text)?;
        note.provenance.source = source;
        note.provenance.recorded_at_unix_ms = timestamp;
        store.insert(&note)?;
    }
    let recalled = store.recall(&scope, "Please: РЕЛИЗ релиз, зеркало?", limit)?;
    assert_eq!(
        recalled
            .iter()
            .map(|note| note.id.as_str())
            .collect::<Vec<_>>(),
        ["user-new", "user-old", "observed", "one-match"],
    );
    assert!(store.recall(&scope, "Please, this", limit)?.is_empty());
    Ok(())
}

#[test]
fn duplicate_writes_leave_original_data_intact() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempdir()?;
    let path = directory.path().join("memory.sqlite");
    let store = MemoryStore::open(&path)?;
    let other_connection = MemoryStore::open(&path)?;
    let scope = MemoryScope::User;
    let first = entry(scope.clone(), "first", "first note")?;
    let second = entry(scope.clone(), "second", "second note")?;
    store.insert(&first)?;
    other_connection.insert(&second)?;

    assert!(matches!(
        other_connection.insert(&first),
        Err(MemoryError::DuplicateEntry)
    ));
    assert!(matches!(
        store.insert(&entry(scope.clone(), "first", "different note")?),
        Err(MemoryError::DuplicateEntry)
    ));
    assert!(matches!(
        other_connection.insert(&entry(scope.clone(), "third", "first note")?),
        Err(MemoryError::DuplicateEntry)
    ));
    let mut conflicting_edit = entry(scope.clone(), "second", "first note")?;
    conflicting_edit.provenance.recorded_at_unix_ms = 99;
    assert!(matches!(
        store.update(&conflicting_edit),
        Err(MemoryError::DuplicateEntry)
    ));
    let contents = other_connection.search(&scope, "note", NonZeroU32::new(10).ok_or("limit")?)?;
    assert_eq!(contents, [first, second]);
    Ok(())
}

#[test]
fn conditional_update_checks_each_editable_field() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempdir()?;
    let path = directory.path().join("memory.sqlite");
    let mut editor = MemoryStore::open(&path)?;
    let writer = MemoryStore::open(&path)?;
    let mut original = entry(MemoryScope::User, "review", "Старый совет")?;
    original.provenance.reference = None;
    writer.insert(&original)?;
    let expected = editor
        .get(&original.scope, &original.id)?
        .ok_or("missing note before edit")?;

    let mut changed_text = expected.clone();
    changed_text.text = "старый совет".to_owned();
    let mut changed_source = expected.clone();
    changed_source.provenance.source = MemorySource::Code;
    let mut changed_reference = expected.clone();
    changed_reference.provenance.reference = Some(String::new());
    let mut changed_time = expected.clone();
    changed_time.provenance.recorded_at_unix_ms += 1;

    for current in [
        changed_text,
        changed_source,
        changed_reference,
        changed_time,
    ] {
        assert!(writer.update(&current)?);
        assert_eq!(
            editor.update_if_unchanged(&expected, "Моя правка", &expected.provenance)?,
            MemoryUpdateOutcome::Conflict,
        );
        assert_eq!(writer.get(&current.scope, &current.id)?, Some(current));
    }

    let latest = editor
        .get(&original.scope, &original.id)?
        .ok_or("missing note after conflict")?;
    let mut revised = latest.clone();
    revised.text = "Новый совет".to_owned();
    revised.provenance = Provenance {
        source: MemorySource::Hypothesis,
        reference: Some("session-2/message-3".to_owned()),
        recorded_at_unix_ms: 100,
    };
    assert_eq!(
        editor.update_if_unchanged(&latest, &revised.text, &revised.provenance)?,
        MemoryUpdateOutcome::Updated,
    );
    assert!(
        writer
            .search(&original.scope, "старый", NonZeroU32::MIN)?
            .is_empty()
    );
    assert_eq!(
        writer.search(&original.scope, "НОВЫЙ", NonZeroU32::MIN)?,
        [revised]
    );
    Ok(())
}

#[test]
fn conditional_update_does_not_overwrite_duplicates_or_recreate_deleted_entries()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempdir()?;
    let path = directory.path().join("memory.sqlite");
    let mut editor = MemoryStore::open(&path)?;
    let writer = MemoryStore::open(&path)?;
    let expected = entry(MemoryScope::User, "first", "first note")?;
    let duplicate = entry(expected.scope.clone(), "second", "second note")?;
    let same_id_elsewhere = entry(
        MemoryScope::Team(ScopeId::new("team")?),
        "first",
        "first note",
    )?;
    editor.insert(&expected)?;
    writer.insert(&duplicate)?;
    writer.insert(&same_id_elsewhere)?;

    assert!(matches!(
        editor.update_if_unchanged(&expected, &duplicate.text, &duplicate.provenance),
        Err(MemoryError::DuplicateEntry)
    ));
    assert!(matches!(
        editor.update_if_unchanged(&expected, " ", &duplicate.provenance),
        Err(MemoryError::InvalidText)
    ));
    assert_eq!(
        writer.get(&expected.scope, &expected.id)?,
        Some(expected.clone())
    );
    assert_eq!(
        writer.get(&duplicate.scope, &duplicate.id)?,
        Some(duplicate.clone())
    );

    assert!(writer.delete(&expected.scope, &expected.id)?);
    assert_eq!(
        editor.update_if_unchanged(&expected, "replacement", &expected.provenance)?,
        MemoryUpdateOutcome::NotFound,
    );
    assert_eq!(writer.get(&expected.scope, &expected.id)?, None);
    assert_eq!(
        writer.get(&same_id_elsewhere.scope, &same_id_elsewhere.id)?,
        Some(same_id_elsewhere),
    );
    Ok(())
}

#[test]
fn conditional_delete_checks_the_snapshot_in_its_exact_scope()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempdir()?;
    let path = directory.path().join("memory.sqlite");
    let mut editor = MemoryStore::open(&path)?;
    let writer = MemoryStore::open(&path)?;
    let original = entry(MemoryScope::User, "review", "Совет")?;
    let same_id_elsewhere = MemoryEntry {
        scope: MemoryScope::Project(ScopeId::new("agentor")?),
        ..original.clone()
    };
    writer.insert(&original)?;
    writer.insert(&same_id_elsewhere)?;
    let expected = editor
        .get(&original.scope, &original.id)?
        .ok_or("missing note before confirmation")?;

    let mut updated = original;
    updated.provenance.reference = None;
    assert!(writer.update(&updated)?);
    assert_eq!(
        editor.delete_if_unchanged(&expected)?,
        MemoryDeleteOutcome::Conflict,
    );
    let latest = editor
        .get(&updated.scope, &updated.id)?
        .ok_or("missing note after conflict")?;
    assert_eq!(latest, updated);

    assert_eq!(
        editor.delete_if_unchanged(&latest)?,
        MemoryDeleteOutcome::Deleted,
    );
    assert_eq!(writer.get(&latest.scope, &latest.id)?, None);
    assert_eq!(
        editor.delete_if_unchanged(&latest)?,
        MemoryDeleteOutcome::NotFound,
    );
    assert_eq!(
        writer.get(&same_id_elsewhere.scope, &same_id_elsewhere.id)?,
        Some(same_id_elsewhere),
    );
    Ok(())
}

#[test]
fn search_matches_literal_substrings_and_applies_the_limit()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempdir()?;
    let store = MemoryStore::open(directory.path().join("memory.sqlite"))?;
    let scope = MemoryScope::User;
    let old = entry(scope.clone(), "aaa", "Сборка: 10%_готово")?;
    let mut new = entry(scope.clone(), "zzz", "Результат СБОРКИ: 90%_готово")?;
    new.provenance.recorded_at_unix_ms = 123;
    store.insert(&old)?;
    store.insert(&new)?;
    store.insert(&entry(scope.clone(), "other", "Сборка: 100 готово")?)?;

    let two = NonZeroU32::new(2).ok_or("limit")?;
    assert_eq!(
        store.search(&scope, "БОРК", NonZeroU32::MIN)?,
        [new.clone()]
    );
    assert_eq!(store.search(&scope, "%_ГОТОВО", two)?, [new, old]);
    assert!(store.search(&scope, "' OR 1=1 --", two)?.is_empty());
    Ok(())
}

#[test]
fn validates_inputs_and_rejects_foreign_or_newer_databases()
-> Result<(), Box<dyn std::error::Error>> {
    assert!(matches!(
        MemoryId::new(""),
        Err(MemoryError::InvalidMemoryId)
    ));
    assert!(matches!(
        ScopeId::new("a\0b"),
        Err(MemoryError::InvalidScopeId)
    ));
    assert!(matches!(
        MemoryStore::open(":memory:"),
        Err(MemoryError::InvalidPath)
    ));

    let directory = tempdir()?;
    let path = directory.path().join("memory.sqlite");
    {
        let store = MemoryStore::open(&path)?;
        assert!(matches!(
            store.insert(&entry(MemoryScope::User, "invalid", "\t \n")?),
            Err(MemoryError::InvalidText)
        ));
    }
    rusqlite::Connection::open(&path)?.pragma_update(None, "user_version", 5)?;
    assert!(matches!(
        MemoryStore::open(&path),
        Err(MemoryError::UnsupportedSchemaVersion { found: 5 })
    ));

    let foreign = directory.path().join("foreign.sqlite");
    rusqlite::Connection::open(&foreign)?.execute("CREATE TABLE data (id TEXT)", [])?;
    assert!(matches!(
        MemoryStore::open(foreign),
        Err(MemoryError::NotMemoryDatabase)
    ));
    Ok(())
}
