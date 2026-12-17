use agentor_workspace::{
    InvalidSnapshotPath, SnapshotChange, SnapshotDiffError, SnapshotDifference, SnapshotEntry,
    SnapshotPath, SnapshotPlan, SnapshotPlanError, SnapshotTransition, StrictTransferError,
};

fn entry(path: &str, change: SnapshotChange) -> Result<SnapshotEntry, InvalidSnapshotPath> {
    Ok(SnapshotEntry {
        path: SnapshotPath::new(path)?,
        change,
    })
}

#[test]
fn rejects_ambiguous_relative_paths_on_all_platforms() {
    for path in [
        "",
        "/rooted",
        "./file",
        "dir/./file",
        "dir/../file",
        "dir//file",
        "dir/",
        "dir\\file",
        "C:file",
        "C:/file",
        "//host/share/file",
        "file:stream",
        "file\0",
        "file\n",
        "file?",
        "dir./file",
        "dir /file",
        "dir/nul.txt",
        "CON .txt",
        "com¹.log",
        "lpt9",
        ".git",
        "nested/.GIT/config",
    ] {
        assert_eq!(
            SnapshotPath::new(path),
            Err(InvalidSnapshotPath { path: path.into() })
        );
    }
}

#[cfg(unix)]
#[test]
fn rejects_non_utf8_without_replacing_bytes() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    let path = Path::new(OsStr::from_bytes(b"file-\xff"));
    assert_eq!(
        SnapshotPath::new(path),
        Err(InvalidSnapshotPath {
            path: path.to_owned(),
        })
    );
}

#[test]
fn plan_preserves_payloads_in_stable_lexical_order() -> Result<(), Box<dyn std::error::Error>> {
    let binary = entry("тест/.данные", SnapshotChange::Contents(vec![0, 255]))?;
    let removed = entry("dir name/old.txt", SnapshotChange::Delete)?;
    let empty = entry("FILE", SnapshotChange::Contents(vec![]))?;
    let lower = entry("file", SnapshotChange::Contents(vec![1]))?;

    let plan = SnapshotPlan::new([
        binary.clone(),
        removed.clone(),
        lower.clone(),
        empty.clone(),
    ])?;
    let ordered = [empty, removed, lower, binary];
    assert_eq!(plan.entries(), &ordered);
    assert_eq!(plan, SnapshotPlan::new(ordered)?);
    assert!(SnapshotPlan::new([])?.entries().is_empty());
    Ok(())
}

#[test]
fn rejects_duplicate_paths_even_with_different_states() -> Result<(), InvalidSnapshotPath> {
    let removed = entry("dir/file", SnapshotChange::Delete)?;
    let written = entry("dir/file", SnapshotChange::Contents(vec![]))?;

    assert_eq!(
        SnapshotPlan::new([removed.clone(), written]),
        Err(SnapshotPlanError::Duplicate { path: removed.path })
    );
    Ok(())
}

#[test]
fn rejects_file_ancestors_even_with_an_intervening_sort_key() -> Result<(), InvalidSnapshotPath> {
    let parent = entry("dir", SnapshotChange::Delete)?;
    let sibling = entry("dir-other", SnapshotChange::Delete)?;
    let child = entry("dir/sub/file", SnapshotChange::Contents(vec![]))?;

    assert_eq!(
        SnapshotPlan::new([child.clone(), sibling, parent.clone()]),
        Err(SnapshotPlanError::FileDirectoryConflict {
            file: parent.path,
            descendant: child.path,
        })
    );
    Ok(())
}

#[test]
fn compare_reports_exact_transitions_in_path_order() -> Result<(), Box<dyn std::error::Error>> {
    let created = entry("A", SnapshotChange::Delete)?;
    let modified = entry("a", SnapshotChange::Contents(vec![0, 255]))?;
    let deleted = entry("dir/путь", SnapshotChange::Contents(vec![]))?;
    let unchanged = entry("same", SnapshotChange::Contents(vec![0, 255]))?;
    let absent = entry("still-absent", SnapshotChange::Delete)?;
    let before = SnapshotPlan::new([
        absent.clone(),
        deleted.clone(),
        unchanged.clone(),
        modified.clone(),
        created.clone(),
    ])?;
    let after = SnapshotPlan::new([
        entry("A", SnapshotChange::Contents(vec![]))?,
        entry("dir/путь", SnapshotChange::Delete)?,
        unchanged,
        absent,
        entry("a", SnapshotChange::Contents(vec![0, 254]))?,
    ])?;

    assert_eq!(
        before.compare(&after)?,
        [
            SnapshotDifference {
                path: &created.path,
                transition: SnapshotTransition::Create { after: &[] },
            },
            SnapshotDifference {
                path: &modified.path,
                transition: SnapshotTransition::Modify {
                    before: &[0, 255],
                    after: &[0, 254],
                },
            },
            SnapshotDifference {
                path: &deleted.path,
                transition: SnapshotTransition::Delete { before: &[] },
            },
        ]
    );
    assert!(before.compare(&before)?.is_empty());
    Ok(())
}

