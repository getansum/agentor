//! Model-facing built-ins. The host authorizes calls and owns session lifecycle;
//! [`State`] owns the transient data used by the tool implementations.

mod catalog;
pub mod commands;
pub mod delegation;
mod files;
pub mod git;
mod hashline;
pub mod history;
mod knowledge;
mod lsp;
pub mod mcp;
pub mod memory;
mod question;
pub mod rust_source;
mod search;
mod semantic;
pub mod symbols;
pub mod team;
mod web;

use std::{error::Error, io, path::PathBuf};

use agentor_config::{EditConflictStrategy, EditFormat};
use agentor_index::LanguageServer;
use agentor_model::{EmbeddingProvider, ToolDefinition};
use agentor_storage::EmbeddingCache;
use serde_json::{Map, Value, json};

use crate::Workspace;

pub use catalog::{Access, Catalog, Tool};
pub use files::{FileMutation, Versions, file_error};
pub use question::{ParseAnswerError, QuestionRequest, parse_answer};

/// Edit syntax advertised to the model and conflict handling for checked edits.
#[derive(Clone, Copy, Default)]
pub struct Editing {
    pub format: EditFormat,
    pub conflicts: EditConflictStrategy,
}

/// Tool output before the host records history or asks the user a question.
pub enum Outcome {
    Data(Value),
    Question(QuestionRequest),
    Mutation(FileMutation),
    Batch(Vec<FileMutation>, Value),
    SelectedTools { data: Value, names: Vec<String> },
}

/// State for one dispatcher. Edit snapshots are cleared between turns.
#[derive(Default)]
pub struct State {
    snapshots: files::Snapshots,
    artifacts: knowledge::Artifacts,
    downloads: web::Downloads,
    fetched_page: Option<web::FetchedPage>,
}

impl State {
    pub fn reset_turn(&mut self) {
        self.snapshots = files::Snapshots::default();
    }

    /// Allow implicit edits from reads returned on a previous model step.
    pub fn expose_reads(&mut self) {
        self.snapshots.expose_reads();
    }

    pub fn artifacts(&self) -> impl Iterator<Item = (&str, &str)> {
        self.artifacts.entries()
    }

    /// Validate the snapshot and identify the path the host needs approval to delete.
    pub fn deletion_target(
        &self,
        workspace: &Workspace,
        args: &Map<String, Value>,
    ) -> Result<PathBuf, Box<dyn Error>> {
        self.snapshots.deletion_target(workspace, args)
    }

    /// Run a synchronous read-only inspection against an already-authorized workspace.
    pub fn inspect(
        &mut self,
        workspace: &Workspace,
        tool: Tool,
        args: Value,
        format: EditFormat,
    ) -> Result<Value, Box<dyn Error>> {
        match tool {
            Tool::Read => self.snapshots.read(workspace, args, false, format),
            Tool::Glob => search::glob(workspace, args),
            Tool::Grep => search::grep(workspace, args),
            _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown tool").into()),
        }
    }

    /// Run an authorized built-in. `can_edit` controls write-capable options on read tools.
    /// The catalog callback is evaluated only by the discovery tools.
    pub async fn invoke(
        &mut self,
        workspace: &Workspace,
        tool: Tool,
        args: Value,
        editing: Editing,
        can_edit: bool,
        catalog: impl FnOnce() -> serde_json::Result<Vec<ToolDefinition>>,
    ) -> Result<Outcome, Box<dyn Error>> {
        let data = match tool {
            Tool::Read => self
                .snapshots
                .read(workspace, args, can_edit, editing.format)?,
            Tool::ReadBatch => files::read_batch(workspace, args).await?,
            Tool::Glob => search::glob(workspace, args)?,
            Tool::Grep => search::grep(workspace, args)?,
            Tool::ToolList => knowledge::list(catalog()?, args)?,
            Tool::ToolSearch => {
                let (data, names) = knowledge::search(catalog()?, args)?;
                return Ok(Outcome::SelectedTools { data, names });
            }
            Tool::SkillsList | Tool::SkillRead => knowledge::skills(workspace, tool.name(), args)?,
            Tool::ArtifactList | Tool::ArtifactRead | Tool::ArtifactWrite => {
                self.artifacts.invoke(tool.name(), args)?
            }
            Tool::WebSearch => web::search(args).await?,
            Tool::WebFetch => web::fetch(&mut self.fetched_page, args).await?,
            Tool::WebDownload => self.downloads.download(workspace, can_edit, args).await?,
            Tool::GithubSearchRepos => web::search_repos(args).await?,
            Tool::Question => return Ok(Outcome::Question(question::parse(args)?)),
            Tool::Mkdir => files::mkdir(workspace, args)?,
            Tool::Write => return self.snapshots.write(workspace, args).map(Outcome::Mutation),
            Tool::Edit => {
                return self
                    .snapshots
                    .edit(workspace, args, editing)
                    .map(Outcome::Mutation);
            }
            Tool::Move => {
                return self
                    .snapshots
                    .move_file(workspace, args)
                    .map(Outcome::Mutation);
            }
            Tool::Delete => {
                return self
                    .snapshots
                    .delete(workspace, args)
                    .map(Outcome::Mutation);
            }
            Tool::ApplyPatch => {
                let (changes, status) = self.snapshots.apply_patch(workspace, args)?;
                return Ok(Outcome::Batch(changes, status));
            }
        };
        Ok(Outcome::Data(data))
    }

    /// Apply an authorized LSP rename against the current turn's file snapshots.
    pub async fn apply_rename(
        &mut self,
        server: &mut LanguageServer,
        workspace: &Workspace,
        args: Map<String, Value>,
    ) -> Result<Outcome, Box<dyn Error>> {
        let (changes, status) = lsp::rename(server, workspace, &mut self.snapshots, args).await?;
        Ok(Outcome::Batch(changes, status))
    }
}

/// Run a query on the language server selected and authorized by the host.
pub async fn language_server(
    server: &mut LanguageServer,
    workspace: &Workspace,
    name: &str,
    args: Value,
) -> Result<Value, Box<dyn Error>> {
    lsp::invoke(server, workspace, name, args).await
}

/// Rank workspace passages using the embedding provider supplied by the host.
pub async fn semantic_search(
    provider: &impl EmbeddingProvider,
    cache: Option<&mut EmbeddingCache>,
    workspace: Workspace,
    args: Value,
) -> Result<Value, Box<dyn Error>> {
    semantic::invoke(provider, cache, workspace, args).await
}

/// Build a schema for an object with required string fields.
pub fn path_definition(name: &str, description: &str, required: &[&str]) -> Value {
    let properties = required
        .iter()
        .map(|field| ((*field).to_owned(), json!({"type":"string"})))
        .collect::<Map<_, _>>();
    json!({"name":name,"description":description,"parameters":{
        "type":"object","required":required,"additionalProperties":false,"properties":properties
    }})
}

/// Decode model arguments with the common error returned for a schema mismatch.
pub fn decode<T: serde::de::DeserializeOwned>(args: Value) -> io::Result<T> {
    serde_json::from_value(args).map_err(|_| {
        agentor_diagnostics::warn!(event = "tool_arguments_invalid");
        io::Error::new(io::ErrorKind::InvalidInput, "invalid tool arguments")
    })
}
