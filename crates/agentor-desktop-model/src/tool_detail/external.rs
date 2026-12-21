use super::{Block, Style::*, Value};
fn list(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}
fn first<'a>(v: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter().find_map(|k| v[*k].as_str()).unwrap_or_default()
}
fn catalog(out: &mut Vec<Block>, items: &Value) {
    for v in list(items) {
        let label = v
            .as_str()
            .unwrap_or_else(|| first(v, &["title", "name", "uri", "id", "server"]));
        if !label.is_empty() {
            out.push(Block::new(
                Item,
                label,
                first(v, &["description", "summary", "status"]),
            ));
        }
    }
}
pub(super) fn project(
    tool: &crate::activity::ToolDetail,
    args: &Value,
    data: &Value,
) -> Vec<Block> {
    let mut out = vec![];
    match tool.name.as_str() {
        "web_search" | "github_search_repos" => {
            for hit in list(&data["results"])
                .iter()
                .chain(list(&data["repositories"]))
            {
                out.push(Block::new(
                    Link,
                    first(hit, &["title", "name"]),
                    first(hit, &["url"]),
                ));
                let mut facts = vec![];
                if let Some(s) = hit["language"].as_str() {
                    facts.push(s.to_string());
                }
                if let Some(n) = hit["stars"].as_u64() {
                    facts.push(format!("★ {n}"));
                }
                if hit["archived"] == true {
                    facts.push("Archived".into());
                }
                if hit["fork"] == true {
                    facts.push("Fork".into());
                }
                let desc = first(hit, &["snippet", "description"]);
                if !desc.is_empty() || !facts.is_empty() {
                    out.push(Block::new(Quote, facts.join(" · "), desc));
                }
            }
            if out.is_empty() && data["error"].is_null() && data.is_object() {
                out.push(Block::new(Empty, "", "No results"));
            }
            if data["incomplete"] == true {
                out.push(Block::new(
                    Warning,
                    "",
                    "Only partial results were returned.",
                ));
            }
        }
        "web_fetch" => {
            let url = data["url"]
                .as_str()
                .or_else(|| args["url"].as_str())
                .unwrap_or_default();
            out.push(Block::new(Link, first(data, &["title"]), url));
            let lines = list(&data["lines"])
                .iter()
                .filter_map(|l| l["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            out.push(Block::new(
                Quote,
                "",
                if lines.is_empty() {
                    first(data, &["text", "content"])
                } else {
                    &lines
                },
            ));
        }
        "web_download" if data["status"] == "created" => {
            out.push(Block::new(
                Success,
                if data["sha256_verified"] == true {
                    "Downloaded and verified"
                } else {
                    "Downloaded"
                },
                if data["storage"] == "session" {
                    "Saved for this session"
                } else {
                    first(data, &["path"])
                },
            ));
            if let Some(url) = data["url"].as_str() {
                out.push(Block::new(Link, "Source", url));
            }
        }
        "skills_list" => catalog(
            &mut out,
            if list(&data["metadata"]).is_empty() {
                &data["skills"]
            } else {
                &data["metadata"]
            },
        ),
        "skill_read" | "artifact_read" => {
            if let Some(text) = data["text"].as_str() {
                out.push(Block::new(
                    if tool.name == "skill_read" {
                        Text
                    } else {
                        Code
                    },
                    first(data, &["path", "name"]),
                    text,
                ));
            }
        }
        "artifact_list" => catalog(&mut out, &data["artifacts"]),
        "artifact_write" if data["status"] == "saved" => {
            out.push(Block::new(Success, "Saved", first(args, &["name"])))
        }
        "tool_search" | "tool_list" => catalog(&mut out, &data["tools"]),
        name if name.starts_with("mcp_") => mcp(&mut out, data),
        _ => {}
    }
    out
}
fn mcp(out: &mut Vec<Block>, data: &Value) {
    for key in [
        "tools",
        "prompts",
        "servers",
        "status",
        "resources",
        "resourceTemplates",
        "resourceSubscriptions",
    ] {
        catalog(out, &data[key]);
    }
    catalog(out, &data["completion"]["values"]);
    if data["cancelled"] == true {
        out.push(Block::new(Success, "", "Task cancelled"));
    }
    let task = data.get("task").unwrap_or(data);
    if let Some(s) = task["status"].as_str() {
        out.push(Block::new(
            if s == "failed" { Warning } else { Item },
            super::title(s),
            first(task, &["statusMessage"]),
        ));
    }
    let payload = task.get("result").unwrap_or(task);
    let error = payload["isError"] == true;
    for message in list(&payload["messages"]) {
        content(out, first(message, &["role"]), &message["content"], error);
    }
    let start = out.len();
    for part in list(&payload["content"])
        .iter()
        .chain(list(&payload["contents"]))
    {
        content(out, "", part, error);
    }
    if out.len() == start {
        let result = payload.get("structuredContent").unwrap_or(payload);
        content(out, "", result, error);
        catalog(out, &result["results"]);
    }
}
fn content(out: &mut Vec<Block>, role: &str, part: &Value, error: bool) {
    let part = part.get("resource").unwrap_or(part);
    let label = if role.is_empty() {
        first(part, &["title", "name", "uri"])
    } else {
        role
    };
    let text = part
        .as_str()
        .unwrap_or_else(|| first(part, &["text", "message", "summary", "answer"]));
    if !text.is_empty() {
        out.push(Block::new(if error { Warning } else { Quote }, label, text));
    } else if part["type"] == "resource_link" {
        out.push(Block::new(Link, label, first(part, &["uri"])));
    } else if part["blob"].is_string() || part["data"].is_string() {
        out.push(Block::new(Item, label, "Attachment"));
    }
}
#[test]
fn schemas_are_not_descriptions() {
    let mut out = vec![];
    catalog(
        &mut out,
        &serde_json::json!([{"name":"read","description":"Read a file","inputSchema":{"private":true}}]),
    );
    assert_eq!(out[0].body, "Read a file");
}
