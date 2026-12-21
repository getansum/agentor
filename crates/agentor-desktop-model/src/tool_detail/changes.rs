use super::{Value, display, title};
#[derive(Debug, Default)]
pub struct Changes {
    pub rows: Vec<Row>,
}
#[derive(Debug, PartialEq)]
pub enum Row {
    File(String),
    Note(String),
    Warning(String),
    Line {
        old: Option<u64>,
        new: Option<u64>,
        sign: char,
        text: String,
    },
}
use Row::*;
fn start(s: &str) -> Option<u64> {
    s.get(1..)?.split(',').next()?.parse().ok()
}
fn patch(out: &mut Vec<Row>, patch: &str, git: bool) {
    let (mut old, mut new) = (None, None);
    for line in patch.lines().take(1200) {
        if let Some(file) = line.strip_prefix("File: ").or_else(|| {
            line.strip_prefix("diff --git ")
                .and_then(|s| s.split_once(" b/").map(|p| p.1))
        }) {
            out.push(File(file.into()));
            old = None;
            new = None;
            continue;
        }
        if let Some(header) = line.strip_prefix("@@ -") {
            let mut parts = header.split_whitespace();
            old = parts.next().and_then(|s| s.split(',').next()?.parse().ok());
            new = parts.next().and_then(start);
            out.push(Note("…".into()));
            continue;
        }
        if git && old.is_none() {
            if !["index ", "--- ", "+++ "]
                .iter()
                .any(|p| line.starts_with(*p))
                && !line.is_empty()
            {
                out.push(Note(line.trim().into()));
            }
            continue;
        }
        let Some(sign @ ('+' | '-' | ' ')) = line.chars().next() else {
            out.push(Note(line.into()));
            continue;
        };
        let take = |pos: &mut Option<u64>, active: bool| {
            if active {
                let value = *pos;
                *pos = value.map(|n| n.saturating_add(1));
                value
            } else {
                None
            }
        };
        out.push(Line {
            old: take(&mut old, sign != '+'),
            new: take(&mut new, sign != '-'),
            sign,
            text: line[1..].into(),
        });
    }
    if patch.lines().nth(1200).is_some() {
        out.push(Note("Preview limited to 1,200 lines".into()));
    }
}
pub(super) fn project(tool: &crate::activity::ToolDetail, args: &Value, data: &Value) -> Changes {
    let mut rows = vec![];
    let git = tool.name.starts_with("git_");
    if let Some(diff) = tool
        .diff
        .as_deref()
        .or_else(|| data["text"].as_str().filter(|_| git))
    {
        patch(&mut rows, diff, git)
    } else if !git {
        for file in args["files"]
            .as_array()
            .map_or(std::slice::from_ref(args), Vec::as_slice)
        {
            if let Some(p) = file["path"].as_str() {
                rows.push(File(p.into()));
            }
            if let Some(text) = file["text"].as_str() {
                rows.push(Note("Requested contents".into()));
                for (i, s) in text.lines().take(500).enumerate() {
                    rows.push(Line {
                        old: None,
                        new: Some(i as u64 + 1),
                        sign: ' ',
                        text: s.into(),
                    });
                }
            }
            for change in file["changes"].as_array().into_iter().flatten() {
                rows.push(Note("Requested replacement".into()));
                for (k, sign) in [("old", '-'), ("new", '+')] {
                    for s in change[k].as_str().unwrap_or_default().lines() {
                        rows.push(Line {
                            old: None,
                            new: None,
                            sign,
                            text: s.into(),
                        });
                    }
                }
            }
        }
        if let Some(s) = data["status"].as_str() {
            rows.push(Note(title(s)));
        }
    }
    for key in [
        "error",
        "history_error",
        "warning",
        "hint",
        "failed",
        "remaining",
    ] {
        if !data[key].is_null() {
            rows.push(Warning(display(&data[key])));
        }
    }
    if let Some(text) = data.as_str().filter(|s| !s.is_empty()) {
        rows.push(Warning(text.into()));
    }
    if rows.is_empty() {
        rows.push(Note(
            if git && data["text"] == "" {
                "No changes"
            } else {
                "No preview available"
            }
            .into(),
        ));
    }
    Changes { rows }
}
#[test]
fn numbers_track_context() {
    let mut rows = vec![];
    patch(&mut rows, "@@ -42,2 +42,2 @@\n keep\n-old\n+new", true);
    assert!(matches!(
        rows[3],
        Line {
            old: None,
            new: Some(43),
            ..
        }
    ));
}
