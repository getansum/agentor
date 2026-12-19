use std::{collections::BTreeMap, error::Error, io};

use crate::Workspace;
use agentor_model::ToolDefinition;
use serde::Deserialize;
use serde_json::{Value, json};

use super::Tool;

const MAX_ARTIFACT_BYTES: usize = 32 * 1024;

const PAGE_SIZE: usize = 16;
const SEARCH_LIMIT: usize = 6;

pub(super) fn definitions() -> [Value; 7] {
    [
        json!({"name":Tool::ToolSearch.name(),"description":"Load up to six tool schemas. Pass exact names from tool_list in names, or search by name or description with query. Use exactly one of names and query.","parameters":{
            "type":"object","additionalProperties":false,"properties":{
                "query":{"type":"string","minLength":1,"maxLength":256},
                "names":{"type":"array","minItems":1,"maxItems":SEARCH_LIMIT,"items":{"type":"string"}}
            }
        }}),
        json!({"name":Tool::ToolList.name(),"description":"List tools available in this session without loading schemas. Pass next_after as after to continue; use tool_search with names to load schemas.","parameters":{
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
        super::path_definition(
            Tool::ArtifactRead.name(),
            "Read a saved text artifact of this session.",
            &["id"],
        ),
        super::path_definition(
            Tool::ArtifactList.name(),
            "List text artifacts saved in this session.",
            &[],
        ),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Find {
    query: Option<String>,
    names: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Id {
    id: String,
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
    let (matches, unavailable) = match (args.query, args.names) {
        (None, Some(names)) if (1..=SEARCH_LIMIT).contains(&names.len()) => {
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
            (matches, unavailable)
        }
        (Some(query), None) if !query.trim().is_empty() && query.len() <= 256 => {
            let query = query.trim().to_lowercase();
            if let Some(tool) = definitions.iter().find(|tool| tool.name == query) {
                return Ok((
                    json!({"tools":summaries(std::iter::once(tool)),"truncated":false,"unavailable":[]}),
                    vec![tool.name.clone()],
                ));
            }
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
            (
                ranked.into_iter().map(|(_, tool)| tool).collect(),
                Vec::new(),
            )
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "provide either a nonempty query (up to 256 bytes) or one to six exact names",
            )
            .into());
        }
    };
    let truncated = matches.len() > SEARCH_LIMIT;
    let matches = &matches[..matches.len().min(SEARCH_LIMIT)];
    let selected = matches.iter().map(|tool| tool.name.clone()).collect();
    Ok((
        json!({"tools":summaries(matches.iter().copied()),"truncated":truncated,"unavailable":unavailable}),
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
    let end = (first + PAGE_SIZE).min(definitions.len());
    let next = (end < definitions.len()).then(|| definitions[end - 1].name.as_str());
    Ok(
        json!({"tools":summaries(definitions[first..end].iter()),"next_after":next,"total":definitions.len()}),
    )
}

fn summaries<'a>(tools: impl Iterator<Item = &'a ToolDefinition>) -> Vec<Value> {
    tools
        .map(|tool| json!({"name":tool.name,"description":tool.description}))
        .collect()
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
                let _: Empty = super::decode(args)?;
                Ok(json!({"artifacts":self.0.keys().collect::<Vec<_>>()}))
            }
            "artifact_read" => {
                let args: Id = super::decode(args)?;
                let text = self.0.get(&args.id).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "unknown session artifact")
                })?;
                Ok(json!({"id":args.id,"text":text}))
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
