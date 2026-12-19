use agentor_memory::{
    AutomaticOutcome::{Disabled, Duplicate, Inserted, Protected, Stale, Unchanged, Updated},
    MemoryDeleteOutcome, MemoryEntry, MemoryError, MemoryId, MemoryScope, MemorySource,
    MemoryStore, MemoryUpdateOutcome, Provenance, ScopeId,
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn deferred_capture_does_not_cross_revocation_or_overtake_newer_turns() -> TestResult {
    use agentor_memory::CaptureAdmission;
    let directory = tempdir()?;
    let db = directory.path().join("memory.sqlite");
    let old = decision("old decision", "turn 1 line 1", 100)?;
    let scope = &old.scope;
    let store = MemoryStore::open(&db)?;
    store.initialize_capture_scope(scope)?;
    let (permit, watermark) = store.capture_anchor(scope)?.unwrap();
    let lock = rusqlite::Connection::open(&db)?;
    lock.execute_batch("BEGIN IMMEDIATE")?;
    assert_eq!(store.capture_anchor(scope)?, Some((permit, watermark)));
    assert!(
        store
            .reserve_capture_matching(scope, 100, Some(&permit))
            .is_err()
    );
    lock.execute_batch("ROLLBACK")?;
    drop(store);
    let store = MemoryStore::open(&db)?;
    let entries = std::slice::from_ref(&old);
    let deliver = |turn, permit: &[u8; 16], watermark| {
        store.enqueue_deferred_capture(scope, turn, entries, permit, watermark)
    };
    assert_eq!(
        deliver("initial", &permit, watermark)?,
        CaptureAdmission::Queued
    );
    assert_eq!(
        deliver("initial", &permit, watermark)?,
        CaptureAdmission::AlreadySeen
    );
    let (permit, watermark) = store.capture_anchor(scope)?.unwrap();
    store
        .reserve_capture_matching(scope, 101, Some(&permit))?
        .unwrap();
    assert_eq!(
        deliver("superseded", &permit, watermark)?,
        CaptureAdmission::Disabled
    );
    let (permit, watermark) = store.capture_anchor(scope)?.unwrap();
    store.set_automatic_enabled(scope, false)?;
    store.set_automatic_enabled(scope, true)?;
    assert_eq!(
        deliver("revoked", &permit, watermark)?,
        CaptureAdmission::Disabled
    );
    assert!(store.resume_capture(scope, || false)?.is_none());
    Ok(())
}

#[test]
fn capture_restarts_at_atomic_boundary_and_honors_intervening_deletion() -> TestResult {
    use agentor_memory::CaptureAdmission::{AlreadySeen, Queued};
    let directory = tempdir()?;
    let db = directory.path().join("memory.sqlite");
    let scope = MemoryScope::Worktree {
        project: ScopeId::new("p")?,
        worktree: ScopeId::new("a")?,
    };
    let other = MemoryScope::Worktree {
        project: ScopeId::new("p")?,
        worktree: ScopeId::new("b")?,
    };
    let mut entries = Vec::new();
    for i in 0..23 {
        let mut entry = decision(&format!("choice {i}"), &format!("turn 1 line {i}"), 100)?;
        entry.scope = scope.clone();
        entry.id = MemoryId::new(format!("topic-{i}"))?;
        entries.push(entry);
    }
    let store = MemoryStore::open(&db)?;
    assert_eq!(store.enqueue_capture(&scope, "one", &entries)?, Queued);
    let first = store.resume_capture(&scope, || false)?.unwrap();
    assert_eq!(first.cursor, 16);
    let calls = std::cell::Cell::new(0);
    assert!(
        store
            .resume_capture(&scope, || {
                calls.set(calls.get() + 1);
                calls.get() > 3
            })?
            .is_none()
    );
    drop(store);
    let store = MemoryStore::open(&db)?;
    assert!(store.get(&scope, &entries[16].id)?.is_none());
    assert!(store.resume_capture(&other, || false)?.is_none());
    assert_eq!(store.enqueue_capture(&scope, "one", &entries)?, AlreadySeen);
    store.insert(&entries[17])?;
    store.delete(&scope, &entries[17].id)?;
    let last = store.resume_capture(&scope, || false)?.unwrap();
    assert_eq!(last.cursor, 23);
    assert_eq!(last.outcomes.len(), 7);
    assert_eq!(last.outcomes[1].1, Protected);
    assert_eq!(store.get(&scope, &entries[17].id)?, None);
    assert_eq!(
        store.get(&scope, &entries[22].id)?.as_ref(),
        Some(&entries[22])
    );
    assert_eq!(store.enqueue_capture(&scope, "one", &entries)?, AlreadySeen);
    assert!(store.resume_capture(&scope, || false)?.is_none());
    Ok(())
}

#[test]
fn disabling_discards_payload_and_reenable_does_not_replay() -> TestResult {
    use agentor_memory::CaptureAdmission;
    let directory = tempdir()?;
    let db = directory.path().join("memory.sqlite");
    let store = MemoryStore::open(&db)?;
    let entries = [decision("pending", "turn 1", 12)?];
    let scope = &entries[0].scope;
    store.enqueue_capture(scope, "one", &entries)?;
    store.set_automatic_enabled(scope, false)?;
    assert_eq!(
        store.enqueue_capture(scope, "two", &entries)?,
        CaptureAdmission::Disabled
    );
    drop(store);
    let store = MemoryStore::open(&db)?;
    store.set_automatic_enabled(scope, true)?;
    for turn in ["one", "two"] {
        assert_eq!(
            store.enqueue_capture(scope, turn, &entries)?,
            CaptureAdmission::AlreadySeen
        );
    }
    assert!(store.resume_capture(scope, || false)?.is_none());
    assert!(store.get(scope, &entries[0].id)?.is_none());
    Ok(())
}

#[test]
fn reserved_capture_replay_keeps_original_observation_order() -> TestResult {
    use agentor_memory::CaptureAdmission::Queued;
    let directory = tempdir()?;
    let db = directory.path().join("memory.sqlite");
    let store = MemoryStore::open(&db)?;
    let mut first = decision("old choice", "older committed turn", 42)?;
    let mut second = decision("new choice", "newer committed turn", 42)?;
    let scope = first.scope.clone();
    let (permit, older) = store.reserve_capture(&scope, 42)?.unwrap();
    let (second_permit, newer) = store.reserve_capture(&scope, 42)?.unwrap();
    assert_eq!(permit, second_permit);
    assert!(newer > older);
    first.provenance.recorded_at_unix_ms = older;
    second.provenance.recorded_at_unix_ms = newer;
    assert_eq!(
        store.enqueue_reserved_capture(&scope, "second", &[second.clone()], &permit)?,
        Queued
    );
    store.resume_capture(&scope, || false)?.unwrap();
    drop(store);
    let store = MemoryStore::open(&db)?;
    assert_eq!(
        store.enqueue_reserved_capture(&scope, "first", &[first], &permit)?,
        Queued
    );
    assert_eq!(
        store.resume_capture(&scope, || false)?.unwrap().outcomes,
        vec![(MemorySource::User, Stale)]
    );
    assert_eq!(store.get(&scope, &second.id)?, Some(second));
    Ok(())
}

fn decision(text: &str, reference: &str, time: i64) -> Result<MemoryEntry, MemoryError> {
    Ok(MemoryEntry {
        scope: MemoryScope::Project(ScopeId::new("project")?),
        id: MemoryId::new("user-decision-storage")?,
        text: text.to_owned(),
        provenance: Provenance {
            source: MemorySource::User,
            reference: Some(reference.to_owned()),
            recorded_at_unix_ms: time,
        },
    })
}

#[test]
fn formatting_variants_do_not_duplicate_hypotheses_or_suppress_corrections() -> TestResult {
    let directory = tempdir()?;
    let store = MemoryStore::open(directory.path().join("memory.sqlite"))?;
    let first = decision("Use SQLite.", "turn-1", 10)?;
    let mut variant = decision("USE  SQLITE", "turn-2", 20)?;
    variant.id = MemoryId::new("variant")?;
    variant.provenance.source = MemorySource::Hypothesis;
    assert_eq!(store.apply_automatic(&first)?, Inserted);
    assert_eq!(store.apply_automatic(&variant)?, Duplicate);
    variant.text = "Do not use SQLite.".into();
    variant.provenance.reference = Some("turn-3".into());
    assert_eq!(store.apply_automatic(&variant)?, Inserted);
    let correction = decision("Use  SQLite", "turn-4", 40)?;
    assert_eq!(store.apply_automatic(&correction)?, Updated);
    Ok(())
}

#[test]
fn model_writes_cannot_recreate_a_deleted_id() -> TestResult {
    let directory = tempdir()?;
    let store = MemoryStore::open(directory.path().join("memory.sqlite"))?;
    let mut note = decision("Use files", "turn-1", 10)?;
    note.provenance.source = MemorySource::Hypothesis;
    assert!(store.insert_observation(&note)?);
    assert!(store.delete(&note.scope, &note.id)?);
    assert!(!store.insert_observation(&note)?);
    assert!(store.get(&note.scope, &note.id)?.is_none());
    store.insert(&note)?;
    Ok(())
}

#[test]
fn explicit_confirmation_supersedes_only_automatic_hypotheses() -> TestResult {
    let directory = tempdir()?;
    let store = MemoryStore::open(directory.path().join("memory.sqlite"))?;
    let old = decision("Use files", "turn-1", 10)?;
    let confirmed = decision("Use SQLite", "turn-3", 30)?;
    let mut hypothesis = decision("Use SQLite", "turn-2", 20)?;
    hypothesis.id = MemoryId::new("hypothesis")?;
    hypothesis.provenance.source = MemorySource::Hypothesis;
    assert_eq!(store.apply_automatic(&old)?, Inserted);
    assert_eq!(store.apply_automatic(&hypothesis)?, Inserted);
    assert_eq!(store.apply_automatic(&confirmed)?, Updated);
    assert_eq!(store.get(&confirmed.scope, &confirmed.id)?, Some(confirmed));
    assert_eq!(store.apply_automatic(&hypothesis)?, Protected);
    Ok(())
}

#[test]
fn revisions_require_authority_freshness_and_a_new_source_reference() -> TestResult {
    let directory = tempdir()?;
    let path = directory.path().join("memory.sqlite");
    let first = decision("Use files", "turn-1", 10)?;
    let second = decision("Use SQLite", "turn-2", 20)?;
    {
        let store = MemoryStore::open(&path)?;
        assert_eq!(store.apply_automatic(&first)?, Inserted);
        assert_eq!(store.apply_automatic(&first)?, Unchanged);
        assert_eq!(store.apply_automatic(&second)?, Updated);
    }
    let store = MemoryStore::open(&path)?;
    assert_eq!(store.apply_automatic(&first)?, Stale);
    let mut replay = first.clone();
    replay.provenance.recorded_at_unix_ms = 30;
    assert_eq!(store.apply_automatic(&replay)?, Stale);
    assert_eq!(
        store.apply_automatic(&decision("Use files", "turn-0", 9)?)?,
        Stale
    );
    assert_eq!(
        store.apply_automatic(&decision("Use MySQL", "turn-tie", 20)?)?,
        Stale
    );
    assert_eq!(
        store.apply_automatic(&decision("Use SQLite", "turn-3", 30)?)?,
        Unchanged
    );
    assert_eq!(
        store.apply_automatic(&decision("Use MySQL", "turn-late", 25)?)?,
        Stale
    );
    assert_eq!(store.get(&first.scope, &first.id)?, Some(second.clone()));

    let mut hypothesis = decision("Use a text file", "turn-4", 40)?;
    hypothesis.provenance.source = MemorySource::Hypothesis;
    assert_eq!(store.apply_automatic(&hypothesis)?, Protected);
    let third = decision("Use an embedded database", "turn-5", 50)?;
    assert_eq!(store.apply_automatic(&third)?, Updated);
    assert_eq!(
        store.apply_automatic(&decision("Use SQLite", "turn-3", 60)?)?,
        Stale
    );
    assert_eq!(store.get(&first.scope, &first.id)?, Some(third));
    Ok(())
}

#[test]
fn concurrent_writers_keep_the_newest_revision() -> TestResult {
    use std::sync::Barrier;
    use std::thread;

    let directory = tempdir()?;
    let path = directory.path().join("memory.sqlite");
    let store = MemoryStore::open(&path)?;
    let initial = decision("Use files", "turn-1", 10)?;
    let older = decision("Use MySQL", "turn-2", 20)?;
    let newest = decision("Use SQLite", "turn-3", 30)?;
    assert_eq!(store.apply_automatic(&initial)?, Inserted);
    let barrier = Barrier::new(2);
    // Open both connections before the barrier so a setup failure cannot deadlock it.
    let other = MemoryStore::open(&path)?;
    thread::scope(|threads| -> TestResult {
        let worker_barrier = &barrier;
        let writer = threads.spawn(move || {
            worker_barrier.wait();
            other.apply_automatic(&older)
        });
        barrier.wait();
        assert_eq!(store.apply_automatic(&newest)?, Updated);
        assert!(matches!(
            writer.join().map_err(|_| "writer panicked")??,
            Stale | Updated
        ));
        Ok(())
    })?;
    assert_eq!(store.get(&newest.scope, &newest.id)?, Some(newest));
    Ok(())
}

#[test]
fn background_history_resumes_and_only_retires_automatic_hypotheses() -> TestResult {
    let directory = tempdir()?;
    let path = directory.path().join("memory.sqlite");
    let mut old = decision("Use SQLite for durable project state", "turn-1", 10)?;
    old.id = MemoryId::new("z-old")?;
    old.provenance.source = MemorySource::Hypothesis;
    let keep = decision("Use SQLite for durable project state.", "turn-2", 20)?;
    {
        let store = MemoryStore::open(&path)?;
        assert_eq!(store.apply_automatic(&old)?, Inserted);
        store.insert(&keep)?;
        for i in 0..32 {
            let mut note = decision(&format!("Unrelated decision {i}"), "turn-3", 30)?;
            note.id = MemoryId::new(format!("a-{i}"))?;
            store.insert(&note)?;
        }
        assert_eq!(store.consolidate_history_page(&old.scope, || false)?, 0);
    }
    let store = MemoryStore::open(&path)?;
    let calls = std::cell::Cell::new(0);
    assert_eq!(
        store.consolidate_history_page(&old.scope, || {
            calls.set(calls.get() + 1);
            calls.get() == 4
        })?,
        0
    );
    assert!(store.get(&old.scope, &old.id)?.is_some());
    assert_eq!(store.consolidate_history_page(&old.scope, || false)?, 1);
    assert_eq!(store.get(&old.scope, &old.id)?, None);
    assert_eq!(store.get(&keep.scope, &keep.id)?, Some(keep));
    assert_eq!(store.apply_automatic(&old)?, Protected);
    Ok(())
}

#[test]
fn consolidation_tombstones_the_retired_automatic_observation() -> TestResult {
    let directory = tempdir()?;
    let path = directory.path().join("memory.sqlite");
    let retained = decision("Use SQLite for durable project state", "turn-1", 10)?;
    let mut retired = decision("Maybe use SQLite", "turn-2", 20)?;
    retired.id = MemoryId::new("decision-sqlite")?;
    retired.provenance.source = MemorySource::Hypothesis;
    {
        let mut store = MemoryStore::open(&path)?;
        store.insert(&retained)?;
        assert_eq!(store.apply_automatic(&retired)?, Inserted);
        let preview = store
            .preview_consolidation(&retired.scope, &retained.id, &retired.id)?
            .ok_or("missing consolidation preview")?;
        assert!(store.apply_consolidation(preview)?);
    }
    let store = MemoryStore::open(&path)?;
    assert_eq!(store.apply_automatic(&retired)?, Protected);
    assert_eq!(store.get(&retired.scope, &retired.id)?, None);
    assert_eq!(store.get(&retained.scope, &retained.id)?, Some(retained));
    Ok(())
}

#[test]
fn manual_update_and_deletion_protect_the_topic_across_reopens() -> TestResult {
    let directory = tempdir()?;
    let path = directory.path().join("memory.sqlite");
    let first = decision("Use SQLite", "turn-1", 10)?;
    let next = decision("Use files", "turn-2", 20)?;
    let mut direct_update = decision("Decide release format", "turn-1", 10)?;
    direct_update.id = MemoryId::new("user-decision-format")?;
    let mut direct_delete = decision("Decide terminal appearance", "turn-1", 10)?;
    direct_delete.id = MemoryId::new("user-decision-terminal")?;
    {
        let mut store = MemoryStore::open(&path)?;
        assert_eq!(store.apply_automatic(&first)?, Inserted);
        assert_eq!(store.apply_automatic(&direct_update)?, Inserted);
        assert_eq!(store.apply_automatic(&direct_delete)?, Inserted);
        assert!(store.update(&direct_update)?); // Even an explicit identical edit protects ownership.
        assert!(store.delete(&direct_delete.scope, &direct_delete.id)?);
        assert_eq!(
            store.update_if_unchanged(&first, "Use files (manual edit)", &first.provenance)?,
            MemoryUpdateOutcome::Updated
        );
    }
    {
        let mut store = MemoryStore::open(&path)?;
        assert_eq!(store.apply_automatic(&next)?, Protected);
        assert_eq!(store.apply_automatic(&direct_update)?, Protected);
        assert_eq!(store.apply_automatic(&direct_delete)?, Protected);
        let updated = store
            .get(&first.scope, &first.id)?
            .ok_or("missing manual edit")?;
        assert_eq!(updated.text, "Use files (manual edit)");
        assert_eq!(
            store.delete_if_unchanged(&updated)?,
            MemoryDeleteOutcome::Deleted
        );
    }
    let store = MemoryStore::open(&path)?;
    assert_eq!(store.apply_automatic(&first)?, Protected);
    assert_eq!(store.apply_automatic(&next)?, Protected);
    assert_eq!(store.get(&first.scope, &first.id)?, None);
    // The tombstone blocks automatic writes, not explicit manual recreation.
    store.insert(&next)?;
    assert_eq!(store.get(&first.scope, &first.id)?, Some(next));
    Ok(())
}

#[test]
fn rejected_edits_and_invalid_observations_do_not_claim_the_topic() -> TestResult {
    let directory = tempdir()?;
    let store = MemoryStore::open(directory.path().join("memory.sqlite"))?;
    let original = decision("Use files", "turn-1", 10)?;
    let replacement = decision("Use SQLite", "turn-2", 20)?;
    let mut manual = decision("Use SQLite", "manual", 5)?;
    manual.id = MemoryId::new("manual-storage-choice")?;
    store.insert(&manual)?;
    assert_eq!(store.apply_automatic(&original)?, Inserted);
    assert_eq!(store.apply_automatic(&replacement)?, Duplicate);
    assert!(matches!(
        store.update(&replacement),
        Err(MemoryError::DuplicateEntry)
    ));
    assert_eq!(
        store.get(&original.scope, &original.id)?,
        Some(original.clone())
    );
    assert!(store.delete(&manual.scope, &manual.id)?);
    assert_eq!(store.apply_automatic(&replacement)?, Stale);

    let invalid = decision("   ", "turn-3", 30)?;
    assert!(matches!(
        store.apply_automatic(&invalid),
        Err(MemoryError::InvalidText)
    ));
    let corrected = decision("Use SQLite", "turn-3", 30)?;
    assert_eq!(store.apply_automatic(&corrected)?, Updated);
    assert_eq!(store.get(&corrected.scope, &corrected.id)?, Some(corrected));
    Ok(())
}

#[test]
fn history_respects_preferences_manual_notes_and_scope() -> TestResult {
    let directory = tempdir()?;
    let store = MemoryStore::open(directory.path().join("memory.sqlite"))?;
    let mut old = decision("Preserve local overrides", "turn-1", 10)?;
    old.provenance.source = MemorySource::Hypothesis;
    assert_eq!(store.apply_automatic(&old)?, Inserted);
    let mut other = decision("Preserve local overrides.", "turn-2", 20)?;
    other.id = MemoryId::new("other")?;
    other.scope = MemoryScope::Worktree {
        project: ScopeId::new("project")?,
        worktree: ScopeId::new("branch")?,
    };
    store.insert(&other)?;
    assert_eq!(store.consolidate_history_page(&old.scope, || false)?, 0);
    other.scope = old.scope.clone();
    store.insert(&other)?;
    store.set_automatic_enabled(&old.scope, false)?;
    assert_eq!(store.consolidate_history_page(&old.scope, || false)?, 0);
    assert!(store.get(&old.scope, &old.id)?.is_some());
    store.set_automatic_enabled(&old.scope, true)?;
    assert_eq!(store.consolidate_history_page(&old.scope, || false)?, 1);
    old.id = MemoryId::new("manual")?;
    store.insert(&old)?;
    assert_eq!(store.consolidate_history_page(&old.scope, || false)?, 0);
    assert!(store.get(&old.scope, &old.id)?.is_some());
    Ok(())
}

#[test]
fn automatic_preferences_are_persistent_and_scope_local() -> TestResult {
    let directory = tempdir()?;
    let path = directory.path().canonicalize()?.join("memory.sqlite");
    let mut other_scope = decision("Use SQLite", "turn-1", 10)?;
    let entry = other_scope.clone();
    other_scope.scope = MemoryScope::Worktree {
        project: ScopeId::new("project")?,
        worktree: ScopeId::new("branch")?,
    };
    {
        let store = MemoryStore::open(&path)?;
        assert!(store.automatic_enabled(&entry.scope)?);
        store.set_automatic_enabled(&entry.scope, false)?;
    }
    let reader = MemoryStore::open_read_only(&path)?;
    assert!(!reader.automatic_enabled(&entry.scope)?);
    let store = MemoryStore::open(&path)?;
    assert_eq!(store.apply_automatic(&entry)?, Disabled);
    assert_eq!(store.apply_automatic(&other_scope)?, Inserted);
    assert_eq!(store.get(&entry.scope, &entry.id)?, None);
    store.set_automatic_enabled(&entry.scope, true)?;
    assert!(reader.automatic_enabled(&entry.scope)?);
    assert_eq!(store.apply_automatic(&entry)?, Inserted);
    Ok(())
}

#[test]
fn v1_remains_readable_and_migrates_without_claiming_legacy_entries() -> TestResult {
    let directory = tempdir()?;
    let path = directory.path().canonicalize()?.join("memory.sqlite");
    let legacy = decision("Use files", "turn-1", 10)?;
    {
        let connection = rusqlite::Connection::open(&path)?;
        connection.pragma_update(None, "application_id", i32::from_be_bytes(*b"AGMM"))?;
        connection.pragma_update(None, "user_version", 1)?;
        connection.execute_batch(
            "CREATE TABLE entries (
                 scope_kind TEXT NOT NULL, scope_namespace TEXT NOT NULL,
                 scope_subject TEXT NOT NULL, id TEXT NOT NULL,
                 text TEXT NOT NULL, search_text TEXT NOT NULL,
                 source TEXT NOT NULL CHECK (source IN ('user', 'code', 'hypothesis')),
                 source_reference TEXT, recorded_at_unix_ms INTEGER NOT NULL,
                 PRIMARY KEY (scope_kind, scope_namespace, scope_subject, id),
                 UNIQUE (scope_kind, scope_namespace, scope_subject, text)
             ) STRICT;
             INSERT INTO entries VALUES ('project', '', 'project', 'user-decision-storage',
                 'Use files', 'use files', 'user', 'turn-1', 10);",
        )?;
    }
    {
        let reader = MemoryStore::open_read_only(&path)?;
        assert_eq!(reader.get(&legacy.scope, &legacy.id)?, Some(legacy.clone()));
        assert!(reader.automatic_enabled(&legacy.scope)?);
    }
    let store = MemoryStore::open(&path)?;
    let mut next = decision("Use SQLite", "turn-2", 20)?;
    assert_eq!(store.apply_automatic(&next)?, Protected);
    assert_eq!(store.get(&legacy.scope, &legacy.id)?, Some(legacy));
    next.id = MemoryId::new("user-decision-cache")?;
    assert_eq!(store.apply_automatic(&next)?, Inserted);
    Ok(())
}
