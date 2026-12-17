use std::borrow::Cow;

use agentor_tools::{MergeConflict, MergeSnapshots, merge_text};

#[test]
fn merges_independent_edits() {
    let merged = merge_text(MergeSnapshots {
        base: "first\nkeep\nlast\n",
        current: "changed first\nkeep\nlast\n",
        proposed: "first\nkeep\nchanged last\n",
    });

    assert_eq!(merged.as_deref(), Ok("changed first\nkeep\nchanged last\n"));
}

#[test]
fn returns_only_a_typed_conflict_for_competing_edits() {
    let merged = merge_text(MergeSnapshots {
        base: "value\nkeep\nlast\n",
        current: "current value\nkeep\nlast\n",
        proposed: "proposed value\nkeep\nchanged last\n",
    });

    assert_eq!(merged, Err(MergeConflict));
}

#[test]
fn combines_a_shared_edit_once_with_other_independent_edits() {
    let merged = merge_text(MergeSnapshots {
        base: "first\nkeep one\nmiddle\nkeep two\nlast\n",
        current: "changed first\nkeep one\nshared change\nkeep two\nlast\n",
        proposed: "first\nkeep one\nshared change\nkeep two\nchanged last\n",
    });

    assert_eq!(
        merged.as_deref(),
        Ok("changed first\nkeep one\nshared change\nkeep two\nchanged last\n")
    );
}

#[test]
fn preserves_crlf_mixed_endings_and_missing_final_newline() {
    let merged = merge_text(MergeSnapshots {
        base: "первая\r\nkeep\nlast",
        current: "другая\r\nkeep\nlast",
        proposed: "первая\r\nkeep\nchanged last",
    });

    assert_eq!(merged.as_deref(), Ok("другая\r\nkeep\nchanged last"));
}

#[test]
fn borrows_the_result_when_no_merge_is_needed() {
    let base = "original\r\n";
    let changed = "changed";

    for (current, proposed, expected) in [
        (base, base, base),
        (changed, base, changed),
        (base, changed, changed),
        (changed, changed, changed),
        ("", base, ""),
    ] {
        let merged = merge_text(MergeSnapshots {
            base,
            current,
            proposed,
        });

        assert!(matches!(merged, Ok(Cow::Borrowed(text)) if text == expected));
    }
}
