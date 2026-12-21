use super::{Value, display};
#[derive(Debug, PartialEq)]
pub enum Row {
    File(String),
    Note(String),
    Warning(String),
    Line(u64, String, bool),
    Entry(String, String),
}
use Row::*;
pub struct Sources(pub Vec<Row>);
fn items(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}
fn lines(out: &mut Vec<Row>, text: &str, start: u64) {
    for (i, s) in text.lines().take(800).enumerate() {
        out.push(Line(start.saturating_add(i as u64), s.into(), false));
    }
    if text.lines().nth(800).is_some() {
        out.push(Note("Preview limited to 800 lines".into()));
    }
}
fn file(out: &mut Vec<Row>, data: &Value, start: u64, search: bool) {
    let before = out.len();
    if let Some(text) = data["text"].as_str() {
        lines(out, text, start);
    }
    let mut path = "";
    for (i, line) in items(&data["lines"]).iter().enumerate() {
        if let Some(p) = line["path"].as_str()
            && p != path
        {
            path = p;
            out.push(File(path.into()));
        }
        let number = line["number"]
            .as_u64()
            .unwrap_or(start.saturating_add(i as u64));
        let text = line["text"]
            .as_str()
            .or_else(|| line.as_str())
            .unwrap_or_default();
        out.push(Line(
            number,
            text.trim_end_matches(['\r', '\n']).into(),
            search && line["matched"] != false,
        ));
    }
    for entry in items(&data["entries"]) {
        out.push(Entry(
            display(&entry["name"]),
            if entry["kind"] == "directory" {
                "Folder".into()
            } else {
                String::new()
            },
        ));
    }
    for symbol in items(&data["symbols"]) {
        let start = symbol["start_line"]
            .as_u64()
            .or_else(|| symbol["line"].as_u64());
        let range = match (start, symbol["end_line"].as_u64()) {
            (Some(a), Some(b)) if b > a => format!("{a}–{b}"),
            (Some(a), _) => a.to_string(),
            _ => String::new(),
        };
        out.push(Entry(
            display(&symbol["name"]),
            format!("{}  {range}", display(&symbol["kind"])),
        ));
    }
    if out.len() == before && !search && data["error"].is_null() && data.is_object() {
        out.push(Note(
            if data["entries"].is_array() {
                "Empty directory"
            } else if data["symbols"].is_array() {
                "No declarations"
            } else if data["text"].is_string() || data["lines"].is_array() {
                "Empty file"
            } else {
                "No text preview"
            }
            .into(),
        ));
    }
}
fn notes(out: &mut Vec<Row>, v: &Value) {
    for k in ["error", "warning", "hint"] {
        if let Some(s) = v[k].as_str().or_else(|| v[k]["message"].as_str()) {
            out.push(Warning(s.into()));
        }
    }
    if v["truncated"] == true
        || ["next_line", "next_offset", "next_after"]
            .iter()
            .any(|k| !v[*k].is_null())
    {
        out.push(Note("More results available".into()));
    }
}
fn location(v: &Value) -> String {
    let point = &v["start"];
    point["line"]
        .as_u64()
        .map(|n| {
            format!(
                "{}:{}",
                n.saturating_add(1),
                point["character"].as_u64().unwrap_or(0).saturating_add(1)
            )
        })
        .unwrap_or_default()
}
fn edits(out: &mut Vec<Row>, path: &str, changes: &Value) {
    out.push(File(path.trim_start_matches("file://").into()));
    for e in items(changes) {
        out.push(Entry(
            format!("→ {}", display(&e["newText"])),
            location(&e["range"]),
        ));
    }
}
pub(super) fn project(tool: &crate::activity::ToolDetail, args: &Value, data: &Value) -> Sources {
    let name = tool.name.as_str();
    let mut out = vec![];
    let start = args["start_line"].as_u64().unwrap_or(1);
    if let Some(path) = args["path"].as_str() {
        out.push(File(path.into()));
    }
    for k in ["pattern", "query", "name"] {
        if !args[k].is_null() {
            out.push(Entry(
                display(&args[k]),
                args["directory"].as_str().unwrap_or_default().into(),
            ));
        }
    }
    let before = out.len();
    match name {
        "read_batch" | "project_map" => {
            for (i, item) in items(
                &data[if name == "read_batch" {
                    "results"
                } else {
                    "files"
                }],
            )
            .iter()
            .enumerate()
            {
                let p = &args["paths"][i];
                out.push(File(
                    item["path"]
                        .as_str()
                        .or_else(|| p.as_str())
                        .or_else(|| p["path"].as_str())
                        .unwrap_or_default()
                        .into(),
                ));
                let v = item.get("result").unwrap_or(item);
                file(
                    &mut out,
                    v,
                    p["start_line"].as_u64().unwrap_or(start),
                    false,
                );
                notes(&mut out, v);
                if item.get("result").is_some() {
                    notes(&mut out, item);
                }
            }
        }
        "read" | "symbols" => file(&mut out, data, start, false),
        "grep" | "glob" | "semantic_search" => {
            for path in items(&data["paths"]) {
                out.push(Entry(display(path), String::new()));
            }
            for count in items(&data["counts"]) {
                out.push(Entry(
                    display(&count["path"]),
                    format!("× {}", display(&count["count"])),
                ));
            }
            file(&mut out, data, 1, true);
            for m in items(&data["matches"]) {
                out.push(File(display(&m["path"])));
                lines(
                    &mut out,
                    m["text"].as_str().unwrap_or_default(),
                    m["line"].as_u64().unwrap_or(1),
                );
            }
        }
        "rename_symbol" => {
            let result = &data["result"];
            if let Some(entries) = result["changes"].as_object() {
                for (path, v) in entries {
                    edits(&mut out, path, v);
                }
            }
            for doc in items(&result["documentChanges"]) {
                edits(
                    &mut out,
                    &display(&doc["textDocument"]["uri"]),
                    &doc["edits"],
                );
            }
        }
        _ => {
            let v = &data["result"];
            for row in v.as_array().map_or(std::slice::from_ref(v), Vec::as_slice) {
                let pos = location(row.get("range").unwrap_or(&row["targetSelectionRange"]));
                if let Some(msg) = row["message"].as_str() {
                    let level = match row["severity"].as_u64() {
                        Some(1) => "Error",
                        Some(2) => "Warning",
                        Some(4) => "Hint",
                        _ => "Info",
                    };
                    out.push(Entry(msg.into(), format!("{level} · {pos}")));
                } else if let Some(uri) = row["uri"].as_str().or_else(|| row["targetUri"].as_str())
                {
                    out.push(Entry(uri.trim_start_matches("file://").into(), pos));
                }
            }
        }
    }
    notes(&mut out, data);
    if out.len() == before {
        out.push(Note(
            if let Some(s) = data.as_str().filter(|s| !s.is_empty()) {
                s
            } else if tool.result.is_none() {
                "No recorded output"
            } else {
                match name {
                    "grep" | "semantic_search" => "No matches",
                    "glob" => "No files",
                    "diagnostics" => "No diagnostics",
                    _ => "No results",
                }
            }
            .into(),
        ));
    }
    Sources(out)
}
#[test]
fn search_distinguishes_context() {
    let mut out = vec![];
    file(
        &mut out,
        &serde_json::json!({"lines":[{"path":"a","number":2,"matched":false,"text":"prior"},{"path":"a","number":3,"text":"hit"}]}),
        1,
        true,
    );
    assert!(matches!(
        &out[..],
        [File(_), Line(2, _, false), Line(3, _, true)]
    ));
}