#[test]
fn compare_reports_first_unmatched_path_even_after_a_change()
-> Result<(), Box<dyn std::error::Error>> {
    let unmatched = entry("FILE", SnapshotChange::Delete)?;
    let before = SnapshotPlan::new([entry("0", SnapshotChange::Delete)?, unmatched.clone()])?;
    let after = SnapshotPlan::new([
        entry("file", SnapshotChange::Delete)?,
        entry("0", SnapshotChange::Contents(vec![255]))?,
    ])?;

    assert_eq!(
        before.compare(&after),
        Err(SnapshotDiffError::MissingAfter {
            path: unmatched.path.clone(),
        })
    );
    assert_eq!(
        after.compare(&before),
        Err(SnapshotDiffError::MissingBefore {
            path: unmatched.path,
        })
    );
    Ok(())
}

#[test]
fn compare_distinguishes_an_omitted_path_from_explicit_delete()
-> Result<(), Box<dyn std::error::Error>> {
    let empty = SnapshotPlan::new([])?;
    let absent = entry("missing", SnapshotChange::Delete)?;
    let explicit = SnapshotPlan::new([absent.clone()])?;

    assert!(empty.compare(&empty)?.is_empty());
    assert_eq!(
        empty.compare(&explicit),
        Err(SnapshotDiffError::MissingBefore {
            path: absent.path.clone(),
        })
    );
    assert_eq!(
        explicit.compare(&empty),
        Err(SnapshotDiffError::MissingAfter { path: absent.path })
    );
    Ok(())
}

#[test]
fn strict_transfer_only_plans_pending_changes() -> Result<(), Box<dyn std::error::Error>> {
    use SnapshotChange::{Contents, Delete};

    let base = SnapshotPlan::new([
        entry("same-content", Contents(vec![9]))?,
        entry("same-absent", Delete)?,
        entry("modify", Contents(vec![0, 255]))?,
        entry("delete", Contents(vec![]))?,
        entry("create", Delete)?,
        entry("already-modified", Contents(vec![0]))?,
        entry("already-deleted", Contents(vec![1]))?,
        entry("already-created", Delete)?,
    ])?;
    let proposed = SnapshotPlan::new([
        entry("same-content", Contents(vec![9]))?,
        entry("same-absent", Delete)?,
        entry("modify", Contents(vec![0, 254]))?,
        entry("delete", Delete)?,
        entry("create", Contents(vec![255]))?,
        entry("already-modified", Contents(vec![255]))?,
        entry("already-deleted", Delete)?,
        entry("already-created", Contents(vec![]))?,
    ])?;
    let current = SnapshotPlan::new([
        entry("same-content", Delete)?,
        entry("same-absent", Contents(vec![3]))?,
        entry("modify", Contents(vec![0, 255]))?,
        entry("delete", Contents(vec![]))?,
        entry("create", Delete)?,
        entry("already-modified", Contents(vec![255]))?,
        entry("already-deleted", Delete)?,
        entry("already-created", Contents(vec![]))?,
    ])?;

    let pending = base.preflight_strict_transfer(&proposed, &current)?;
    let expected: Vec<_> = base
        .compare(&proposed)?
        .into_iter()
        .filter(|difference| !difference.path.as_str().starts_with("already-"))
        .collect();
    assert_eq!(pending, expected);
    assert_eq!(pending.len(), 3);
    for (actual, expected) in pending.iter().zip(&expected) {
        assert!(std::ptr::eq(actual.path, expected.path));
    }
    let repeated = base.preflight_strict_transfer(&proposed, &proposed)?;
    assert!(repeated.is_empty());
    let empty = SnapshotPlan::new([])?;
    assert!(empty.preflight_strict_transfer(&empty, &empty)?.is_empty());
    Ok(())
}

