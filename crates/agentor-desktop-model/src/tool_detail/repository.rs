use super::{Block, Style::*, Value};

pub(super) fn project(name: &str, args: &Value, data: &Value) -> Vec<Block> {
    let mut out = Vec::new();
    let text = data["text"].as_str().unwrap_or_default();
    match name {
        "git_status" => status(text, &mut out),
        "git_log" => {
            for line in text.lines() {
                let mut parts = line.splitn(3, ' ');
                if let (Some(id), Some(date), Some(subject)) =
                    (parts.next(), parts.next(), parts.next())
                    && id.len() >= 4
                    && id.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    out.push(Block::new(Item, subject, format!("{id}  ·  {date}")));
                }
            }
        }
        "git_worktrees" => {
            for tree in text.split("\n\n") {
                let mut lines = tree.lines();
                if let Some(path) = lines.next().and_then(|l| l.strip_prefix("worktree ")) {
                    let branch = lines
                        .filter_map(|l| {
                            l.strip_prefix("branch refs/heads/").or(match l {
                                "detached" => Some("Detached HEAD"),
                                "bare" => Some("Bare repository"),
                                "locked" => Some("Locked"),
                                _ => None,
                            })
                        })
                        .collect::<Vec<_>>()
                        .join(" · ");
                    out.push(Block::new(Item, branch, path));
                }
            }
        }
        "file_history" => {
            for entry in data["entries"].as_array().into_iter().flatten() {
                let (label, path) = match (
                    entry["before"]["path"].as_str(),
                    entry["after"]["path"].as_str(),
                ) {
                    (Some(a), Some(b)) if a != b => ("Moved", format!("{a} → {b}")),
                    (Some(a), Some(_)) => ("Edited", a.into()),
                    (Some(a), None) => ("Deleted", a.into()),
                    (None, Some(a)) => ("Created", a.into()),
                    _ => continue,
                };
                out.push(Block::new(Item, label, path));
            }
            if data["has_older"] == true {
                out.push(Block::new(Empty, "", "Older versions available"));
            }
        }
        "move" | "mkdir" | "delete" => {
            let path = data["path"]
                .as_str()
                .or_else(|| args["path"].as_str())
                .unwrap_or_default();
            let (label, body) = match name {
                "move" => (
                    "Moved",
                    format!(
                        "{} → {}",
                        path,
                        data["destination"]
                            .as_str()
                            .or_else(|| args["destination"].as_str())
                            .unwrap_or_default()
                    ),
                ),
                "delete" => ("Deleted", path.to_string()),
                _ => ("Created directory", path.to_string()),
            };
            if matches!(
                data["status"].as_str(),
                Some("created" | "moved" | "deleted")
            ) {
                out.push(Block::new(Success, label, body));
            }
        }
        "view_image" => {
            if let Some(path) = args["path"].as_str() {
                out.push(Block::new(Text, "", path));
            }
        }
        _ => {}
    }
    if out.is_empty()
        && data["error"].is_null()
        && (data["text"].is_string() || data["entries"].is_array())
    {
        out.push(Block::new(
            Empty,
            "",
            if !text.is_empty() || args["offset"].as_u64().unwrap_or(0) > 0 {
                "No complete entries on this page"
            } else {
                match name {
                    "git_status" => "Working tree clean",
                    "git_worktrees" => "No worktrees",
                    "git_log" => "No commits",
                    _ => "No recorded changes",
                }
            },
        ));
    }
    out
}

// `XY path`, where X is the index and Y the working tree; a move is `old -> new`.
fn status(text: &str, out: &mut Vec<Block>) {
    for line in text.lines() {
        let (Some(codes), Some(path)) = (line.get(..2), line.get(3..)) else {
            continue;
        };
        match codes {
            "##" | "!!" => continue,
            "??" => {
                out.push(Block::new(Item, "Untracked", path));
                continue;
            }
            "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU" => {
                out.push(Block::new(Warning, "Conflict", path));
                continue;
            }
            _ => {}
        }
        for (state, code) in ["Staged", "Unstaged"].into_iter().zip(codes.chars()) {
            let kind = match code {
                'A' => "added",
                'D' => "deleted",
                'R' => "renamed",
                'C' => "copied",
                'T' => "type changed",
                'M' => "modified",
                _ => continue,
            };
            let path = if matches!(code, 'R' | 'C') {
                path.replacen(" -> ", " → ", 1)
            } else {
                path.to_owned()
            };
            out.push(Block::new(Item, format!("{state} · {kind}"), path));
        }
    }
}
#[test]
fn status_keeps_spaces_and_both_states() {
    let mut rows = vec![];
    status(
        "## main...origin/main [ahead 1]\nMM my file.rs\nR  a.rs -> b.rs\nUU both.rs\n?? new dir/",
        &mut rows,
    );
    let shown: Vec<_> = rows
        .iter()
        .map(|row| (row.label.as_str(), row.body.as_str()))
        .collect();
    assert_eq!(
        shown,
        [
            ("Staged · modified", "my file.rs"),
            ("Unstaged · modified", "my file.rs"),
            ("Staged · renamed", "a.rs → b.rs"),
            ("Conflict", "both.rs"),
            ("Untracked", "new dir/"),
        ]
    );
}
