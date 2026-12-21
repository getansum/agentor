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
                    && id.len() >= 40
                    && id.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    out.push(Block::new(
                        Item,
                        subject,
                        format!(
                            "{}  ·  {}",
                            &id[..8],
                            date.split('T').next().unwrap_or(date)
                        ),
                    ));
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

// Porcelain v2 uses different fixed field counts for ordinary, moved and unmerged paths.
fn status(text: &str, out: &mut Vec<Block>) {
    for line in text.lines() {
        let Some((tag, fields)) = line.split_once(' ') else {
            continue;
        };
        let path = match tag {
            "?" => {
                out.push(Block::new(Item, "Untracked", fields));
                continue;
            }
            "1" => fields.splitn(8, ' ').nth(7),
            "2" => fields.splitn(9, ' ').nth(8),
            "u" => fields.splitn(10, ' ').nth(9),
            _ => None,
        };
        let Some(path) = path else { continue };
        let path = path
            .split_once('\t')
            .map_or_else(|| path.to_owned(), |(new, old)| format!("{old} → {new}"));
        if tag == "u" {
            out.push(Block::new(Warning, "Conflict", path));
            continue;
        }
        for (state, code) in ["Staged", "Unstaged"].into_iter().zip(fields.chars()) {
            let kind = match code {
                'A' => "added",
                'D' => "deleted",
                'R' => "renamed",
                'C' => "copied",
                'T' => "type changed",
                'M' => "modified",
                _ => continue,
            };
            out.push(Block::new(Item, format!("{state} · {kind}"), path.clone()));
        }
    }
}
#[test]
fn status_keeps_spaces_and_both_states() {
    let mut rows = vec![];
    status(
        "1 MM N... 100644 100644 100644 abc abc my file.rs\n? new file",
        &mut rows,
    );
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].body, "my file.rs");
}
