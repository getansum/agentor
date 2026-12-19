use std::{fs, path::Path};

use agentor_model::ToolCall;
use agentor_tools::Workspace;
use serde_json::{Value, json};

use super::{Dispatcher, ToolOutput, read_only_policy};

fn write_skill(root: &Path, id: &str, source: impl AsRef<[u8]>) {
    let dir = root.join(".agentor/skills").join(id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), source).unwrap();
}

fn call(name: &str, args: Value) -> ToolCall {
    ToolCall {
        id: "skill-test".into(),
        name: name.into(),
        arguments: serde_json::from_value(args).unwrap(),
    }
}

async fn invoke(dispatcher: &mut Dispatcher, name: &str, args: Value) -> Value {
    let ToolOutput::Data(data) = dispatcher.invoke(&call(name, args)).await.unwrap() else {
        panic!("expected tool data");
    };
    data
}

#[tokio::test]
async fn lists_metadata_and_loads_the_chosen_skill_by_its_existing_id() {
    let root = tempfile::tempdir().unwrap();
    write_skill(
        root.path(),
        "Testing_v2",
        "\u{feff}---\r\nname: Rust testing\r\ndescription: \"Run tests: проверка\"\r\n---\r\nDETAILS",
    );
    write_skill(root.path(), "legacy", "# No front matter");
    write_skill(root.path(), "invalid.id", "# Invalid directory ID");
    fs::create_dir_all(root.path().join(".agentor/skills/missing")).unwrap();

    let workspace = Workspace::new(root.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, read_only_policy());
    let tools = invoke(
        &mut dispatcher,
        "tool_search",
        json!({"names":["skills_list", "skill_read"]}),
    )
    .await;
    assert_eq!(tools["tools"][0]["name"], "skills_list");
    assert_eq!(tools["tools"][1]["name"], "skill_read");
    let page = invoke(&mut dispatcher, "skills_list", json!({})).await;
    assert_eq!(page["skills"], json!(["Testing_v2", "legacy"]));
    assert_eq!(page["metadata"][0]["name"], "Rust testing");
    assert_eq!(page["metadata"][0]["description"], "Run tests: проверка");
    assert_eq!(page["metadata"][0]["provenance"]["source"], "agentor");
    assert!(page["next_after"].is_null());
    let chosen = invoke(
        &mut dispatcher,
        "skill_read",
        json!({"id":page["metadata"][0]["id"],"path":"SKILL.md","arguments":""}),
    )
    .await;
    assert_eq!(chosen["id"], "Testing_v2");
    assert_eq!(chosen["text"], "DETAILS");
    assert!(chosen["argument_adjustments"].is_array());
    assert!(
        dispatcher
            .invoke(&call("skill_read", json!({"id":"../Testing_v2"})))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn bounds_metadata_and_paginates_without_reading_skill_bodies() {
    let root = tempfile::tempdir().unwrap();
    for id in 0..16 {
        write_skill(root.path(), &format!("a{id:02}"), "# Legacy");
    }
    fs::create_dir(root.path().join(".agentor/skills/missing")).unwrap();
    write_skill(
        root.path(),
        "z0-oversize",
        format!(
            "---\n#{}\nname: hidden\ndescription: hidden\n---\n",
            "x".repeat(4096)
        ),
    );
    write_skill(
        root.path(),
        "z1-duplicate",
        "---\nname: first\nname: second\ndescription: hidden\n---\n",
    );
    write_skill(
        root.path(),
        "z2-long-name",
        format!("---\nname: {}\ndescription: hidden\n---\n", "界".repeat(27)),
    );
    write_skill(
        root.path(),
        "z3-long-description",
        format!("---\nname: test\ndescription: {}\n---\n", "界".repeat(171)),
    );
    write_skill(
        root.path(),
        "z4-control",
        "---\nname: test\ndescription: \"one\\ntwo\"\n---\n",
    );
    write_skill(
        root.path(),
        "z5-unclosed",
        "---\nname: test\ndescription: hidden\n",
    );
    write_skill(
        root.path(),
        "z6-body",
        b"---\nname: test\ndescription: usable\n---\n\xff\0",
    );

    let workspace = Workspace::new(root.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, read_only_policy());
    let first = invoke(&mut dispatcher, "skills_list", json!({})).await;
    assert_eq!(first["skills"].as_array().unwrap().len(), 16);
    assert_eq!(first["next_after"], "a15");
    let second = invoke(
        &mut dispatcher,
        "skills_list",
        json!({"after":first["next_after"]}),
    )
    .await;
    assert_eq!(
        second["skills"],
        json!([
            "z2-long-name",
            "z3-long-description",
            "z4-control",
            "z6-body"
        ])
    );
    assert_eq!(second["metadata"][3]["description"], "usable");
    assert!(second["next_after"].is_null());
}

#[cfg(unix)]
#[tokio::test]
async fn does_not_discover_or_read_skill_files_outside_the_workspace() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    write_skill(
        outside.path(),
        "secret",
        "---\nname: secret\ndescription: private\n---\n",
    );
    let dir = root.path().join(".agentor/skills/linked");
    fs::create_dir_all(&dir).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join(".agentor/skills/secret/SKILL.md"),
        dir.join("SKILL.md"),
    )
    .unwrap();

    let workspace = Workspace::new(root.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, read_only_policy());
    let page = invoke(&mut dispatcher, "skills_list", json!({})).await;
    assert_eq!(page["skills"], json!([]));
    assert_eq!(page["metadata"], json!([]));
    assert!(
        dispatcher
            .invoke(&call("skill_read", json!({"id":"linked"})))
            .await
            .is_err()
    );
}
