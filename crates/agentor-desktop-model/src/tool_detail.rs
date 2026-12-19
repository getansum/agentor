//! Human-readable tool arguments. Raw JSON is an input format, not a view.
use serde_json::{Map, Value};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Props {
    pub action: String,
    pub fields: Vec<Field>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub label: String,
    pub value: String,
}

impl Props {
    pub fn new(name: &str, arguments: &str) -> Self {
        let Ok(Value::Object(arguments)) = serde_json::from_str(arguments) else {
            return Self {
                action: format!("Run {name}"),
                fields: vec![Field {
                    label: "Request".into(),
                    value: arguments.into(),
                }],
            };
        };
        let mut props = Self {
            action: action(name),
            fields: Vec::new(),
        };
        match name {
            "shell" => {
                props.text("Command", "script", &arguments);
                props.text("Shell", "shell", &arguments);
                props.flags(
                    &arguments,
                    &[
                        ("background", "Run in background"),
                        ("pty", "Use a terminal"),
                    ],
                );
            }
            "exec" => {
                props.text("Program", "program", &arguments);
                props.list("Arguments", "args", &arguments);
                props.flags(
                    &arguments,
                    &[
                        ("background", "Run in background"),
                        ("pty", "Use a terminal"),
                    ],
                );
            }
            "read" => {
                props.text("File or directory", "path", &arguments);
                props.range(&arguments);
                props.text("Continue after", "after", &arguments);
            }
            "read_batch" => {
                props.list("Files", "paths", &arguments);
                props.range(&arguments);
            }
            "write" => {
                props.text("File", "path", &arguments);
                props.text("Content", "text", &arguments);
            }
            "edit" => {
                props.text("File", "path", &arguments);
                props.replacements("changes", &arguments);
            }
            "apply_patch" => {
                if let Some(files) = arguments.get("files").and_then(Value::as_array) {
                    for file in files {
                        if let Some(path) = file.get("path").and_then(Value::as_str) {
                            props.push("File", path);
                        }
                        props.replacements_from(file.get("changes"));
                    }
                }
            }
            "glob" => {
                props.text("File pattern", "pattern", &arguments);
                props.text("Directory", "directory", &arguments);
            }
            "grep" => {
                props.list("Search for", "pattern", &arguments);
                props.text("Directory", "directory", &arguments);
                props.list("Include", "include", &arguments);
                props.list("Exclude", "exclude", &arguments);
                props.text("File type", "file_type", &arguments);
                props.text("Results", "mode", &arguments);
                props.flags(
                    &arguments,
                    &[
                        ("literal", "Literal text"),
                        ("case_insensitive", "Ignore case"),
                        ("word", "Whole words"),
                        ("multiline", "Multiline"),
                        ("pcre2", "PCRE2 syntax"),
                    ],
                );
            }
            "symbols" | "project_map" => {
                props.text("File", "path", &arguments);
                props.list("Files", "paths", &arguments);
                props.text("Name contains", "name", &arguments);
            }
            "web_search" | "github_search_repos" => {
                props.text("Search query", "query", &arguments);
                props.text("Language", "language", &arguments);
                props.text("Owner", "owner", &arguments);
                props.text("Topic", "topic", &arguments);
                props.number("Results", "limit", &arguments);
                props.number("Page", "page", &arguments);
                props.text("Sort by", "sort", &arguments);
                props.flags(
                    &arguments,
                    &[("archived", "Include archived"), ("fork", "Include forks")],
                );
            }
            "web_fetch" | "web_download" => {
                props.text("URL", "url", &arguments);
                props.text("Save to", "path", &arguments);
            }
            "tool_search" => {
                props.list("Tools", "names", &arguments);
                props.text("Search for", "query", &arguments);
            }
            "skill_read" => {
                props.text("Skill", "id", &arguments);
                props.text("Resource", "path", &arguments);
                props.text("Instructions", "arguments", &arguments);
            }
            "agent_start" => {
                props.text("Agent", "id", &arguments);
                props.text("Task", "prompt", &arguments);
                props.text("Work item", "item", &arguments);
                props.text("Profile", "profile", &arguments);
                props.list("Paths", "paths", &arguments);
            }
            "agent_wait" => {
                props.text("Agent", "id", &arguments);
                props.list("Agents", "ids", &arguments);
            }
            "agent_diff" => {
                props.text("Agent", "id", &arguments);
                props.text("File", "path", &arguments);
            }
            "team_send" => {
                props.text("Recipient", "to", &arguments);
                props.text("Message", "body", &arguments);
            }
            "team_add" => {
                props.text("Work item", "id", &arguments);
                props.text("Expected result", "expected_result", &arguments);
                props.text("Type", "requirement", &arguments);
                props.list("Depends on", "dependencies", &arguments);
            }
            "session_goal" => {
                props.text("Operation", "action", &arguments);
                props.text("Outcome", "outcome", &arguments);
                props.list("Requirements", "constraints", &arguments);
                props.text("Evidence", "evidence", &arguments);
            }
            "question" => {
                props.text("Question", "question", &arguments);
                if let Some(options) = arguments.get("options").and_then(Value::as_array) {
                    let options = options
                        .iter()
                        .filter_map(|option| option.get("label").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !options.is_empty() {
                        props.push("Options", options);
                    }
                }
            }
            "memory_search" => props.text("Search for", "query", &arguments),
            "memory_add" => {
                props.text("Note", "text", &arguments);
                props.text("Reference", "reference", &arguments);
            }
            _ => {
                if let Some(action) = name.strip_prefix("process_") {
                    props.action = match action {
                        "status" => "Check background command",
                        "output" => "Read command output",
                        "wait" => "Wait for background command",
                        "stop" => "Stop background command",
                        "input" => "Write to terminal",
                        "resize" => "Resize terminal",
                        _ => "Manage background command",
                    }
                    .into();
                    props.number("Process", "id", &arguments);
                    props.list("Also wait for", "also", &arguments);
                    props.text("Input", "text", &arguments);
                    props.number("Rows", "rows", &arguments);
                    props.number("Columns", "columns", &arguments);
                } else if let Some(action) = name.strip_prefix("agent_") {
                    props.action = format!("{} agent", title(action));
                    props.text("Agent", "id", &arguments);
                    props.text("Work item", "item", &arguments);
                } else if let Some(action) = name.strip_prefix("team_") {
                    props.action = format!("Team: {}", title(action));
                    props.text("Work item", "item", &arguments);
                    props.text("Member", "id", &arguments);
                    props.text("Outcome", "outcome", &arguments);
                } else if let Some(action) = name.strip_prefix("artifact_") {
                    props.action = format!("{} artifact", title(action));
                    props.text("Artifact", "id", &arguments);
                    props.text("Content", "text", &arguments);
                } else {
                    props.generic(&arguments);
                }
            }
        }
        if props.fields.is_empty()
            && !matches!(
                name,
                "tool_list"
                    | "skills_list"
                    | "team_receive"
                    | "team_members"
                    | "team_board"
                    | "artifact_list"
            )
        {
            props.generic(&arguments);
        }
        props
    }

    fn push(&mut self, label: &str, value: impl Into<String>) {
        self.fields.push(Field {
            label: label.into(),
            value: value.into(),
        });
    }

    fn text(&mut self, label: &str, key: &str, args: &Map<String, Value>) {
        if let Some(value) = args
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            self.push(label, value);
        }
    }

