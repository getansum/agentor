use std::borrow::Cow;

use agentor_tools::{Hashline, HashlineError, HashlineReplacement};

#[test]
fn exposes_exact_lines_without_a_phantom_line_at_eof() {
    let source = Hashline::new("\u{feff}первая\r\n\nlast\r");
    let lines: Vec<_> = source
        .lines()
        .map(|line| (line.reference.number(), line.text))
        .collect();
    assert_eq!(lines, [(1, "\u{feff}первая\r\n"), (2, "\n"), (3, "last\r")]);
    assert_eq!(Hashline::new("\n").lines().len(), 1);
    assert_eq!(Hashline::new("").lines().len(), 0);
    assert!(matches!(source.apply(&[]), Ok(Cow::Borrowed(_))));
}

#[test]
fn resolves_labels_only_for_the_encoded_line_and_snapshot() {
    let source = Hashline::new("same\nsame\nlast");
    let reference = source.lines().next().unwrap().reference;
    let label = reference.to_string();
    let (number, digest) = label.split_once('#').unwrap();
    assert_eq!(number, "1");
    assert_eq!(digest.len(), 32);
    assert_eq!(source.resolve_label(&label), Some(reference));
    assert_eq!(
        Hashline::new("same\nsame\nchanged").resolve_label(&label),
        None
    );
    assert_eq!(Hashline::new("").resolve_label(&label), None);

    for number in ["0", "01", "+1", "2", "4", "18446744073709551616"] {
        assert_eq!(source.resolve_label(&format!("{number}#{digest}")), None);
    }
    for invalid in ["1", "1#", "1#bad"] {
        assert_eq!(source.resolve_label(invalid), None);
    }
}

#[test]
fn applies_literal_full_lines_to_the_original_snapshot_in_any_order() {
    let text = "\u{feff}keep\r\nold\r\ndrop\nother\nkeep\nlast";
    let lines: Vec<_> = Hashline::new(text)
        .lines()
        .map(|line| line.reference)
        .collect();
    let source = Hashline::new(text);
    let changes = [
        HashlineReplacement {
            first: lines[5],
            last: lines[5],
            new: "финал",
        },
        HashlineReplacement {
            first: lines[1],
            last: lines[2],
            new: "новая\r\n",
        },
        HashlineReplacement {
            first: lines[3],
            last: lines[3],
            new: "",
        },
    ];

    assert_eq!(source.validate(&changes), Ok(()));
    assert_eq!(
        source.apply(&changes).as_deref(),
        Ok("\u{feff}keep\r\nновая\r\nkeep\nфинал")
    );
    assert_eq!(
        source
            .apply(&[HashlineReplacement {
                new: "literal",
                ..changes[1]
            }])
            .as_deref(),
        Ok("\u{feff}keep\r\nliteralother\nkeep\nlast")
    );
}

#[test]
fn detects_stale_references_even_when_both_endpoint_lines_match() {
    let original = Hashline::new("start\r\nold\nend\noutside");
    let lines: Vec<_> = original.lines().map(|line| line.reference).collect();
    let change = HashlineReplacement {
        first: lines[0],
        last: lines[2],
        new: "new\n",
    };

    for text in [
        "start\r\nchanged\nend\noutside",
        "start\r\nold\nend\noutside\n",
    ] {
        let current = Hashline::new(text);
        let error = HashlineError::StaleReference { index: 0, line: 1 };
        assert_eq!(current.validate(&[change]), Err(error));
        assert_eq!(current.apply(&[change]), Err(error));
    }

    let current = Hashline::new("start\nold\nend\noutside");
    let first = current.lines().collect::<Vec<_>>()[0].reference;
    assert_eq!(
        current.validate(&[HashlineReplacement { first, ..change }]),
        Err(HashlineError::StaleReference { index: 0, line: 3 })
    );
}

#[test]
fn rejects_reversed_out_of_bounds_and_overlapping_ranges() {
    let source = Hashline::new("same\nsame\nsame\n");
    let lines: Vec<_> = source.lines().map(|line| line.reference).collect();
    let earlier = HashlineReplacement {
        first: lines[0],
        last: lines[1],
        new: "",
    };
    let later = HashlineReplacement {
        first: lines[1],
        last: lines[2],
        new: "",
    };

    assert_eq!(
        source.apply(&[later, earlier]),
        Err(HashlineError::OverlappingRanges {
            first: 1,
            second: 0
        })
    );
    assert_eq!(
        source.validate(&[HashlineReplacement {
            first: lines[2],
            ..earlier
        }]),
        Err(HashlineError::InvalidRange { index: 0 })
    );
    assert_eq!(
        Hashline::new("only one\n").validate(&[earlier]),
        Err(HashlineError::InvalidRange { index: 0 })
    );
    assert_eq!(
        source
            .apply(&[HashlineReplacement {
                first: lines[2],
                ..later
            }])
            .as_deref(),
        Ok("same\nsame\n")
    );
}
