use std::{borrow::Cow, path::Path};

use agentor_config::{Config, ModelConfig, PromptOverride, PromptSection};
use agentor_model::ToolDefinition;
use serde::Serialize;

mod scoped;
mod workspace;

pub(crate) use scoped::attach_scoped;
pub(crate) use workspace::WorkspaceInstructions;

const CODING: &[(PromptSection, &str, &str)] = &[
    (
        PromptSection::Identity,
        "identity",
        include_str!("../prompts/system/identity.md"),
    ),
    (
        PromptSection::Codebase,
        "codebase",
        include_str!("../prompts/system/codebase.md"),
    ),
    (
        PromptSection::Validation,
        "validation",
        include_str!("../prompts/system/validation.md"),
    ),
    (
        PromptSection::DestructiveActions,
        "destructive_actions",
        include_str!("../prompts/system/destructive_actions.md"),
    ),
    (
        PromptSection::Autonomy,
        "autonomy",
        include_str!("../prompts/system/autonomy.md"),
    ),
];
const INTERACTION: &[(PromptSection, &str, &str)] = &[
    (
        PromptSection::Clarification,
        "clarification",
        include_str!("../prompts/system/clarification.md"),
    ),
    (
        PromptSection::Communication,
        "communication",
        include_str!("../prompts/system/communication.md"),
    ),
    (
        PromptSection::FinalAnswer,
        "final_answer",
        include_str!("../prompts/system/final_answer.md"),
    ),
];

/// Provenance and redistribution notices for the embedded prompt excerpts.
/// Exposed separately from the text sent to providers.
pub const PROMPT_LICENSES: &str = concat!(
    include_str!("../prompts/sources.toml"),
    "\n\nOpenCode — MIT\n\n",
    include_str!("../prompts/OpenCode-LICENSE.txt"),
    "\n\nCodex — Apache-2.0\n\n",
    include_str!("../prompts/Codex-NOTICE.txt"),
    "\n\n",
    include_str!("../prompts/Codex-LICENSE.txt"),
);

/// Origin of a block in the initial system message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptSource {
    Runtime,
    BuiltIn,
    Override,
    /// `prompts.files` in configuration order, followed by the selected model's instructions.
    ConfiguredAddition,
    AgentProfile,
    User,
    Project,
}

/// Content-free description of one system message block.
#[derive(Debug, Serialize)]
pub struct PromptSectionInfo {
    pub source: PromptSource,
    /// A section key, addition number (starting at 1), profile name, or workspace-relative path.
    pub name: String,
    /// UTF-8 bytes of the block text, excluding separators and project path headings.
    pub bytes: usize,
}

/// The configured system message at startup. JSON serialization omits instruction text.
/// Live additions such as the active goal and tool schemas are outside this report.
#[derive(Serialize)]
pub struct PromptInspection {
    sections: Vec<PromptSectionInfo>,
    #[serde(skip)]
    system_text: String,
}

impl PromptInspection {
    pub fn sections(&self) -> &[PromptSectionInfo] {
        &self.sections
    }

    /// Returns the rendered local instructions; these may include private project text.
    pub fn system_text(&self) -> &str {
        &self.system_text
    }
}

struct Block<'a> {
    source: PromptSource,
    name: Cow<'a, str>,
    scope: Option<&'a Path>,
    text: &'a str,
}