    fn number(&mut self, label: &str, key: &str, args: &Map<String, Value>) {
        if let Some(value) = args.get(key).and_then(Value::as_number) {
            self.push(label, value.to_string());
        }
    }

    fn list(&mut self, label: &str, key: &str, args: &Map<String, Value>) {
        if let Some(value) = args.get(key) {
            let values: Vec<String> = match value {
                Value::String(value) => vec![value.clone()],
                Value::Array(values) => values.iter().map(display).collect(),
                _ => return,
            };
            if !values.is_empty() {
                self.push(label, values.join("\n"));
            }
        }
    }

    fn range(&mut self, args: &Map<String, Value>) {
        let start = args.get("start_line").and_then(Value::as_u64);
        let end = args.get("end_line").and_then(Value::as_u64);
        if start.is_some() || end.is_some() {
            self.push(
                "Lines",
                format!(
                    "{}–{}",
                    start.map_or("1".into(), |n| n.to_string()),
                    end.map_or("end".into(), |n| n.to_string())
                ),
            );
        }
    }

    fn flags(&mut self, args: &Map<String, Value>, flags: &[(&str, &str)]) {
        for (key, label) in flags {
            if args.get(*key).and_then(Value::as_bool) == Some(true) {
                self.push("Options", *label);
            }
        }
    }

    fn replacements(&mut self, key: &str, args: &Map<String, Value>) {
        self.replacements_from(args.get(key));
    }

    fn replacements_from(&mut self, changes: Option<&Value>) {
        let Some(changes) = changes.and_then(Value::as_array) else {
            return;
        };
        for (index, change) in changes.iter().enumerate() {
            let old = change
                .get("old")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let new = change
                .get("new")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !old.is_empty() {
                self.push(&format!("Replace {}", index + 1), old);
            }
            if !new.is_empty() {
                self.push(&format!("With {}", index + 1), new);
            }
        }
    }

