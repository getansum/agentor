use agentor_tools::{TextModification, UndoConflict, undo_text};

#[test]
fn undoes_one_edit_and_preserves_independent_utf8_and_line_endings() {
    let modifications = [TextModification {
        before: "timeout=30\r\nkeep\nretries=2",
        after: "timeout=60\r\nkeep\nretries=2",
    }];

    let result = undo_text("timeout=60\r\nkeep\nretries=пять", &modifications);

    assert_eq!(result.as_deref(), Ok("timeout=30\r\nkeep\nretries=пять"));
}

#[test]
fn undoes_selected_edits_newest_first_and_preserves_a_skipped_edit() {
    let modifications = [
        TextModification {
            before: "timeout=30\nkeep\nretries=2\n",
            after: "timeout=60\nkeep\nretries=2\n",
        },
        TextModification {
            before: "timeout=60\nkeep\nretries=5\n",
            after: "timeout=90\nkeep\nretries=5\n",
        },
    ];

    let result = undo_text(modifications[1].after, &modifications);

    assert_eq!(result.as_deref(), Ok("timeout=30\nkeep\nretries=5\n"));
}

#[test]
fn returns_the_conflicting_input_index_instead_of_partially_undone_text() {
    let modifications = [
        TextModification {
            before: "a=1\nkeep\nb=1\nkeep\nc=1\n",
            after: "a=2\nkeep\nb=1\nkeep\nc=1\n",
        },
        TextModification {
            before: "a=2\nkeep\nb=1\nkeep\nc=1\n",
            after: "a=2\nkeep\nb=2\nkeep\nc=1\n",
        },
        TextModification {
            before: "a=2\nkeep\nb=2\nkeep\nc=1\n",
            after: "a=2\nkeep\nb=2\nkeep\nc=2\n",
        },
        TextModification {
            before: "a=2\nkeep\nb=2\nkeep\nc=2\n",
            after: "a=2\nkeep\nb=2\nkeep\nc=3\n",
        },
    ];

    let result = undo_text("a=2\nkeep\nb=3\nkeep\nc=3\n", &modifications);

    assert_eq!(result, Err(UndoConflict { index: 1 }));
}

#[test]
fn returns_current_text_for_an_empty_selection() {
    assert_eq!(undo_text("current\r\n", &[]).as_deref(), Ok("current\r\n"));
}

#[test]
fn undoes_editing_an_existing_empty_file() {
    let modifications = [TextModification {
        before: "",
        after: "text",
    }];

    assert_eq!(undo_text("text", &modifications).as_deref(), Ok(""));
}