fn base(override_text: Option<&PromptOverride>) -> Vec<Block<'_>> {
    let (coding, interaction, parts) = match override_text {
        Some(PromptOverride::System(text)) => {
            return vec![Block {
                source: PromptSource::Override,
                name: "system".into(),
                scope: None,
                text,
            }];
        }
        Some(PromptOverride::Coding(text)) => (Some(text), None, None),
        Some(PromptOverride::Sections {
            coding,
            interaction,
        }) => (coding.as_ref(), Some(interaction), None),
        Some(PromptOverride::Custom {
            coding,
            interaction,
            parts,
        }) => (coding.as_ref(), interaction.as_ref(), Some(parts)),
        None => (None, None, None),
    };
    let mut blocks = Vec::new();
    for (name, group, replacement) in [
        ("coding", CODING, coding),
        ("interaction", INTERACTION, interaction),
    ] {
        if let Some(text) = replacement {
            blocks.push(Block {
                source: PromptSource::Override,
                name: name.into(),
                scope: None,
                text,
            });
            continue;
        }
        for (section, name, builtin) in group {
            let (source, text) = parts.and_then(|parts| parts.get(section)).map_or_else(
                || (PromptSource::BuiltIn, builtin.trim_ascii_end()),
                |text| (PromptSource::Override, text.as_str()),
            );
            blocks.push(Block {
                source,
                name: (*name).into(),
                scope: None,
                text,
            });
        }
    }
    blocks
}

pub(crate) fn build(
    config: &Config,
    model: &ModelConfig,
    profile: Option<&str>,
    project: &WorkspaceInstructions,
    root: &Path,
) -> (String, usize) {
    let context = command_workspace_context(root);
    let mut blocks = assemble(
        config,
        model,
        profile.map(|text| ("profile", text)),
        project.entries(),
    );
    blocks.insert(0, workspace_context_block(&context));
    render_with_boundary(&blocks)
}

fn command_workspace_context(root: &Path) -> String {
    // Debug-quote the path so unusual directory names cannot add instruction lines.
    format!("Session workspace: {root:?}")
}

fn workspace_context_block(context: &str) -> Block<'_> {
    Block {
        source: PromptSource::Runtime,
        name: "workspace".into(),
        scope: None,
        text: context,
    }
}

/// Workflow steps have no session, delegation, editing or memory tools. Keep
/// explicit overrides and profile instructions, omit inapplicable defaults.
pub(crate) fn workflow(config: &Config, model: &ModelConfig, profile: &str) -> String {
    let mut blocks = assemble(config, model, Some(("profile", profile)), &[]);
    blocks.retain(|block| {
        !matches!(block.source, PromptSource::BuiltIn)
            || !matches!(block.name.as_ref(), "codebase" | "autonomy")
    });
    render(&blocks)
}

pub(crate) fn inspect(
    config: &Config,
    model: &ModelConfig,
    profile: Option<(&str, &str)>,
    project: &WorkspaceInstructions,
    root: &Path,
) -> PromptInspection {
    let context = command_workspace_context(root);
    let mut blocks = assemble(config, model, profile, project.entries());
    blocks.insert(0, workspace_context_block(&context));
    PromptInspection {
        system_text: render(&blocks),
        sections: blocks
            .into_iter()
            .map(|block| PromptSectionInfo {
                source: block.source,
                name: block.name.into_owned(),
                bytes: block.text.len(),
            })
            .collect(),
    }
}

fn assemble<'a>(
    config: &'a Config,
    model: &ModelConfig,
    profile: Option<(&'a str, &'a str)>,
    project: &'a [workspace::Entry],
) -> Vec<Block<'a>> {
    let mut blocks = base(config.prompt_override());
    blocks.extend(
        config
            .prompt_additions(model)
            .enumerate()
            .map(|(index, text)| Block {
                source: PromptSource::ConfiguredAddition,
                name: (index + 1).to_string().into(),
                scope: None,
                text,
            }),
    );
    if let Some((name, text)) = profile {
        blocks.push(Block {
            source: PromptSource::AgentProfile,
            name: name.into(),
            scope: None,
            text,
        });
    }
    blocks.extend(project.iter().map(instruction_block));
    blocks
}

fn instruction_block(entry: &workspace::Entry) -> Block<'_> {
    Block {
        source: if entry.scope.is_some() {
            PromptSource::Project
        } else {
            PromptSource::User
        },
        name: entry.name.to_string_lossy(),
        text: &entry.text,
        scope: entry.scope.as_deref().filter(|_| entry.claude),
    }
}

