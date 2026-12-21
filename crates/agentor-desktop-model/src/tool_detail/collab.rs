//! Conversation, assignments and their evidence. Only project user-facing fields.
use super::{Block, Style, title};
use crate::activity::ToolDetail;
use Style::*;
use serde_json::Value;

pub(super) fn project(tool: &ToolDetail, args: &Value, data: &Value) -> Vec<Block> {
    let mut out = vec![];
    match tool.name.as_str() {
        "question" => question(&mut out, args, data),
        "session_goal" => goal(&mut out, args, data),
        "memory_add" | "memory_search" => memory(&mut out, args, data),
        "agent_diff" => versions(&mut out, args, data),
        name if name.starts_with("agent_") => agent(&mut out, name, args, data),
        name if name.starts_with("team_") => team(&mut out, name, args, data),
        _ => (),
    }
    out
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}
fn rows(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn strings(value: &Value) -> impl Iterator<Item = &str> {
    rows(value).iter().filter_map(Value::as_str)
}
fn push(out: &mut Vec<Block>, style: Style, label: &str, body: &str) {
    if !body.is_empty() {
        out.push(Block::new(style, label, body));
    }
}
fn list(out: &mut Vec<Block>, label: &str, value: &Value) {
    push(
        out,
        Text,
        label,
        &strings(value).collect::<Vec<_>>().join("\n"),
    );
}
fn heading(parts: &[&str]) -> String {
    parts
        .iter()
        .copied()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

fn versions(out: &mut Vec<Block>, args: &Value, data: &Value) {
    let path = data["path"].as_str().unwrap_or(text(&args["path"]));
    push(out, Heading, "", path);
    for (field, label, style) in [
        ("base", "Original", Removed),
        ("current", "In project", Code),
        ("proposed", "Agent proposal", Added),
    ] {
        match data.get(field) {
            Some(Value::String(s)) if s.is_empty() => out.push(Block::new(
                Empty,
                label,
                if args["offset"].as_u64().unwrap_or_default() > 0 {
                    "End of file"
                } else {
                    "Empty file"
                },
            )),
            Some(Value::String(s)) => out.push(Block::new(style, label, s)),
            Some(Value::Null) => out.push(Block::new(
                Empty,
                label,
                if field == "proposed" {
                    "File deleted"
                } else {
                    "File absent"
                },
            )),
            _ => (),
        }
    }
    if data["next_offset"].is_number() {
        out.push(Block::new(Text, "", "More file content follows."));
    }
}

fn agent(out: &mut Vec<Block>, name: &str, a: &Value, d: &Value) {
    let id = d["id"].as_str().unwrap_or(text(&a["id"]));
    let work = if name == "agent_accept" {
        d
    } else {
        &d["work"]
    };
    let item = work["item"].as_str().unwrap_or(text(&a["item"]));
    let state = if work["accepted"] == true {
        "Accepted"
    } else if work["partial"] == true {
        "Partially published"
    } else if work["published"] == true {
        "Published"
    } else if work["ready"] == true {
        "Ready for review"
    } else {
        ""
    };
    let phase = d["phase"].as_str().unwrap_or(text(&d["status"]));
    push(
        out,
        Heading,
        "",
        &heading(&[id, item, &title(phase), state]),
    );
    if name == "agent_start" {
        push(out, Quote, &format!("To {id}"), text(&a["prompt"]));
        list(
            out,
            if item.is_empty() {
                "Suggested files"
            } else {
                "Assigned files"
            },
            &a["paths"],
        );
    }
    if d["stale"] == true {
        out.push(Block::new(
            Warning,
            "",
            "This reply belongs to an earlier goal.",
        ));
    }
    push(out, Quote, id, text(&d["reply"]));
    push(
        out,
        Quote,
        &format!("{id} · Earlier goal"),
        text(&d["historical_reply"]),
    );
    push(out, Quote, id, text(&d["question"]["text"]));
    options(out, &d["question"]);
    push(out, Warning, id, text(&d["worker_error"]));
    push(out, Warning, id, text(&work["reason"]));
    push(out, Warning, id, text(&d["reason"]));
    if d["status"] == "wait_yielded" {
        push(
            out,
            Text,
            "Waiting paused",
            &title(text(&d["notice"]["event"])),
        );
    }
    for resolution in rows(&a["resolutions"]) {
        push(
            out,
            Code,
            text(&resolution["path"]),
            text(&resolution["merged"]),
        );
    }
    if d["paths"].is_array() {
        list(out, "Published files", &d["paths"]);
    } else {
        list(out, "Changed files", &work["changed_paths"]);
    }
    list(out, "Outside initial scope", &work["additional_paths"]);
    list(out, "Confirmed updates", &d["confirmed_paths"]);
    list(out, "Updates not confirmed", &d["unknown_paths"]);
}

fn team(out: &mut Vec<Block>, name: &str, a: &Value, d: &Value) {
    match name {
        "team_send" => push(
            out,
            Quote,
            &format!("To {}", text(a.get("recipient").unwrap_or(&a["to"]))),
            text(&a["body"]),
        ),
        "team_receive" => {
            for m in rows(&d["messages"]).iter().chain(d.get("message")) {
                push(out, Quote, text(&m["from"]), text(&m["body"]));
            }
            if out.is_empty() && (d.get("message").is_some() || d["messages"].is_array()) {
                out.push(Block::new(Empty, "", "No unread messages"));
            }
            if let Some(n @ 1..) = d["remaining"].as_u64() {
                out.push(Block::new(Text, "", format!("{n} more unread")));
            }
        }
        "team_members" => {
            for member in rows(&d["members"]) {
                let id = &member["instance_id"];
                let role = if id == &d["coordinator"] {
                    "Coordinator"
                } else {
                    "Member"
                };
                let who = if id == &d["self"] { "You" } else { "" };
                out.push(Block::new(
                    Item,
                    text(id),
                    heading(&[role, who, text(&member["profile_id"])]),
                ));
            }
        }
        "team_board" => {
            push(out, Heading, "", text(&d["goal"]));
            for row in rows(&d["items"]) {
                work_item(out, row, text(&row["status"]));
            }
            if d["items"].is_array() && rows(&d["items"]).is_empty() {
                out.push(Block::new(Empty, "", "No work items"));
            }
            if d["next_offset"].is_number() {
                out.push(Block::new(Text, "", "More assignments follow."));
            }
        }
        "team_add" => work_item(out, a, text(&d["status"])),
        "team_claim" | "team_finish" | "team_submit" | "team_accept" | "team_rework" => {
            let status = if d["claimed"] == true {
                "Claimed"
            } else if d["status"] == "ready" {
                "Returned for reassignment"
            } else {
                text(&d["status"])
            };
            let label = heading(&[text(&a["item"]), text(&a["id"])]);
            push(
                out,
                if status == "failed" { Warning } else { Item },
                &label,
                &title(status),
            );
            list(out, "Deliverables", &a["artifacts"]);
        }
        _ => (),
    }
}

fn work_item(out: &mut Vec<Block>, row: &Value, status: &str) {
    let label = heading(&[
        text(&row["id"]),
        &title(status),
        text(&row["assignee"]),
        &title(text(&row["requirement"])),
    ]);
    let mut lines = vec![text(&row["expected_result"]).to_owned()];
    let deps = strings(&row["dependencies"]).collect::<Vec<_>>();
    if !deps.is_empty() {
        lines.push(format!("Depends on {}", deps.join(", ")));
    }
    if row["review_required"] == true {
        lines.push("Open this assignment for the full submission.".into());
    }
    if row["stale"] == true {
        lines.push("From an earlier goal".into());
    }
    for artifact in strings(&row["artifacts"]) {
        if artifact
            .strip_prefix("work-item-")
            .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            lines.push("Implementation attached".into());
        } else {
            lines.push(format!("• {artifact}"));
        }
    }
    out.push(Block::new(Item, label, lines.join("\n").trim_start()));
}

fn options(out: &mut Vec<Block>, q: &Value) {
    let choices = rows(&q["options"])
        .iter()
        .filter_map(|o| o["label"].as_str())
        .collect::<Vec<_>>();
    push(
        out,
        Text,
        if q["multiple"] == true {
            "Choose one or more"
        } else {
            "Choose one"
        },
        &choices.join("\n"),
    );
}
fn question(out: &mut Vec<Block>, a: &Value, d: &Value) {
    push(out, Quote, "Question", text(&a["question"]));
    let answer = &d["selected"];
    if answer.is_array() {
        let selected = strings(answer)
            .map(|id| {
                rows(&a["options"])
                    .iter()
                    .find(|o| o["id"] == id)
                    .and_then(|o| o["label"].as_str())
                    .unwrap_or(id)
            })
            .collect::<Vec<_>>();
        push(out, Quote, "You", &selected.join("\n"));
    } else {
        match text(&d["status"]) {
            "withdrawn" => out.push(Block::new(Text, "", "Question withdrawn")),
            "skipped" => out.push(Block::new(Empty, "", "Question skipped")),
            "answered" => push(out, Quote, "You", text(&d["text"])),
            _ => {
                options(out, a);
                if d["status"] == "pending" {
                    out.push(Block::new(Text, "", "Waiting for your answer"));
                }
            }
        }
    }
}

fn memory(out: &mut Vec<Block>, a: &Value, d: &Value) {
    let scope = title(text(&d["scope"]));
    if let Some(query) = a["query"].as_str() {
        out.push(Block::new(
            Heading,
            "",
            heading(&[&scope, &format!("“{query}”")]),
        ));
    }
    for entry in rows(&d["entries"]).iter().chain(a.get("text").map(|_| a)) {
        let label = heading(&[&title(text(&entry["source"])), text(&entry["reference"])]);
        push(out, Item, &label, text(&entry["text"]));
    }
    if d["entries"].is_array() && rows(&d["entries"]).is_empty() {
        out.push(Block::new(Empty, "", "No matching notes"));
    }
    if d["truncated"] == true {
        out.push(Block::new(Text, "", "Showing the first matches only."));
    }
    let (style, message) = match text(&d["status"]) {
        "saved" => (Success, "Note saved"),
        "updated" => (Success, "Note updated"),
        "not_found" => (Warning, "Note no longer exists"),
        "conflict" => (Warning, "Note changed since it was read. Update not saved."),
        _ => return,
    };
    out.push(Block::new(style, scope, message));
}

fn goal(out: &mut Vec<Block>, a: &Value, d: &Value) {
    let g = &d["goal"];
    if g.is_null() && d.get("goal").is_some() && !d["checks"].is_array() {
        out.push(Block::new(Empty, "", "No active goal"));
        return;
    }
    let spec = if g.is_object() { &g["spec"] } else { a };
    push(
        out,
        Item,
        &heading(&["Goal", &title(text(&g["status"]))]),
        text(&spec["outcome"]),
    );
    if let Some(checks) = d["checks"].as_array() {
        if checks.is_empty() {
            out.push(Block::new(Empty, "", "No checks recorded"));
        }
        for check in checks {
            let status = match check["success"].as_bool() {
                Some(true) => "Passed",
                Some(false) => "Failed",
                None => text(&check["status"]),
            };
            let label = heading(&[
                &title(text(&check["kind"])),
                text(&check["executor"]),
                text(&check["workflow_step"]),
            ]);
            let exit = check["exit_code"]
                .as_i64()
                .map(|n| format!("Exit code {n}"))
                .unwrap_or_default();
            out.push(Block::new(
                Item,
                label,
                heading(&[&title(status), &exit, text(&check["timeout_reason"])]),
            ));
        }
        return;
    }
    let acceptance = &g["assignment"]["acceptance"];
    if acceptance.is_object() && acceptance != spec {
        if acceptance["outcome"] != spec["outcome"] {
            push(out, Text, "Original goal", text(&acceptance["outcome"]));
        }
        criteria(out, "Requirements", acceptance, &g["progress"]);
        criteria(out, "Plan", spec, &g["plan_progress"]);
    } else {
        criteria(out, "Requirements", spec, &g["progress"]);
        if g["plan_progress"].is_array() {
            criteria(out, "Plan", spec, &g["plan_progress"]);
        }
    }
    if a["action"] == "blocked" {
        push(out, Warning, "Blocked", text(&a["evidence"]));
        return;
    }
    let v = &g["verification"];
    if let Some(passed) = v["passed"].as_bool() {
        let (style, label) = if passed {
            (Success, "Verification passed")
        } else {
            (Warning, "Verification failed")
        };
        push(out, style, label, text(&v["evidence"]));
        list(out, "Coverage", &v["coverage"]);
        sources(out, v);
    }
    if d["completion"]["status"] == "requested" {
        out.push(Block::new(Text, "", "Final check requested"));
    }
}
fn criteria(out: &mut Vec<Block>, label: &str, spec: &Value, progress: &Value) {
    if !rows(&spec["constraints"]).is_empty() {
        out.push(Block::new(Heading, "", label));
    }
    for (i, requirement) in strings(&spec["constraints"]).enumerate() {
        let record = rows(progress)
            .iter()
            .find(|p| p["criterion_id"] == i + 1)
            .unwrap_or(&Value::Null);
        let state = title(record["status"].as_str().unwrap_or("pending"));
        out.push(Block::new(
            Item,
            format!("{} · {state}", i + 1),
            requirement,
        ));
        push(out, Text, "Evidence", text(&record["evidence"]));
        sources(out, record);
    }
}
fn sources(out: &mut Vec<Block>, record: &Value) {
    for source in rows(&record["sources"]) {
        let path = text(&source["path"]);
        if let Some(line) = source["line"].as_u64() {
            push(out, Code, &format!("{path}:{line}"), text(&source["quote"]));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn selections_use_labels_in_answer_order() {
        let mut out = vec![];
        question(
            &mut out,
            &json!({"question":"Which?","options":[{"id":"x","label":"First"},{"id":"y","label":"Second"}]}),
            &json!({"status":"answered","selected":["y","x"]}),
        );
        assert_eq!(out[1].style, Quote);
        assert_eq!(out[1].body, "Second\nFirst");
    }
    #[test]
    fn board_keeps_submission_with_assignment() {
        let mut out = vec![];
        team(
            &mut out,
            "team_board",
            &Value::Null,
            &json!({"items":[{"id":"fix","status":"submitted","assignee":"Ada","expected_result":"Fix tests","artifacts":["test.rs"]}]}),
        );
        assert!(out[0].label.contains("Ada"));
        assert_eq!(out[0].body, "Fix tests\n• test.rs");
    }
    #[test]
    fn reviews_distinguish_deletion_from_empty_content() {
        let mut out = vec![];
        versions(
            &mut out,
            &Value::Null,
            &json!({"base":"","current":"abc","proposed":null}),
        );
        assert_eq!(out[0].body, "Empty file");
        assert_eq!(out[1].style, Code);
        assert_eq!(out[2].body, "File deleted");
    }
    #[test]
    fn verification_uses_criterion_position_not_delivery_order() {
        let mut out = vec![];
        goal(
            &mut out,
            &Value::Null,
            &json!({"goal":{"spec":{"constraints":["one","two"]},"progress":[{"criterion_id":2,"status":"verified","evidence":"tested"}]}}),
        );
        assert!(out[1].label.contains("Pending"));
        assert!(out[2].label.contains("Verified"));
        assert_eq!(out[3].body, "tested");
    }
    #[test]
    fn notes_exclude_storage_identifiers() {
        let mut out = vec![];
        memory(
            &mut out,
            &Value::Null,
            &json!({"entries":[{"id":"private","revision":"private","source":"code","reference":"a.rs","text":"note"}]}),
        );
        assert_eq!(out[0].label, "Code · a.rs");
        assert_eq!(out[0].body, "note");
    }
}
