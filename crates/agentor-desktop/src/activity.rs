//! Project worker adapter: display only a short target, not complete argument payloads.
use agentor_desktop_model::activity::Activity;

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
    let mut data = Activity::from_restored([
        (101, "read  Cargo.toml".into(), Some(true)),
        (101, "shell  cargo check".into(), Some(false)),
        (101, "shell  cargo test · Process #1".into(), Some(true)),
        (101, "read  README.md".into(), None),
    ]);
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
