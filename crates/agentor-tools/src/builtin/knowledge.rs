use std::{collections::BTreeMap, error::Error, io};

use crate::Workspace;
use agentor_model::ToolDefinition;
use serde::Deserialize;
use serde_json::{Value, json};

use super::Tool;

const MAX_ARTIFACT_BYTES: usize = 32 * 1024;
const ARTIFACT_PAGE_BYTES: usize = 8 * 1024;

const PAGE_SIZE: usize = 16;
const TOOL_PAGE_SIZE: usize = 64;
const SUMMARY_CHARS: usize = 120;
const SEARCH_LIMIT: usize = 6;

pub(super) fn definitions() -> [Value; 7] {
    [
        json!({"name":Tool::ToolSearch.name(),"description":"Load up to six tool schemas. Pass exact names from tool_list in names, a query to search names and descriptions, or both. Exact names come first; duplicate results are omitted. At least one must be nonempty. Load everything the task needs in one call: each load makes the provider re-read the conversation.","parameters":{
            "type":"object","additionalProperties":false,"properties":{
                "query":{"type":"string","maxLength":256},
                "names":{"type":"array","maxItems":SEARCH_LIMIT,"items":{"type":"string"}}
            }
        }}),
        json!({"name":Tool::ToolList.name(),"description":"List names and one-line summaries of the tools available in this session. Pass next_after as after to continue; use tool_search with names to load schemas.","parameters":{
            "type":"object","additionalProperties":false,"properties":{"after":{"type":"string"}}
        }}),
        json!({"name":Tool::SkillsList.name(),"description":"List model-invocable Agent Skills and Claude commands, with their IDs and descriptions. Pass next_after as after to continue. Use skill_read with a listed ID to load its instructions.","parameters":{
            "type":"object","additionalProperties":false,"properties":{"after":{"type":"string"}}
        }}),
        json!({"name":Tool::SkillRead.name(),"description":"Load instructions by a listed skill ID, or read a text resource relative to its skill directory. Does not execute commands or grant permissions.","parameters":{
            "type":"object","additionalProperties":false,"required":["id"],"properties":{
                "id":{"type":"string"},
                "path":{"type":"string","description":"Optional path relative to the skill directory"},
                "arguments":{"type":"string","description":"Optional arguments for the skill instructions, not for resources"}
            }
        }}),
        super::path_definition(
            Tool::ArtifactWrite.name(),
            "Save a named text artifact for this session, without replacing an existing artifact.",
            &["id", "text"],
        ),
        json!({"name":Tool::ArtifactRead.name(),"description":"Read a saved text artifact. Continue at next_offset (UTF-8 bytes) with the same id.","parameters":{
            "type":"object","additionalProperties":false,"required":["id"],"properties":{
                "id":{"type":"string"},"offset":{"type":"integer","minimum":0}
            }
        }}),
        json!({"name":Tool::ArtifactList.name(),"description":"List saved text artifacts. Continue with next_after as after.","parameters":{
            "type":"object","additionalProperties":false,"properties":{"after":{"type":"string"}}
        }}),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct After {
    after: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Find {
    query: Option<String>,
    names: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactRead {
    id: String,
    #[serde(default)]
    offset: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Write {
    id: String,
    text: String,
}

pub(super) fn search(
    definitions: Vec<ToolDefinition>,
    args: Value,
) -> Result<(Value, Vec<String>), Box<dyn Error>> {
    let args: Find = super::decode(args)?;
    let names = args.names.unwrap_or_default();
    let query = args.query.as_deref().unwrap_or_default();
    if names.len() > SEARCH_LIMIT
        || query.len() > 256
        || (names.is_empty() && query.trim().is_empty())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "provide a nonempty query (up to 256 bytes), one to six exact names, or both",
        )
        .into());
    }

    let mut matches = Vec::new();
    let mut unavailable = Vec::new();
    for name in names {
        if let Some(tool) = definitions.iter().find(|tool| tool.name == name) {
            if !matches.contains(&tool) {
                matches.push(tool);
            }
        } else {
            unavailable.push(name);
        }
    }
    if !query.trim().is_empty() {
        let query = query.trim().to_lowercase();
        if let Some(tool) = definitions.iter().find(|tool| tool.name == query) {
            if !matches.contains(&tool) {
                matches.push(tool);
            }
        } else {
            let mut ranked = definitions
                .iter()
                .filter_map(|tool| {
                    let name = tool.name.to_lowercase();
                    let description = tool
                        .description
                        .as_deref()
                        .unwrap_or_default()
                        .to_lowercase();
                    let score = if name.starts_with(&query) {
                        (2, 0)
                    } else {
                        let mut matches = query
                            .split_whitespace()
                            .filter(|word| name.contains(word) || description.contains(word))
                            .peekable();
                        matches.peek()?;
                        (1, matches.count())
                    };
                    Some((score, tool))
                })
                .collect::<Vec<_>>();
            ranked.sort_unstable_by(|(a, left), (b, right)| {
                b.cmp(a).then_with(|| left.name.cmp(&right.name))
            });
            for (_, tool) in ranked {
                if !matches.contains(&tool) {
                    matches.push(tool);
                }
            }
        }
    }
    let truncated = matches.len() > SEARCH_LIMIT;
    let matches = &matches[..matches.len().min(SEARCH_LIMIT)];
    let selected: Vec<_> = matches.iter().map(|tool| tool.name.clone()).collect();
    Ok((
        json!({"loaded":selected,"truncated":truncated,"unavailable":unavailable}),
        selected,
    ))
}

pub(super) fn list(mut definitions: Vec<ToolDefinition>, args: Value) -> io::Result<Value> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct List {
        after: Option<String>,
    }
    let args: List = super::decode(args)?;
    definitions.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    let first = args.after.map_or(0, |after| {
        definitions.partition_point(|tool| tool.name <= after)
    });
    let end = (first + TOOL_PAGE_SIZE).min(definitions.len());
    let next = (end < definitions.len()).then(|| definitions[end - 1].name.as_str());
    let tools: Vec<_> = definitions[first..end]
        .iter()
        .map(|tool| {
            let description = tool.description.as_deref().unwrap_or_default();
            json!({"name":tool.name,"description":summary(description)})
        })
        .collect();
    Ok(json!({"tools":tools,"next_after":next,"total":definitions.len()}))
}

/// The first sentence, enough to choose a tool. The schema has the rest.
fn summary(description: &str) -> String {
    let sentence = description
        .split_once(". ")
        .map_or(description, |(sentence, _)| sentence)
        .trim_end_matches('.');
    match sentence.char_indices().nth(SUMMARY_CHARS) {
        Some((end, _)) => format!("{}…", &sentence[..end]),
        None => sentence.to_owned(),
    }
}

pub(super) fn skills(
    workspace: &Workspace,
    name: &str,
    args: Value,
) -> Result<Value, Box<dyn Error>> {
    let catalog = crate::skills::Catalog::discover(workspace.root(), workspace.root(), None);
    if name == Tool::SkillRead.name() {
        catalog.read(args)
    } else {
        catalog.list(args)
    }
}

#[derive(Default)]
pub(super) struct Artifacts(BTreeMap<String, String>);

impl Artifacts {
    pub(super) fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(id, text)| (id.as_str(), text.as_str()))
    }

    pub(super) fn invoke(&mut self, name: &str, args: Value) -> Result<Value, Box<dyn Error>> {
        match name {
            "artifact_list" => {
                let args: After = super::decode(args)?;
                let mut keys = self
                    .0
                    .keys()
                    .filter(|id| args.after.as_ref().is_none_or(|after| *id > after));
                let page = keys.by_ref().take(PAGE_SIZE).collect::<Vec<_>>();
                let mut output = json!({"artifacts":page});
                if keys.next().is_some() {
                    output["next_after"] = json!(page.last());
                }
                Ok(output)
            }
            "artifact_read" => {
                let args: ArtifactRead = super::decode(args)?;
                let text = self.0.get(&args.id).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "unknown session artifact")
                })?;
                if !text.is_char_boundary(args.offset) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid artifact UTF-8 byte offset",
                    )
                    .into());
                }
                let end =
                    text.floor_char_boundary((args.offset + ARTIFACT_PAGE_BYTES).min(text.len()));
                let mut output = json!({"id":args.id,"text":&text[args.offset..end]});
                if end < text.len() {
                    output["next_offset"] = json!(end);
                }
                Ok(output)
            }
            _ => {
                let args: Write = super::decode(args)?;
                validate_id(&args.id)?;
                if args.text.len() > MAX_ARTIFACT_BYTES || self.0.len() >= 32 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "artifacts are limited to 32 KiB each and 32 per session",
                    )
                    .into());
                }
                if self.0.contains_key(&args.id) {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "artifact ID already exists",
                    )
                    .into());
                }
                let id = args.id;
                self.0.insert(id.clone(), args.text);
                Ok(json!({"id":id,"status":"saved"}))
            }
        }
    }
}