    fn generic(&mut self, args: &Map<String, Value>) {
        for (key, value) in args {
            if matches!(
                key.as_str(),
                "snapshot_id" | "if_unchanged" | "revision" | "offset" | "start_byte"
            ) {
                continue;
            }
            let value = display(value);
            if !value.is_empty() {
                self.push(&title(key), value.clone());
            }
        }
    }
}

fn action(name: &str) -> String {
    match name {
        "shell" => "Run shell command",
        "exec" => "Run executable",
        "read" => "Read file or directory",
        "read_batch" => "Read files",
        "write" => "Write file",
        "edit" => "Edit file",
        "apply_patch" => "Edit files",
        "glob" => "Find files",
        "grep" => "Search file contents",
        "symbols" => "Inspect Rust declarations",
        "project_map" => "Map Rust declarations",
        "web_search" => "Search the web",
        "github_search_repos" => "Search GitHub repositories",
        "web_fetch" => "Fetch web page",
        "web_download" => "Download file",
        "tool_search" => "Find tools",
        "tool_list" => "List available tools",
        "skills_list" => "List available skills",
        "skill_read" => "Read skill instructions",
        "agent_start" => "Start agent",
        "agent_wait" => "Wait for agent",
        "agent_diff" => "Review agent changes",
        "team_send" => "Send team message",
        "team_add" => "Add team work item",
        "session_goal" => "Update session goal",
        "question" => "Ask a question",
        "memory_search" => "Search project memory",
        "memory_add" => "Save project note",
        _ => return format!("Run {name}"),
    }
    .into()
}

fn title(text: &str) -> String {
    let mut words = text.split('_').map(|word| {
        let mut chars = word.chars();
        chars
            .next()
            .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
            .unwrap_or_default()
    });
    words.next().unwrap_or_default()
        + &words
            .map(|word| format!(" {}", word.to_lowercase()))
            .collect::<String>()
}

fn display(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Null => String::new(),
        Value::Bool(value) => if *value { "Yes" } else { "No" }.into(),
        Value::Number(value) => value.to_string(),
        Value::Array(values) => values
            .iter()
            .map(display)
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(values) => values
            .iter()
            .map(|(key, value)| format!("{}: {}", title(key), display(value)))
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_and_files_have_purposeful_views_without_json() {
        let shell = Props::new(
            "shell",
            r#"{"script":"cargo test -p agentor-desktop","background":true}"#,
        );
        assert_eq!(shell.action, "Run shell command");
        assert_eq!(
            shell.fields,
            [
                Field {
                    label: "Command".into(),
                    value: "cargo test -p agentor-desktop".into(),
                },
                Field {
                    label: "Options".into(),
                    value: "Run in background".into(),
                },
            ]
        );
        let read = Props::new(
            "read",
            r#"{"path":"src/main.rs","start_line":10,"end_line":20,"snapshot_id":"secret"}"#,
        );
        assert_eq!(
            read.fields,
            [
                Field {
                    label: "File or directory".into(),
                    value: "src/main.rs".into(),
                },
                Field {
                    label: "Lines".into(),
                    value: "10–20".into(),
                },
            ]
        );
        let edit = Props::new(
            "edit",
            r#"{"path":"README.md","changes":[{"old":"Old title","new":"New title"}]}"#,
        );
        assert_eq!(edit.fields[1].label, "Replace 1");
        assert_eq!(edit.fields[1].value, "Old title");
        assert_eq!(edit.fields[2].value, "New title");
    }

    #[test]
    fn search_and_external_tools_use_labels_not_serialized_objects() {
        let search = Props::new(
            "grep",
            r#"{"pattern":["Goal","Activity"],"directory":"crates","include":"*.rs","case_insensitive":true}"#,
        );
        assert_eq!(search.action, "Search file contents");
        assert_eq!(search.fields[0].value, "Goal\nActivity");
        assert!(
            search
                .fields
                .iter()
                .any(|field| field.value == "Ignore case")
        );
        let external = Props::new(
            "mcp__docs__lookup",
            r#"{"query":"session titles","options":{"limit":3}}"#,
        );
        assert_eq!(external.action, "Run mcp__docs__lookup");
        assert_eq!(
            external
                .fields
                .iter()
                .find(|field| field.label == "Options")
                .map(|field| field.value.as_str()),
            Some("Limit: 3")
        );
        assert!(external.fields.iter().any(|field| field.label == "Query"));
        assert!(
            !external
                .fields
                .iter()
                .any(|field| field.value.contains('{'))
        );
    }
}
