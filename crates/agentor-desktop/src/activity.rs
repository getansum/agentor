//! Project worker adapter: display only a short target, not complete argument payloads.
use agentor_desktop_model::activity::{Activity, CriterionStatus, Cursor, Goal, GoalStatus};
use agentor_protocol::Progress;
use agentor_runtime::goal::{
    CriterionStatus as RuntimeCriterion, GoalSnapshot, GoalStatus as RuntimeStatus,
};

pub fn goal(snapshot: &GoalSnapshot) -> Goal {
    Goal {
        outcome: snapshot.spec.outcome.clone(),
        status: match snapshot.status {
            RuntimeStatus::Active => GoalStatus::Active,
            RuntimeStatus::Completed => GoalStatus::Completed,
            RuntimeStatus::Cancelled => GoalStatus::Cancelled,
        },
        criteria: snapshot
            .criteria()
            .map(|(text, status, _)| {
                (
                    text.to_owned(),
                    match status {
                        RuntimeCriterion::Pending => CriterionStatus::Pending,
                        RuntimeCriterion::InProgress => CriterionStatus::InProgress,
                        RuntimeCriterion::Verified => CriterionStatus::Verified,
                        RuntimeCriterion::Failed => CriterionStatus::Failed,
                        RuntimeCriterion::Blocked => CriterionStatus::Blocked,
                    },
                )
            })
            .collect(),
    }
}

#[test]
fn projects_goal_lifecycle_and_acceptance_progress() {
    let snapshot: GoalSnapshot = serde_json::from_value(serde_json::json!({
        "id": 1,
        "revision": 2,
        "spec": {"outcome": "Run the build", "constraints": ["Compile", "Test"]},
        "status": "active",
        "progress": [{"criterion_id":1, "status":"verified"}]
    }))
    .unwrap();
    let active = goal(&snapshot);
    assert_eq!(active.outcome, "Run the build");
    assert_eq!(active.status, GoalStatus::Active);
    assert_eq!(
        active.criteria,
        [
            ("Compile".into(), CriterionStatus::Verified),
            ("Test".into(), CriterionStatus::Pending),
        ]
    );
    let mut snapshot = snapshot;
    snapshot.status = RuntimeStatus::Completed;
    assert_eq!(goal(&snapshot).status, GoalStatus::Completed);
    snapshot.status = RuntimeStatus::Cancelled;
    assert_eq!(goal(&snapshot).status, GoalStatus::Cancelled);
}

pub fn label(name: &str, arguments: &str) -> String {
    let Ok(fields) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return name.into();
    };
    let target = [
        "path",
        "paths",
        "pattern",
        "script",
        "program",
        "query",
        "id",
        "directory",
    ]
    .into_iter()
    .find_map(|key| {
        let field = fields.get(key)?;
        field
            .as_str()
            .or_else(|| field.as_array()?.first()?.as_str())
    });
    match target {
        Some(text) => format!(
            "{name}  {}",
            text.chars()
                .take(140)
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        ),
        None => name.into(),
    }
}