fn validate_id(id: &str) -> io::Result<()> {
    if id.is_empty()
        || id.len() > 80
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an ID of 1–80 letters, digits, underscores or hyphens",
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_pages_preserve_utf8_and_list_order() {
        let mut artifacts = Artifacts::default();
        let body = format!("x{}", "😀".repeat(5000));
        artifacts
            .invoke("artifact_write", json!({"id":"large","text":body}))
            .unwrap();
        for id in (0..20).rev() {
            artifacts
                .invoke(
                    "artifact_write",
                    json!({"id":format!("a{id:02}"),"text":"small"}),
                )
                .unwrap();
        }
        let first = artifacts.invoke("artifact_list", json!({})).unwrap();
        let second = artifacts
            .invoke("artifact_list", json!({"after":first["next_after"]}))
            .unwrap();
        let ids: Vec<_> = first["artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .chain(second["artifacts"].as_array().unwrap())
            .collect();
        assert_eq!(ids.len(), 21);
        assert_eq!(ids[0], "a00");
        assert_eq!(ids[20], "large");
        assert!(second["next_after"].is_null());
        assert!(
            artifacts
                .invoke("artifact_read", json!({"id":"large","offset":2}))
                .is_err()
        );
        let mut offset = 0;
        let mut restored = String::new();
        loop {
            let page = artifacts
                .invoke("artifact_read", json!({"id":"large","offset":offset}))
                .unwrap();
            let text = page["text"].as_str().unwrap();
            assert!(text.len() <= ARTIFACT_PAGE_BYTES);
            restored.push_str(text);
            let Some(next) = page["next_offset"].as_u64() else {
                break;
            };
            assert_eq!(next, restored.len() as u64);
            offset = next;
        }
        assert_eq!(restored, body);
    }

    fn catalog() -> Vec<ToolDefinition> {
        ["alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta"]
            .into_iter()
            .map(|name| ToolDefinition {
                name: name.into(),
                description: Some("example".into()),
                parameters: Default::default(),
            })
            .collect()
    }

    #[test]
    fn list_gives_one_sentence_and_search_only_names() {
        let mut definitions = catalog();
        definitions[0].description = Some("Load a file. Continue at next_offset.".into());
        definitions[1].description = Some("я".repeat(SUMMARY_CHARS + 1));
        let page = list(definitions.clone(), json!({})).unwrap();
        assert_eq!(page["tools"][0]["description"], "Load a file");
        let long = page["tools"][1]["description"].as_str().unwrap();
        assert_eq!(long, format!("{}…", "я".repeat(SUMMARY_CHARS)));
        let (found, _) = search(definitions, json!({"names":["alpha","missing"]})).unwrap();
        assert_eq!(
            found,
            json!({"loaded":["alpha"],"truncated":false,"unavailable":["missing"]})
        );
    }

    #[test]
    fn search_accepts_names_with_placeholder_or_real_query() {
        for query in [" ", "x", "\u{200c}"] {
            let (result, selected) =
                search(catalog(), json!({"names":["alpha", "beta"], "query":query})).unwrap();
            assert_eq!(&selected[..2], ["alpha", "beta"]);
            assert_eq!(result["unavailable"], json!([]));
        }

        let (result, selected) = search(
            catalog(),
            json!({"names":["beta", "missing", "beta"], "query":"example"}),
        )
        .unwrap();
        assert_eq!(
            selected,
            ["beta", "alpha", "delta", "epsilon", "eta", "gamma"]
        );
        assert_eq!(result["unavailable"], json!(["missing"]));
        assert_eq!(result["truncated"], true);
    }

    #[test]
    fn search_requires_valid_bounded_input_and_preserves_exact_search() {
        for args in [
            json!({}),
            json!({"names":[], "query":" "}),
            json!({"names":["a","b","c","d","e","f","g"], "query":"alpha"}),
            json!({"names":["alpha"], "query":"a".repeat(257)}),
        ] {
            assert!(search(catalog(), args).is_err());
        }
        let (_, selected) = search(catalog(), json!({"names":[], "query":"alpha"})).unwrap();
        assert_eq!(selected, ["alpha"]);
        let (_, selected) = search(catalog(), json!({"names":["beta"], "query":"alpha"})).unwrap();
        assert_eq!(selected, ["beta", "alpha"]);
    }
}
