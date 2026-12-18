use std::{error::Error, path::PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{GrepMode, GrepOptions, GrepRow, OutputLimits, SearchOptions, Workspace};

use super::{Tool, decode};

pub(super) fn definitions() -> [Value; 2] {
    let strings = json!({"anyOf":[{"type":"string"},{"type":"array","items":{"type":"string"},"minItems":1}]});
    let context = json!({"type":"integer","minimum":0});
    [
        json!({"name":Tool::Glob.name(), "description":"Find files: *.rs or Cargo.toml at any depth; ./*.rs only in directory. Paths relative to directory.", "parameters":{
            "type":"object", "required":["pattern"], "additionalProperties":false,
            "properties":{"pattern":{"type":"string"}, "directory":{"type":"string"}}
        }}),
        json!({"name":Tool::Grep.name(), "description":"Ripgrep: OR patterns, include/exclude *.rs at any depth, ./*.rs only in directory, default content. Count matching lines per file. Resume at next_offset.", "parameters":{
            "type":"object", "required":["pattern"], "additionalProperties":false,
            "properties":{"pattern":strings, "literal":{"type":"boolean"}, "include":strings,"exclude":strings,
                "mode":{"type":"string","enum":["content","files","count","files_without_match"]},
                "file_type":{"type":"string"},
                "smart_case":{"type":"boolean"},"word":{"type":"boolean"},"multiline":{"type":"boolean"},"pcre2":{"type":"boolean"},
                "directory":{"type":"string"}, "case_insensitive":{"type":"boolean"},
                "context":context,"before_context":context,"after_context":context,"offset":context,
                "limit":{"type":"integer","minimum":1,"maximum":OutputLimits::default().max_items}}
        }}),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobArgs {
    pattern: String,
    #[serde(default)]
    directory: PathBuf,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Strings {
    One(String),
    Many(Vec<String>),
}

impl Strings {
    fn values(self) -> Vec<String> {
        match self {
            Self::One(s) => vec![s],
            Self::Many(v) => v,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrepArgs {
    pattern: Strings,
    include: Option<Strings>,
    exclude: Option<Strings>,
    file_type: Option<String>,
    #[serde(default)]
    mode: GrepMode,
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
    #[serde(default)]
    smart_case: bool,
    #[serde(default)]
    word: bool,
    #[serde(default)]
    multiline: bool,
    #[serde(default)]
    pcre2: bool,
    before_context: Option<usize>,
    after_context: Option<usize>,
    #[serde(default)]
    literal: bool,
    #[serde(default)]
    directory: PathBuf,
    #[serde(default)]
    case_insensitive: bool,
    #[serde(default)]
    context: usize,
}

pub(super) fn glob(workspace: &Workspace, args: Value) -> Result<Value, Box<dyn Error>> {
    let args: GlobArgs = decode(args)?;
    let result = workspace.glob(
        &args.pattern,
        SearchOptions {
            directory: args.directory,
            ..SearchOptions::default()
        },
    )?;
    tracing::debug!(
        event = "glob_completed",
        matches = result.items.len(),
        truncated = result.truncated
    );
    let paths = result
        .items
        .iter()
        .map(|path| path.to_string_lossy())
        .collect::<Vec<_>>();
    Ok(json!({"paths": paths, "truncated": result.truncated}))
}

pub(super) fn grep(workspace: &Workspace, args: Value) -> Result<Value, Box<dyn Error>> {
    let args: GrepArgs = decode(args)?;
    let mut limits = OutputLimits::default();
    if let Some(limit) = args.limit {
        if !(1..=limits.max_items).contains(&limit) {
            return Err(format!("limit must be 1..={}", limits.max_items).into());
        }
        limits.max_items = limit;
    }
    let patterns = args.pattern.values();
    let result = workspace.grep_page(
        &patterns.iter().map(String::as_str).collect::<Vec<_>>(),
        &GrepOptions {
            include: args.include.map(Strings::values).unwrap_or_default(),
            exclude: args.exclude.map(Strings::values).unwrap_or_default(),
            file_type: args.file_type,
            smart_case: args.smart_case,
            word: args.word,
            multiline: args.multiline,
            pcre2: args.pcre2,
            before_context: args.before_context,
            after_context: args.after_context,
            literal: args.literal,
            case_insensitive: args.case_insensitive,
            context: args.context,
            search: SearchOptions {
                directory: args.directory,
                limits,
            },
        },
        args.mode,
        args.offset,
    )?;
    tracing::debug!(
        event = "grep_completed",
        rows = result.rows.len(),
        truncated = result.truncated
    );
    let field = match args.mode {
        GrepMode::Content => "lines",
        GrepMode::Count => "counts",
        GrepMode::Files | GrepMode::FilesWithoutMatch => "paths",
    };
    let with_context =
        args.context > 0 || args.before_context.is_some() || args.after_context.is_some();
    let rows = result
        .rows
        .into_iter()
        .map(|row| render(row, with_context))
        .collect();
    let mut page = json!({"truncated":result.truncated});
    page[field] = Value::Array(rows);
    if let Some(next) = result.next_offset {
        page["next_offset"] = json!(next);
    }
    Ok(page)
}

fn render(row: GrepRow, with_context: bool) -> Value {
    match row {
        GrepRow::File(path) => json!(path.to_string_lossy()),
        GrepRow::Count(path, count) => json!({"path":path.to_string_lossy(),"count":count}),
        GrepRow::Line(item) => {
            let mut row = json!({"path":item.path.to_string_lossy(),"number":item.line.number});
            row["text"] = Value::String(item.line.text);
            if with_context {
                row["matched"] = json!(item.matched);
            }
            if item.line.truncated {
                row["truncated"] = json!(true);
                row["byte_offset"] = json!(item.line.byte_offset);
            }
            row
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries_filter_and_page_in_path_order() {
        let dir = tempfile::tempdir().unwrap();
        let w = Workspace::new(dir.path()).unwrap();
        for (path, text) in [
            ("a.rs", "Hit hit\r\nother\n"),
            ("b.rs", "hit"),
            ("c.rs", "hitting"),
            ("d.rs", "other"),
            ("e.rs", "hit"),
            ("a.md", "hit"),
            ("binary.rs", "\0hit"),
        ] {
            std::fs::write(dir.path().join(path), text).unwrap();
        }
        let mut q = json!({"pattern":["hit","other"],"smart_case":true,"word":true,"include":["**/*.rs","**/*.md"],"exclude":["d.*","e.*"],"file_type":"rust","mode":"count"});
        assert_eq!(
            grep(&w, q.clone()).unwrap()["counts"],
            json!([{"path":"a.rs","count":2},{"path":"b.rs","count":1}])
        );
        q["mode"] = json!("files_without_match");
        assert_eq!(grep(&w, q.clone()).unwrap()["paths"], json!(["c.rs"]));
        q["mode"] = json!("files");
        q["limit"] = json!(1);
        let first = grep(&w, q.clone()).unwrap();
        assert_eq!(
            first,
            json!({"paths":["a.rs"],"truncated":true,"next_offset":1})
        );
        q["offset"] = first["next_offset"].clone();
        assert_eq!(
            grep(&w, q).unwrap(),
            json!({"paths":["b.rs"],"truncated":false})
        );
    }

    #[test]
    fn multiline_pcre_and_asymmetric_context() {
        let dir = tempfile::tempdir().unwrap();
        let w = Workspace::new(dir.path()).unwrap();
        std::fs::write(dir.path().join("a"), "before\r\nfoo\r\nbar\r\nafter\r\n").unwrap();
        for pcre2 in [false, true] {
            let q = json!({"pattern":r"foo\r?\nbar", "multiline":true,"pcre2":pcre2,"before_context":1});
            let result = grep(&w, q).unwrap();
            let lines = result["lines"].as_array().unwrap();
            assert_eq!(lines.len(), 3);
            assert_eq!(lines[0]["matched"], false);
            assert_eq!(lines[2]["number"], 3);
            assert_eq!(lines[2]["text"], "bar");
        }
        let result = grep(&w, json!({"pattern":"(?<=f)oo", "pcre2":true})).unwrap();
        assert_eq!(
            result["lines"],
            json!([{"path":"a","number":2,"text":"foo"}])
        );
        assert!(grep(&w, json!({"pattern":"(?<=f)oo"})).is_err());
    }

    #[test]
    fn paging_never_skips_hits_when_context_fills_the_page() {
        let dir = tempfile::tempdir().unwrap();
        let w = Workspace::new(dir.path()).unwrap();
        for i in 0..20 {
            std::fs::write(dir.path().join(format!("{i:02}")), "a\nx\nb\nx\nc").unwrap();
        }
        let mut q = json!({"pattern":"x","limit":5,"context":2});
        let mut seen = vec![];
        loop {
            let page = grep(&w, q.clone()).unwrap();
            let lines = page["lines"].as_array().unwrap();
            assert!(lines.len() <= 5);
            for line in lines.iter().filter(|l| l["matched"] == true) {
                seen.push((
                    line["path"].as_str().unwrap().to_owned(),
                    line["number"].as_u64().unwrap(),
                ));
            }
            let Some(next) = page["next_offset"].as_u64() else {
                break;
            };
            assert_eq!(next as usize, seen.len());
            assert!(next > q["offset"].as_u64().unwrap_or(0) && next < 40);
            q["offset"] = json!(next);
        }
        assert_eq!(
            seen,
            (0..20)
                .flat_map(|i| [(format!("{i:02}"), 2), (format!("{i:02}"), 4)])
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn large_context_preserves_the_match_and_reports_omitted_lines() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        std::fs::write(
            dir.path().join("input"),
            format!("{}hit\n{}", "x\n".repeat(300), "y\n".repeat(25)),
        )
        .unwrap();
        let result = grep(&workspace, json!({"pattern":"hit","context":25})).unwrap();
        assert_eq!(result["lines"].as_array().unwrap().len(), 51);
        assert_eq!(result["lines"][25]["matched"], true);
        assert_eq!(result["truncated"], false);
        let result = grep(&workspace, json!({"pattern":"hit","context":usize::MAX})).unwrap();
        assert_eq!(result["truncated"], true);
        assert!(
            result["lines"]
                .as_array()
                .unwrap()
                .iter()
                .any(|l| l["matched"] == true && l["number"] == 301)
        );
    }
}
