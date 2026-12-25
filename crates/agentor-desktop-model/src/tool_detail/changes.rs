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
/// A page of an agent's proposal, and of the project's own edits when both changed the file.
pub(super) fn review(args: &Value, data: &Value) -> Changes {
    let mut rows = vec![];
    let path = data["path"].as_str().or_else(|| args["path"].as_str());
    rows.extend(path.map(|path| File(path.into())));
    let text = data["diff"].as_str().unwrap_or_default();
    let mut lines = text.lines().peekable();
    let (mut section, mut kind) = (String::new(), None);
    // The proposal comes first; a second section holds the project's own edits.
    let mut sections = args["offset"]
        .as_u64()
        .map_or(0, |offset| usize::from(offset > 0));
    let mut flush = |kind: &mut Option<&str>, section: &mut String| {
        if let Some(kind) = kind.take() {
            rows.push(Note(kind.into()));
        }
        patch(&mut rows, section, false);
        section.clear();
    };
    while let Some(line) = lines.next() {
        let header = lines.peek().and_then(|next| {
            let old = ["--- base/", "--- /dev/null"];
            old.iter()
                .any(|name| line.starts_with(name))
                .then_some(())?;
            match next.strip_prefix("+++ ")? {
                "/dev/null" if sections == 0 => Some("Agent proposal: delete the file"),
                "/dev/null" => Some("Deleted in project"),
                name if name.starts_with("proposed/") => Some("Agent proposal"),
                name if name.starts_with("project/") => Some("Changed in project"),
                _ => None,
            }
        });
        if header.is_some() {
            flush(&mut kind, &mut section);
            kind = header;
            sections += 1;
            lines.next();
        } else {
            section.push_str(line);
            section.push('\n');
        }
    }
    flush(&mut kind, &mut section);
    if data["project_file"] == "same_as_proposal" {
        rows.push(Note("The project already has these changes".into()));
    }
    if data["next_offset"].is_number() {
        rows.push(Note("More changes follow".into()));
    }
    if let Some(error) = data["error"].as_str().or_else(|| data.as_str())
        && !error.is_empty()
    {
        rows.push(Warning(error.into()));
    }
    Changes { rows }
}
pub(super) fn project(tool: &agentor_protocol::ToolEntry, args: &Value, data: &Value) -> Changes {
    let mut rows = vec![];
    let git = tool.name.starts_with("git_");
    if let Some(diff) = tool
        .diff()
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
#[test]
fn review_separates_the_proposal_from_project_edits() {
    let diff = "--- base/a.rs\n+++ proposed/a.rs\n@@ -1 +1 @@\n-old\n+agent\n--- base/a.rs\n+++ project/a.rs\n@@ -1 +1 @@\n-old\n+user\n";
    let rows = review(
        &Value::Null,
        &serde_json::json!({"path":"a.rs","project_file":"changed","diff":diff}),
    )
    .rows;
    let line = |sign, text: &str, old, new| Line {
        old,
        new,
        sign,
        text: text.into(),
    };
    assert_eq!(
        rows,
        [
            File("a.rs".into()),
            Note("Agent proposal".into()),
            Note("…".into()),
            line('-', "old", Some(1), None),
            line('+', "agent", None, Some(1)),
            Note("Changed in project".into()),
            Note("…".into()),
            line('-', "old", Some(1), None),
            line('+', "user", None, Some(1)),
        ]
    );
}
