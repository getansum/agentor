use std::{error::Error, path::PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{GrepMode, GrepOptions, GrepRow, OutputLimits, SearchOptions, Workspace};

use super::{Tool, decode};

const GREP_ROWS: usize = 100;
const MAX_GREP_ROWS: usize = 200;
const GREP_BYTES: usize = 16 * 1024;
const GREP_LINE_BYTES: usize = 500;

pub(super) fn definitions() -> [Value; 2] {
    // A pattern is advertised only as a string: offered an array too, some models and
    // providers turn a regex that starts with `[` into a JSON array and lose its brackets.
    let strings = json!({"anyOf":[{"type":"string"},{"type":"array","items":{"type":"string"},"minItems":1}]});
    let context = json!({"type":"integer","minimum":0});
    [
        json!({"name":Tool::Glob.name(), "description":"Find files: *.rs or Cargo.toml at any depth; ./*.rs only in directory. Scope with path (directory is an alias), also outside the workspace: absolute or ~/.", "parameters":{
            "type":"object", "required":["pattern"], "additionalProperties":false,
            "properties":{"pattern":{"type":"string"}, "path":{"type":"string"}, "directory":{"type":"string"}}
        }}),
        json!({"name":Tool::Grep.name(), "description":format!("Ripgrep regex, alternatives joined with |; path (alias directory) may name a file or directory, also outside the workspace: absolute or ~/, with * for an unknown part of a name if one path matches (~/.cargo/registry/src/*/serde-1.*/src). Include/exclude *.rs at any depth, ./*.rs only in directory or file's parent. Default content. Count matching lines per file; resume at next_offset. A line over {GREP_LINE_BYTES} bytes is cut around its match; read the rest with start_line and start_byte."), "parameters":{
            "type":"object", "required":["pattern"], "additionalProperties":false,
            "properties":{"pattern":{"type":"string"}, "literal":{"type":"boolean"}, "include":strings,"exclude":strings,
                "mode":{"type":"string","enum":["content","files","count","files_without_match"]},
                "file_type":{"type":"string"},
                "smart_case":{"type":"boolean"},"word":{"type":"boolean"},"multiline":{"type":"boolean"},"pcre2":{"type":"boolean"},
                "path":{"type":"string"}, "directory":{"type":"string"}, "case_insensitive":{"type":"boolean"},
                "context":context,"before_context":context,"after_context":context,"offset":context,
                "limit":{"type":"integer","minimum":1,"maximum":MAX_GREP_ROWS,"description":format!("Default {GREP_ROWS}.")}}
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
    /// A list of alternatives is accepted although the schema offers only a string.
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

fn normalize_scope(mut args: Value) -> std::io::Result<Value> {
    if let Some(fields) = args.as_object_mut()
        && let Some(path) = fields.remove("path")
        && fields.entry("directory").or_insert_with(|| path.clone()) != &path
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path and directory conflict; supply only path",
        ));
    }
    Ok(args)
}

pub(super) fn glob(workspace: &Workspace, args: Value) -> Result<Value, Box<dyn Error>> {
    let args: GlobArgs = decode(normalize_scope(args)?)?;
    let result = workspace.glob(
        &args.pattern,
        SearchOptions {
            directory: args.directory,
            ..SearchOptions::default()
        },
    )?;
    agentor_diagnostics::debug!(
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
    let mut args: GrepArgs = decode(normalize_scope(args)?)?;
    let empty_file_type = args.file_type.as_deref() == Some("");
    if empty_file_type {
        args.file_type = None;
    }
    let filtered_file = (args.include.is_some() || args.exclude.is_some())
        && workspace.resolve(&args.directory)?.is_file();
    let max_items = args.limit.unwrap_or(GREP_ROWS);
    if !(1..=MAX_GREP_ROWS).contains(&max_items) {
        return Err(format!("limit must be 1..={MAX_GREP_ROWS}").into());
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
            max_line_bytes: Some(GREP_LINE_BYTES),
            search: SearchOptions {
                directory: args.directory,
                limits: OutputLimits {
                    max_items,
                    max_bytes: GREP_BYTES,
                },
            },
        },
        args.mode,
        args.offset,
    )?;
    agentor_diagnostics::debug!(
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
    let mut adjustments = Vec::new();
    if empty_file_type {
        adjustments.push("Ignored empty file type.");
    }
    if filtered_file {
        adjustments.push("Searched only the selected file; filters are relative to its parent.");
    }
    if !adjustments.is_empty() {
        page["argument_adjustments"] = json!(adjustments);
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
    fn grep_advertises_its_pattern_only_as_a_string() {
        let [_, grep] = definitions();
        assert_eq!(
            grep["parameters"]["properties"]["pattern"],
            json!({"type":"string"})
        );
    }

    #[test]
    fn search_path_alias_respects_scope_and_rejects_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/file"), "needle").unwrap();
        std::fs::write(dir.path().join("other"), "needle").unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        for (search, pattern) in [
            (
                grep as fn(&Workspace, Value) -> Result<Value, Box<dyn Error>>,
                "needle",
            ),
            (glob, "*"),
        ] {
            let mut q = json!({"pattern":pattern,"path":"src"});
            let scoped = search(&workspace, q.clone()).unwrap();
            assert_eq!(
                scoped[if pattern == "*" { "paths" } else { "lines" }]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            q["directory"] = json!("src");
            assert_eq!(search(&workspace, q.clone()).unwrap(), scoped);
            q["directory"] = json!(".");
            assert!(
                search(&workspace, q)
                    .unwrap_err()
                    .to_string()
                    .contains("conflict")
            );
        }
    }

    #[test]
    fn empty_file_type_is_unfiltered_but_unknown_type_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "hit").unwrap();
        std::fs::write(dir.path().join("b.txt"), "hit").unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let page = grep(&workspace, json!({"pattern":"hit", "file_type":""})).unwrap();
        assert_eq!(page["lines"].as_array().unwrap().len(), 2);
        assert!(page["argument_adjustments"].is_array());
        assert!(
            grep(
                &workspace,
                json!({"pattern":"hit", "file_type":"not-a-type"})
            )
            .is_err()
        );
    }

    #[test]
    fn file_scope_filters_and_pages_without_searching_siblings() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/target.rs"), "hit one\nhit two\n").unwrap();
        std::fs::write(dir.path().join("src/other.rs"), "hit sibling\n").unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let mut query = json!({
            "pattern":"hit", "directory":"src/target.rs", "include":"./*.rs",
            "file_type":"rust", "limit":1
        });
        // Search results carry native paths, even when the query uses `/`.
        let path = PathBuf::from("src").join("target.rs");
        let first = grep(&workspace, query.clone()).unwrap();
        assert_eq!(
            first["lines"],
            json!([{"path":path,"number":1,"text":"hit one"}])
        );
        assert_eq!(first["next_offset"], 1);
        assert!(first["argument_adjustments"].is_array());
        query["offset"] = first["next_offset"].clone();
        let second = grep(&workspace, query.clone()).unwrap();
        assert_eq!(
            second["lines"],
            json!([{"path":path,"number":2,"text":"hit two"}])
        );
        assert_eq!(second["truncated"], false);
        let plain = json!({"pattern":"hit", "path":"src/target.rs"});
        let plain = grep(&workspace, plain).unwrap();
        assert!(plain.get("argument_adjustments").is_none());
        query["exclude"] = json!("*.rs");
        assert_eq!(grep(&workspace, query.clone()).unwrap()["lines"], json!([]));
        query["exclude"] = json!("*.md");
        query["file_type"] = json!("markdown");
        assert_eq!(grep(&workspace, query.clone()).unwrap()["lines"], json!([]));
        query["file_type"] = json!("rust");
        query["include"] = json!("./*.md");
        assert_eq!(grep(&workspace, query).unwrap()["lines"], json!([]));
    }

    #[test]
    fn long_lines_are_cut_around_the_match_and_continue_with_read() {
        let dir = tempfile::tempdir().unwrap();
        let line = format!("{}needle{}", "é".repeat(3_000), "z".repeat(5_000));
        std::fs::write(
            dir.path().join("min.js"),
            format!("{}\n{line}\nneedle\n", "c".repeat(900)),
        )
        .unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let page = grep(&workspace, json!({"pattern":"needle","before_context":1})).unwrap();
        let rows = page["lines"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["text"], "c".repeat(GREP_LINE_BYTES));
        assert_eq!(rows[0]["truncated"], true);
        let text = rows[1]["text"].as_str().unwrap();
        assert!(text.len() <= GREP_LINE_BYTES);
        assert!(text.starts_with('é') && text.contains("needlez"));
        let offset = rows[1]["byte_offset"].as_u64().unwrap() as usize;
        assert!(line[offset..].starts_with(text));
        assert_eq!(rows[2]["text"], "needle");
        assert!(rows[2].get("truncated").is_none());
        assert!(page.get("next_offset").is_none());
    }

    #[test]
    fn default_page_is_bounded_by_rows_and_bytes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("short"), "hit\n".repeat(150)).unwrap();
        std::fs::write(
            dir.path().join("wide"),
            format!("hit{}\n", "w".repeat(400)).repeat(150),
        )
        .unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let count = |query: Value| {
            let page = grep(&workspace, query).unwrap();
            let rows = page["lines"].as_array().unwrap().len();
            assert_eq!(page["next_offset"], rows);
            rows
        };
        assert_eq!(count(json!({"pattern":"hit","path":"short"})), GREP_ROWS);
        assert_eq!(
            count(json!({"pattern":"hit","path":"short","limit":120})),
            120
        );
        let wide = count(json!({"pattern":"hit","path":"wide"}));
        assert_eq!(wide, GREP_BYTES / ("wide".len() + 403));
        assert!(grep(&workspace, json!({"pattern":"hit","limit":201})).is_err());
    }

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
