//! Finds the place a rejected `old` fragment most likely meant.
//!
//! `similar` diffs whole texts and `strsim` scores strings symmetrically, so neither
//! fits here: comparing every line of a file has to be cheap, and a fragment that
//! covers only a part of a line must still score high. Lines vote for the position the
//! fragment would start at, and only a few of them are compared approximately.
use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

/// Lines compared approximately; the rest of the fragment must match exactly to vote.
const PROBES: usize = 3;
/// Lines shown from the found place.
const SHOWN_LINES: usize = 5;
const LINE_BYTES: usize = 256;

/// The best candidate for `old` in `text`: the line it starts at and up to
/// [`SHOWN_LINES`] lines around the first difference. `None` when nothing is close.
pub(super) fn candidate(text: &str, old: &str, at_line: Option<usize>) -> Option<Value> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let wanted: Vec<&str> = old.split_inclusive('\n').collect();
    let start = locate(&lines, &wanted, at_line)?;
    let same = |index: usize| {
        lines.get(start + index).map(|line| line.trim_end()) == Some(wanted[index].trim_end())
    };
    let different = (0..wanted.len()).find(|&index| !same(index)).unwrap_or(0);
    // One line before the difference, and one after a fragment of a single line.
    let first = (start + different).saturating_sub(1);
    let end = (start + wanted.len().max(different + 2)).min(lines.len());
    let shown: Vec<_> = (first..end.min(first + SHOWN_LINES))
        .map(|index| {
            let line = lines[index].trim_end_matches(['\r', '\n']);
            let cut = line.floor_char_boundary(LINE_BYTES);
            let mut shown = json!({"line": index + 1, "text": &line[..cut]});
            if cut < line.len() {
                shown["truncated"] = json!(true);
            }
            shown
        })
        .collect();
    let mut found = json!({"line": start + 1, "context": shown});
    if lines[start].ends_with("\r\n") && old.contains('\n') && !old.contains("\r\n") {
        found["line_endings"] = json!("CRLF");
    }
    Some(found)
}

fn locate(lines: &[&str], wanted: &[&str], at_line: Option<usize>) -> Option<usize> {
    let mut exact: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut total = 0;
    for (index, line) in wanted.iter().map(|line| line.trim()).enumerate() {
        if !line.is_empty() {
            exact.entry(line).or_default().push(index);
            total += line.len();
        }
    }
    let mut longest: Vec<_> = exact.iter().map(|(line, at)| (*line, at[0])).collect();
    longest.sort_unstable_by_key(|&(line, index)| (std::cmp::Reverse(line.len()), index));
    let probes: Vec<_> = longest
        .into_iter()
        .take(PROBES)
        .filter_map(|(line, index)| {
            let pairs: HashSet<_> = pairs(line).collect();
            (pairs.len() > 1).then_some((line, index, pairs))
        })
        .collect();
    let mut votes: HashMap<usize, usize> = HashMap::new();
    for (number, line) in lines.iter().map(|line| line.trim()).enumerate() {
        let mut vote = |index: usize, weight: usize| {
            if let Some(start) = number.checked_sub(index) {
                *votes.entry(start).or_default() += weight;
            }
        };
        if let Some(indexes) = exact.get(line) {
            for &index in indexes {
                vote(index, line.len());
            }
        }
        for (probe, index, wanted) in &probes {
            if *probe == line {
                continue;
            }
            let shared = pairs(line)
                .filter(|pair| wanted.contains(pair))
                .collect::<HashSet<_>>()
                .len();
            // Below this share, unrelated lines of the same language look alike.
            if shared * 10 >= wanted.len() * 6 {
                vote(*index, probe.len() * shared / wanted.len());
            }
        }
    }
    let near = at_line.map_or(0, |line| line.saturating_sub(1));
    let (start, weight) = votes.into_iter().max_by_key(|&(start, weight)| {
        (weight, std::cmp::Reverse((start.abs_diff(near), start)))
    })?;
    (weight * 2 >= total).then_some(start)
}

fn pairs(line: &str) -> impl Iterator<Item = (char, char)> + '_ {
    line.chars().zip(line.chars().skip(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "use std::io;\n\nfn first() {\n    let total = count(items);\n    print(total);\n}\n\nfn second() {\n    let total = count(others);\n    print(total);\n}\n";

    #[test]
    fn shows_the_lines_around_the_first_difference() {
        for (old, line, shown) in [
            // Wrong indentation, a mistyped line and a fragment of one line.
            ("fn first() {\n  let total = count(items);\n", 3, 3..=5),
            (
                "    let total = count(other);\n    print(total);\n}\n",
                9,
                8..=11,
            ),
            ("total = count(item)", 4, 3..=5),
        ] {
            let found = candidate(SOURCE, old, None).unwrap();
            assert_eq!(found["line"], line, "{old}");
            let numbers: Vec<_> = found["context"]
                .as_array()
                .unwrap()
                .iter()
                .map(|line| line["line"].as_u64().unwrap())
                .collect();
            assert_eq!(numbers, shown.collect::<Vec<_>>(), "{old}");
        }
        let found = candidate(SOURCE, "print(total)", Some(8)).unwrap();
        assert_eq!(found["line"], 10);
        assert_eq!(found["context"][1]["text"], "    print(total);");
    }

    #[test]
    fn stays_silent_without_a_close_match_and_bounds_what_it_shows() {
        for old in ["struct Unrelated {\n    field: u8,\n}\n", "\n\n", "x"] {
            assert_eq!(candidate(SOURCE, old, None), None, "{old:?}");
        }
        assert_eq!(candidate("", "anything", None), None);
        let long: String = (0..40)
            .map(|n| format!("{n} {}\n", "ж".repeat(400)))
            .collect();
        let found = candidate(&long, &long.replace("20 ", "changed "), None).unwrap();
        assert_eq!(found["line"], 1);
        assert_eq!(found["context"].as_array().unwrap().len(), SHOWN_LINES);
        assert_eq!(found["context"][1]["line"], 21);
        assert_eq!(found["context"][1]["truncated"], true);
        assert!(found.to_string().len() < 2048);
    }

    #[test]
    fn names_line_endings_that_the_shown_text_cannot() {
        let found = candidate("one line\r\ntwo lines\r\n", "one line\ntwo lines\n", None).unwrap();
        assert_eq!(found["line_endings"], "CRLF");
    }
}