fn render(blocks: &[Block<'_>]) -> String {
    render_with_boundary(blocks).0
}

fn render_with_boundary(blocks: &[Block<'_>]) -> (String, usize) {
    let mut system = String::new();
    let mut project_start = None;
    for (index, block) in blocks.iter().enumerate() {
        if block.source == PromptSource::Project {
            project_start.get_or_insert(system.len());
        }
        if index != 0 {
            system.push_str("\n\n");
        }
        if block.source == PromptSource::Project {
            system.push_str("Project instructions from ");
            system.push_str(&block.name);
            if let Some(scope) = block.scope {
                system.push_str(" (apply only within ");
                if scope.as_os_str().is_empty() {
                    system.push_str("the project root");
                } else {
                    system.push_str(&scope.to_string_lossy());
                }
                system.push_str(" and its descendants)");
            }
            system.push_str(":\n");
        } else if block.source == PromptSource::User {
            system.push_str("User instructions from ");
            system.push_str(&block.name);
            system.push_str(":\n");
        }
        system.push_str(block.text);
    }
    let start = project_start.unwrap_or(system.len());
    (system, start)
}

/// Guide discovery through the advertised `tool_search` schema. Only reference tools
/// in its installed deferred catalog; the same text never enters search rankings.
pub(crate) fn guide_tool_discovery(core: &mut [ToolDefinition], deferred: &[ToolDefinition]) {
    let Some(description) = core
        .iter_mut()
        .find(|tool| tool.name == "tool_search")
        .and_then(|tool| tool.description.as_mut())
    else {
        return;
    };
    for (name, guidance) in [
        ("exec", "For shell-free argv, load exec."),
        (
            "mcp_call",
            "For external tools, discover mcp_servers, then query 'server-id tool keywords' to load matching schemas and mcp_call. Use mcp_result to page through retained outputs.",
        ),
        (
            "github_search_repos",
            "For public GitHub repositories, load github_search_repos.",
        ),
        (
            "web_search",
            "For sources on the public web, load web_search.",
        ),
        (
            "semantic_search",
            "For related code when keywords are unknown, load semantic_search.",
        ),
        (
            "definitions",
            "For language-server navigation, load definitions.",
        ),
        (
            "apply_patch",
            "For a coordinated patch across files, load apply_patch.",
        ),
        (
            "agent_start",
            "For independent research or parallel implementation, load agent_start. Use read-only workers by default for research; for implementation in a trusted writable workspace, create a board item and select its paths. Outside Git, workers receive only copies of the selected files; check integration in the coordinator workspace. Review the result, publish it, check integration and accept it; return unpublished work for revision when needed.",
        ),
    ] {
        if deferred.iter().any(|tool| tool.name == name) {
            description.push(' ');
            description.push_str(guidance);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_validation_preserves_other_rules_and_respects_group_override() {
        let custom = PromptOverride::Custom {
            coding: None,
            interaction: Some("Answer briefly".into()),
            parts: [(PromptSection::Validation, "Run project checks".to_owned())].into(),
        };
        let blocks = base(Some(&custom));
        let system = render(&blocks);
        assert!(system.contains("# Working in codebases"));
        assert!(system.contains("Run project checks\n\n# Destructive actions"));
        assert!(!system.contains("## Validating your work"));
        assert!(!system.contains("# Communication"));
        assert!(system.ends_with("Answer briefly"));
    }

    #[test]
    fn replaces_only_the_requested_section() {
        let defaults = render(&base(None));
        let (coding, interaction) = defaults.split_once("\n\nAsk only").unwrap();
        assert!(coding.contains("## Validating your work"));
        assert_eq!(
            render(&base(Some(&PromptOverride::System("Custom".into())))),
            "Custom"
        );
        assert_eq!(
            render(&base(Some(&PromptOverride::Coding("Custom coding".into())))),
            format!("Custom coding\n\nAsk only{interaction}")
        );
        assert_eq!(
            render(&base(Some(&PromptOverride::Sections {
                coding: None,
                interaction: "Custom".into()
            }))),
            format!("{coding}\n\nCustom")
        );
    }
}