pub fn example() -> Activity {
    let mut data = Activity::default();
    let mut cursor = Cursor::default();
    // One model response: provider reasoning (collapsed "Thinking"), prose written
    // alongside the tool call (a regular message), then the call itself. Display only.
    for fragment in ["The build failed on ", "one unresolved import; "] {
        cursor.record(&mut data, Progress::ReasoningDelta(fragment), || 101, label);
    }
    cursor.record(
        &mut data,
        Progress::TextDelta("План ясен: смотрю манифест и источник, затем проверяю сборку."),
        || 101,
        label,
    );
    for event in [
        Progress::ToolStarted {
            id: "a",
            name: "read",
            arguments_json: r#"{"path":"Cargo.toml"}"#,
        },
        Progress::ToolDetail {
            id: "a",
            result: r#"{"lines":[{"number":1,"text":"[workspace]"},{"number":2,"text":"resolver = \"3\""}],"next_line":3}"#,
            diff: None,
        },
        Progress::ToolFinished {
            id: "a",
            name: "read",
            ok: true,
        },
        Progress::ModelStepEnded,
        Progress::ToolStarted {
            id: "source",
            name: "read",
            arguments_json: r#"{"path":"src/main.rs"}"#,
        },
        Progress::ToolDetail {
            id: "source",
            result: r#"{"lines":[{"number":1,"text":"fn main() {}"}]}"#,
            diff: None,
        },
        Progress::ToolFinished {
            id: "source",
            name: "read",
            ok: true,
        },
        Progress::ToolStarted {
            id: "b",
            name: "shell",
            arguments_json: r#"{"script":"cargo check"}"#,
        },
        Progress::ToolDetail {
            id: "b",
            result: r#"{"exit_code":1,"stderr":{"text":"error: build failed"}}"#,
            diff: None,
        },
        Progress::ToolFinished {
            id: "b",
            name: "shell",
            ok: false,
        },
        Progress::ToolStarted {
            id: "c",
            name: "shell",
            arguments_json: r#"{"script":"cargo test"}"#,
        },
        Progress::ToolFinished {
            id: "c",
            name: "shell",
            ok: true,
        },
        Progress::ToolSummary {
            id: "c",
            name: "shell",
            summary: agentor_protocol::ToolSummary::Process {
                id: Some(1),
                elapsed_ms: 1,
            },
        },
        Progress::ToolStarted {
            id: "edit-example",
            name: "edit",
            arguments_json: r#"{"path":"README.md"}"#,
        },
        Progress::ToolDetail {
            id: "edit-example",
            result: r#"{"path":"README.md","status":"edited"}"#,
            diff: Some(
                "File: README.md\n@@ -1,2 +1,2 @@\n-Old title\n+Agentor Desktop\n Local workspace\n",
            ),
        },
        Progress::ToolSummary {
            id: "edit-example",
            name: "edit",
            summary: agentor_protocol::ToolSummary::Changes {
                files: 1,
                lines: Some((1, 1)),
            },
        },
        Progress::ToolFinished {
            id: "edit-example",
            name: "edit",
            ok: true,
        },
    ] {
        cursor.record(&mut data, event, || 101, label);
    }
    for (name, arguments_json, result) in [
        (
            "grep",
            r#"{"pattern":"main"}"#,
            r#"{"lines":[{"path":"src/main.rs","number":5,"matched":true,"text":"fn main() {"},{"path":"src/main.rs","number":6,"matched":false,"text":"    start();"}]}"#,
        ),
        (
            "git_status",
            "{}",
            r#"{"text":"? docs/guide.md\n1 .M N... 100644 100644 100644 abc def src/main.rs"}"#,
        ),
        (
            "web_search",
            r#"{"query":"Rust book"}"#,
            r#"{"results":[{"title":"The Rust Programming Language","url":"https://doc.rust-lang.org/book/","snippet":"Chapters and examples"}]}"#,
        ),
    ] {
        for event in [
            Progress::ToolStarted {
                id: name,
                name,
                arguments_json,
            },
            Progress::ToolDetail {
                id: name,
                result,
                diff: None,
            },
            Progress::ToolFinished {
                id: name,
                name,
                ok: true,
            },
        ] {
            cursor.record(&mut data, event, || 101, label);
        }
    }
    cursor.record_at(
        &mut data,
        Progress::ToolStarted {
            id: "d",
            name: "read",
            arguments_json: r#"{"path":"README.md"}"#,
        },
        101,
        label,
    );
    data.finish_restore();
    data.working = true;
    for (id, text) in [
        "Review the test results",
        "Compare the screenshot with the previous layout",
    ]
    .into_iter()
    .enumerate()
    {
        data.queued
            .push(agentor_desktop_model::activity::QueuedMessage {
                id: agentor_desktop_model::activity::QueueId::Input(id as u64),
                text: text.into(),
                images: id,
            });
    }
    data
}

#[test]
fn restored_call_without_result_is_neither_running_nor_successful() {
    let log = example();
    let last = log.steps.last().unwrap();
    assert_eq!(last.status, agentor_desktop_model::activity::Status::Info);
    assert_eq!(last.label, "read  README.md · No recorded result");
}
