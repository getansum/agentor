use agentor_config::EditFormat;
use agentor_model::ToolDefinition;
use serde_json::Value;

use super::{files, knowledge, lsp, path_definition, question, search, semantic, web};

/// Minimum host authorization for an invocation. Optional write arguments on
/// read tools are checked separately with the host's write capability.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    Delete,
    Question,
}

macro_rules! tools {
    ($($variant:ident => $name:literal, $access:ident;)+) => {
        /// Identity of a tool implemented by the built-in dispatcher.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Tool { $($variant,)+ }

        impl Tool {
            pub fn from_name(name: &str) -> Option<Self> {
                match name {
                    $($name => Some(Self::$variant),)+
                    _ => None,
                }
            }

            pub fn name(self) -> &'static str {
                match self { $(Self::$variant => $name,)+ }
            }

            pub fn access(self) -> Access {
                match self { $(Self::$variant => Access::$access,)+ }
            }

            #[cfg(test)]
            const ALL: &[Self] = &[$(Self::$variant,)+];
        }
    };
}

tools! {
    Read => "read", Read;
    ReadBatch => "read_batch", Read;
    Glob => "glob", Read;
    Grep => "grep", Read;
    ToolSearch => "tool_search", Read;
    ToolList => "tool_list", Read;
    SkillsList => "skills_list", Read;
    SkillRead => "skill_read", Read;
    ArtifactWrite => "artifact_write", Read;
    ArtifactRead => "artifact_read", Read;
    ArtifactList => "artifact_list", Read;
    WebSearch => "web_search", Read;
    WebFetch => "web_fetch", Read;
    GithubSearchRepos => "github_search_repos", Read;
    WebDownload => "web_download", Read;
    Question => "question", Question;
    Write => "write", Write;
    Edit => "edit", Write;
    ApplyPatch => "apply_patch", Write;
    Mkdir => "mkdir", Write;
    Move => "move", Write;
    Delete => "delete", Delete;
}

impl Tool {
    /// Whether an invocation leaves the goal's deliverables unchanged. This is
    /// deliberately separate from access: some read-authorized tools write data.
    pub fn preserves_goal_evidence(self) -> bool {
        match self {
            Self::ArtifactWrite
            | Self::WebDownload
            | Self::Write
            | Self::Edit
            | Self::ApplyPatch
            | Self::Mkdir
            | Self::Move
            | Self::Delete => false,
            Self::Read
            | Self::ReadBatch
            | Self::Glob
            | Self::Grep
            | Self::ToolSearch
            | Self::ToolList
            | Self::SkillsList
            | Self::SkillRead
            | Self::ArtifactRead
            | Self::ArtifactList
            | Self::WebSearch
            | Self::WebFetch
            | Self::GithubSearchRepos
            | Self::Question => true,
        }
    }

    /// This tool can send requests to external websites or web services.
    pub fn uses_external_web(self) -> bool {
        matches!(
            self,
            Self::WebSearch | Self::WebFetch | Self::GithubSearchRepos | Self::WebDownload
        )
    }

    /// Advertise this schema without waiting for a discovery call.
    pub fn is_eager(self) -> bool {
        matches!(
            self,
            Self::Read
                | Self::ReadBatch
                | Self::Glob
                | Self::Grep
                | Self::ToolSearch
                | Self::ToolList
                | Self::Question
                | Self::WebSearch
                | Self::WebFetch
                | Self::Write
                | Self::Edit
        )
    }
}

/// Schema groups in their advertised order. The host composes these with tools
/// that need session services and filters them with its permission policy.
pub struct Catalog;

impl Catalog {
    pub fn inspection(format: EditFormat) -> [Value; 4] {
        let [glob, grep] = search::definitions();
        [
            files::read_definition(format),
            files::read_batch_definition(),
            glob,
            grep,
        ]
    }

    pub fn read_extras(can_edit: bool) -> impl Iterator<Item = Value> {
        knowledge::definitions().into_iter().chain([
            web::definition(),
            web::fetch_definition(),
            web::github_definition(),
            web::download_definition(can_edit),
        ])
    }

    pub fn question() -> Value {
        question::definition()
    }

    pub fn write(format: EditFormat) -> impl Iterator<Item = Value> {
        files::mutation_definitions(format).into_iter().chain([
            path_definition(Tool::Mkdir.name(), "Create one project directory under an existing parent.", &["path"]),
            path_definition(Tool::Move.name(), "Move or rename a UTF-8 file that was read at its current version to an unused destination. The destination is never overwritten.", &["path", "destination"]),
        ])
    }

    pub fn delete() -> Value {
        path_definition(
            Tool::Delete.name(),
            "Delete one UTF-8 file that was read at its current version.",
            &["path"],
        )
    }

    pub fn language_server() -> serde_json::Result<Vec<ToolDefinition>> {
        lsp::definitions()
    }

    pub fn apply_rename() -> serde_json::Result<ToolDefinition> {
        lsp::rename_definition()
    }

    pub fn semantic_search() -> serde_json::Result<ToolDefinition> {
        semantic::definition()
    }
}

#[cfg(test)]
#[test]
fn every_advertised_builtin_has_one_route_with_the_same_access() {
    for format in [EditFormat::Exact, EditFormat::Hashline] {
        let groups = [
            (
                Access::Read,
                Catalog::inspection(format)
                    .into_iter()
                    .chain(Catalog::read_extras(true))
                    .collect::<Vec<_>>(),
            ),
            (Access::Question, vec![Catalog::question()]),
            (Access::Write, Catalog::write(format).collect()),
            (Access::Delete, vec![Catalog::delete()]),
        ];
        let mut tools = Vec::new();
        for (access, schemas) in groups {
            for schema in schemas {
                let definition: ToolDefinition = serde_json::from_value(schema).unwrap();
                let tool = Tool::from_name(&definition.name).unwrap();
                assert!(tool.access() == access, "{}", definition.name);
                assert!(!tools.contains(&tool), "{}", definition.name);
                tools.push(tool);
            }
        }
        assert_eq!(tools, Tool::ALL);
    }
}
