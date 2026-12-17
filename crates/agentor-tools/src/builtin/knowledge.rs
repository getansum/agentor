use std::{
    collections::BTreeMap,
    error::Error,
    fs::File,
    io::{self, BufRead, BufReader, Read},
    path::Path,
};

use crate::{DirectoryEntryKind, OutputLimits, ReadOptions, Workspace};
use agentor_model::ToolDefinition;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Tool;

const SKILLS: &str = ".agentor/skills";
const MAX_SKILL_HEADER_BYTES: u64 = 4 * 1024;
const MAX_SKILL_NAME_BYTES: usize = 80;
const MAX_SKILL_DESCRIPTION_BYTES: usize = 512;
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
        json!({"name":Tool::SkillsList.name(),"description":"Discover project skills by ID and available names and descriptions. Pass next_after as after to continue. Use skill_read with a listed ID to load its instructions.","parameters":{
            "type":"object","additionalProperties":false,"properties":{"after":{"type":"string"}}
        }}),
        super::path_definition(
            Tool::SkillRead.name(),
            "Read the SKILL.md of a project skill by directory ID from skills_list, without executing it.",
            &["id"],
        ),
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
struct SkillsList {
    after: Option<String>,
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
    if name == "skill_read" {
        let args: Id = super::decode(args)?;
        validate_id(&args.id)?;
        let path = Path::new(SKILLS).join(&args.id).join("SKILL.md");
        let result = workspace.read(
            path,
            ReadOptions {
                limits: OutputLimits {
                    max_items: 2000,
                    max_bytes: 48 * 1024,
                },
                ..ReadOptions::default()
            },
        )?;
        if result.next_line.is_some() || result.lines.iter().any(|line| line.truncated) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "skill instructions exceed the tool output budget",
            )
            .into());
        }
        let text = result
            .lines
            .into_iter()
            .map(|line| line.text)
            .collect::<Vec<_>>()
            .join("\n");
        return Ok(json!({"id":args.id,"text":text}));
    }
    let args: SkillsList = super::decode(args)?;
    let page = match workspace.read_directory(Path::new(SKILLS), args.after.as_deref()) {
        Ok(Some(page)) => page,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(json!({"skills":[],"metadata":[],"next_after":null}));
        }
        Ok(None) => {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "skill root is not a directory",
            )
            .into());
        }
        Err(error) => return Err(error.into()),
    };
    let mut candidates = page.entries.into_iter().filter_map(|(id, kind)| {
        if kind != DirectoryEntryKind::Directory || validate_id(&id).is_err() {
            return None;
        }
        let path = Path::new(SKILLS).join(&id).join("SKILL.md");
        workspace.resolve_file(&path).ok().map(|path| (id, path))
    });
    let mut ids = Vec::new();
    let mut metadata = Vec::new();
    for (id, path) in candidates.by_ref().take(PAGE_SIZE) {
        if let Some(summary) = skill_metadata(&id, &path) {
            metadata.push(summary);
        }
        ids.push(id);
    }
    let next_after = if candidates.next().is_some() {
        ids.last().cloned()
    } else {
        page.next_after
    };
    Ok(json!({"skills":ids,"metadata":metadata,"next_after":next_after}))
}

#[derive(Serialize)]
struct SkillMetadata {
    id: String,
    name: String,
    description: String,
}

/// Inspect only the opening front matter of an already resolved regular file.
/// Missing or unusable metadata does not make a skill unavailable by ID.
fn skill_metadata(id: &str, path: &Path) -> Option<SkillMetadata> {
    let file = File::open(path).ok()?.take(MAX_SKILL_HEADER_BYTES + 1);
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let mut bytes = reader.read_line(&mut line).ok()? as u64;
    let opening = line.lines().next()?;
    if opening.strip_prefix('\u{feff}').unwrap_or(opening) != "---" {
        return None;
    }

    let (mut name, mut description) = (None, None);
    loop {
        line.clear();
        let read = reader.read_line(&mut line).ok()? as u64;
        bytes += read;
        if read == 0 || bytes > MAX_SKILL_HEADER_BYTES || line.contains('\0') {
            return None;
        }
        let line = line.lines().next()?;
        if line == "---" {
            return Some(SkillMetadata {
                id: id.to_owned(),
                name: name?,
                description: description?,
            });
        }
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line.split_once(':')?;
        let (field, limit) = match key {
            "name" => (&mut name, MAX_SKILL_NAME_BYTES),
            "description" => (&mut description, MAX_SKILL_DESCRIPTION_BYTES),
            _ if !key.is_empty()
                && key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')) =>
            {
                continue;
            }
            _ => return None,
        };
        if field.is_some() {
            return None;
        }
        *field = Some(skill_metadata_value(value, limit)?);
    }
}

fn skill_metadata_value(value: &str, limit: usize) -> Option<String> {
    let value = value.trim_matches(' ');
    let value = match value.chars().next()? {
        '"' => serde_json::from_str::<String>(value).ok()?,
        '\'' | '|' | '>' | '[' | '{' | '&' | '*' | '!' | '#' => return None,
        _ => value.to_owned(),
    };
    if value
        .chars()
        .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
    {
        return None;
    }
    let value = value.trim();
    (!value.is_empty() && value.len() <= limit).then(|| value.to_owned())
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