#[test]
fn strict_transfer_reports_first_conflicting_change() -> Result<(), Box<dyn std::error::Error>> {
    use SnapshotChange::{Contents, Delete};

    for (before, after, target) in [
        (Delete, Contents(vec![]), Contents(vec![1])),
        (Contents(vec![1]), Contents(vec![2]), Delete),
        (Contents(vec![1]), Delete, Contents(vec![])),
    ] {
        let conflict = entry("b-conflict", before)?;
        let base = SnapshotPlan::new([
            entry("a-pending", Delete)?,
            entry("c-conflict", Delete)?,
            conflict.clone(),
        ])?;
        let proposed = SnapshotPlan::new([
            entry("c-conflict", Contents(vec![2]))?,
            entry("a-pending", Contents(vec![]))?,
            entry("b-conflict", after)?,
        ])?;
        let current = SnapshotPlan::new([
            entry("b-conflict", target)?,
            entry("a-pending", Delete)?,
            entry("c-conflict", Contents(vec![3]))?,
        ])?;

        assert_eq!(
            base.preflight_strict_transfer(&proposed, &current),
            Err(StrictTransferError::Conflict {
                path: conflict.path,
            })
        );
    }
    Ok(())
}

#[test]
fn strict_transfer_validates_explicit_paths_before_content()
-> Result<(), Box<dyn std::error::Error>> {
    use SnapshotChange::{Contents, Delete};

    let omitted = entry("omitted", Delete)?;
    let base = SnapshotPlan::new([entry("first", Delete)?, omitted.clone()])?;
    let proposed = SnapshotPlan::new([entry("first", Contents(vec![]))?, omitted.clone()])?;
    let current = SnapshotPlan::new([entry("first", Contents(vec![1]))?])?;

    assert_eq!(
        base.preflight_strict_transfer(&proposed, &current),
        Err(StrictTransferError::CurrentPaths(
            SnapshotDiffError::MissingAfter {
                path: omitted.path.clone(),
            }
        ))
    );
    assert_eq!(
        base.preflight_strict_transfer(&current, &current),
        Err(StrictTransferError::ProposedPaths(
            SnapshotDiffError::MissingAfter {
                path: omitted.path.clone(),
            }
        ))
    );
    assert_eq!(
        current.preflight_strict_transfer(&current, &base),
        Err(StrictTransferError::CurrentPaths(
            SnapshotDiffError::MissingBefore { path: omitted.path }
        ))
    );
    Ok(())
}

#[test]
fn startup_transfer_plans_the_full_working_version() -> Result<(), Box<dyn std::error::Error>> {
    use SnapshotChange::{Contents, Delete};

    let file = "partially-staged.txt";
    let base = SnapshotPlan::new([
        entry(file, Contents(b"first\nsecond\n".to_vec()))?,
        entry("removed.bin", Contents(vec![0, 255]))?,
        entry("new.txt", Delete)?,
    ])?;
    let source = SnapshotPlan::new([
        entry(file, Contents(b"staged\nunstaged\n".to_vec()))?,
        entry("removed.bin", Delete)?,
        entry("new.txt", Contents(vec![]))?,
    ])?;
    let checkout = SnapshotPlan::new([
        entry(file, Contents(b"first\nsecond\n".to_vec()))?,
        entry("removed.bin", Contents(vec![0, 255]))?,
        entry("new.txt", Delete)?,
    ])?;

    assert_eq!(
        base.preflight_startup_transfer(&source, &checkout)?,
        [
            SnapshotDifference {
                path: &base.entries()[0].path,
                transition: SnapshotTransition::Create { after: &[] },
            },
            SnapshotDifference {
                path: &base.entries()[1].path,
                transition: SnapshotTransition::Modify {
                    before: b"first\nsecond\n",
                    after: b"staged\nunstaged\n",
                },
            },
            SnapshotDifference {
                path: &base.entries()[2].path,
                transition: SnapshotTransition::Delete { before: &[0, 255] },
            },
        ]
    );
    assert!(
        base.preflight_startup_transfer(&source, &source)?
            .is_empty()
    );
    Ok(())
}

#[test]
fn startup_transfer_rejects_checkout_drift_on_unchanged_paths()
-> Result<(), Box<dyn std::error::Error>> {
    use SnapshotChange::{Contents, Delete};

    for (unchanged, checkout_state) in [
        (Contents(vec![0, 255]), Contents(vec![0, 254])),
        (Delete, Contents(vec![])),
        (Contents(vec![]), Delete),
    ] {
        let drift = entry("b-drift", unchanged)?;
        let base = SnapshotPlan::new([entry("a-pending", Delete)?, drift.clone()])?;
        let source = SnapshotPlan::new([entry("a-pending", Contents(vec![1]))?, drift.clone()])?;
        let checkout = SnapshotPlan::new([
            entry("a-pending", Delete)?,
            entry("b-drift", checkout_state)?,
        ])?;

        assert_eq!(base.preflight_strict_transfer(&source, &checkout)?.len(), 1);
        assert_eq!(
            base.preflight_startup_transfer(&source, &checkout),
            Err(StrictTransferError::Conflict { path: drift.path })
        );
    }
    Ok(())
}
