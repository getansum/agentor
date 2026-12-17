#![allow(clippy::unwrap_used)]

use agentor_tools::{SnapshotAutoMergeEdit, SnapshotAutoMergeError, preflight_auto_merge_transfer};
use agentor_workspace::{
    SnapshotChange, SnapshotDiffError, SnapshotEntry, SnapshotPath, SnapshotPlan,
    SnapshotTransition,
};

fn plan<const N: usize>(files: [(&str, Option<&[u8]>); N]) -> SnapshotPlan {
    SnapshotPlan::new(files.map(|(path, contents)| SnapshotEntry {
        path: SnapshotPath::new(path).unwrap(),
        change: contents.map_or(SnapshotChange::Delete, |bytes| {
            SnapshotChange::Contents(bytes.to_vec())
        }),
    }))
    .unwrap()
}

#[test]
fn combines_disjoint_edits_and_preserves_exact_bytes_for_strict_publication() {
    let base = plan([
        ("independent", None),
        ("merged", Some(b"\xef\xbb\xbfbase\r\nanchor\r\nend")),
        ("direct", Some(b"old")),
    ]);
    let proposed = plan([
        ("merged", Some("\u{feff}é\r\nanchor\r\nend".as_bytes())),
        ("direct", Some(b"")),
        ("independent", None),
    ]);
    let current_bytes = b"\xef\xbb\xbfbase\r\nanchor\r\nlocal";
    let target = "\u{feff}é\r\nanchor\r\nlocal".as_bytes();
    let current = plan([
        ("direct", Some(b"old")),
        ("independent", Some(b"\xff")),
        ("merged", Some(current_bytes)),
    ]);

    let pending = preflight_auto_merge_transfer(&base, &proposed, &current).unwrap();
    let differences: Vec<_> = pending
        .iter()
        .map(SnapshotAutoMergeEdit::as_difference)
        .collect();
    assert_eq!(differences.len(), 2);
    assert_eq!(differences[0].path.as_str(), "direct");
    assert_eq!(
        differences[0].transition,
        SnapshotTransition::Modify {
            before: b"old",
            after: b""
        }
    );
    assert_eq!(differences[1].path.as_str(), "merged");
    assert_eq!(
        differences[1].transition,
        SnapshotTransition::Modify {
            before: current_bytes,
            after: target
        }
    );

    let applied = plan([
        ("direct", Some(b"")),
        ("independent", Some(b"\xff")),
        ("merged", Some(target)),
    ]);
    assert!(
        preflight_auto_merge_transfer(&base, &proposed, &applied)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn validates_both_sets_of_explicit_paths_before_calculating_changes() {
    let base = plan([("a", Some(b"before")), ("b", None)]);
    let proposed = plan([("a", None), ("b", None)]);
    let missing_path = plan([("a", Some(b"before"))]);
    assert!(matches!(
        preflight_auto_merge_transfer(&base, &missing_path, &base),
        Err(SnapshotAutoMergeError::ProposedPaths(SnapshotDiffError::MissingAfter { path }))
            if path.as_str() == "b"
    ));
    assert!(matches!(
        preflight_auto_merge_transfer(&base, &proposed, &missing_path),
        Err(SnapshotAutoMergeError::CurrentPaths(SnapshotDiffError::MissingAfter { path }))
            if path.as_str() == "b"
    ));
}

#[test]
fn reports_conflict_at_later_path_without_a_partial_plan() {
    let base = plan([("a", Some(b"before")), ("b", Some(b"before"))]);
    let proposed = plan([("a", Some(b"after")), ("b", Some(b"after"))]);
    let current = plan([("a", Some(b"before")), ("b", Some(b"different"))]);
    assert!(matches!(
        preflight_auto_merge_transfer(&base, &proposed, &current),
        Err(SnapshotAutoMergeError::Conflict { path, .. }) if path.as_str() == "b"
    ));
}

#[test]
fn rejects_creation_deletion_and_missing_current_file() {
    let absent = plan([("file", None)]);
    let base = plan([("file", Some(b"before"))]);
    let proposed = plan([("file", Some(b"after"))]);
    for (base, proposed, current) in [
        (&absent, &proposed, &proposed),
        (&base, &absent, &base),
        (&base, &proposed, &absent),
    ] {
        assert!(matches!(
            preflight_auto_merge_transfer(base, proposed, current),
            Err(SnapshotAutoMergeError::UnsupportedTransition { path }) if path.as_str() == "file"
        ));
    }
}

#[test]
fn rejects_non_text_in_each_modified_file_version() {
    let base = plan([("file", Some(b"before"))]);
    let proposed = plan([("file", Some(b"after"))]);
    for invalid in [b"\xff".as_slice(), b"a\0b"] {
        let invalid = plan([("file", Some(invalid))]);
        for (base, proposed, current) in [
            (&invalid, &proposed, &proposed),
            (&base, &invalid, &base),
            (&base, &proposed, &invalid),
        ] {
            assert!(matches!(
                preflight_auto_merge_transfer(base, proposed, current),
                Err(SnapshotAutoMergeError::InvalidText { path, .. }) if path.as_str() == "file"
            ));
        }
    }
}
