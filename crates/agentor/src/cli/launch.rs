//! Interactive launch arguments and their generated command help.

use std::{ffi::OsString, io, path::PathBuf};

use agentor_runtime::{
    PermissionMode,
    interactive::LaunchSession,
    memory::{MemoryScope, ScopeId},
};
use clap::{
    Args, Parser, Subcommand,
    builder::{OsStringValueParser, TypedValueParser},
    error::ErrorKind,
};

use super::{Command, HistoryOptions, JournalOptions, MemoryOptions, parse_mode};

#[derive(Parser)]
#[command(
    name = "agentor",
    disable_help_subcommand = true,
    args_conflicts_with_subcommands = true
)]
struct Launch {
    #[command(subcommand)]
    action: Option<Action>,
    #[command(flatten)]
    options: Options,
    #[command(flatten)]
    journal: JournalArgs,
}

#[derive(Subcommand)]
enum Action {
    /// Start a new conversation in this project.
    New {
        /// Name of the new session.
        #[arg(long, value_parser = session_name)]
        name: Option<String>,
        #[command(flatten)]
        options: Options,
    },
    /// List saved sessions in this project without starting the model.
    Sessions {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Reopen a session. With no ID, choose from the saved sessions.
    Resume {
        /// Session number shown by agentor sessions.
        #[arg(value_parser = super::startup::number)]
        id: Option<i64>,
        /// Reopen the last selected session.
        #[arg(long, conflicts_with = "id")]
        last: bool,
        #[command(flatten)]
        options: Options,
    },
    /// Copy a saved conversation into a new session. Project files are shared.
    Fork {
        /// Source session number shown by agentor sessions.
        #[arg(value_parser = super::startup::number)]
        id: i64,
        /// Name of the new session.
        #[arg(long, value_parser = session_name)]
        name: Option<String>,
        #[command(flatten)]
        options: Options,
    },
}

#[derive(Args)]
struct Options {
    /// Load only this configuration file.
    #[arg(long, value_name = "PATH", value_parser = path())]
    config: Option<PathBuf>,
    /// Select a named agent profile.
    #[arg(long, value_name = "NAME", value_parser = profile)]
    agent: Option<String>,
    /// Set permissions: read-only, read-write, or bypass.
    #[arg(long, value_name = "MODE", value_parser = mode)]
    mode: Option<PermissionMode>,

    /// Read workspace trust from this database.
    #[arg(long, help_heading = "Advanced options", value_name = "PATH", value_parser = path())]
    trust_db: Option<PathBuf>,
    /// Enable automatic delegation.
    #[arg(
        long,
        help_heading = "Advanced options",
        conflicts_with = "no_delegate"
    )]
    delegate: bool,
    /// Disable automatic delegation.
    #[arg(long, help_heading = "Advanced options")]
    no_delegate: bool,
    /// Allow deletions after confirmation.
    #[arg(long, help_heading = "Advanced options")]
    confirm_delete: bool,
    /// Load MCP server settings from this file.
    #[arg(long, help_heading = "Advanced options", value_name = "PATH", value_parser = path())]
    mcp_config: Option<PathBuf>,
    /// Use this language server executable.
    #[arg(long, help_heading = "Advanced options", value_name = "PATH", value_parser = path())]
    lsp: Option<PathBuf>,
    /// Use this embeddings endpoint and model.
    #[arg(long, help_heading = "Advanced options", num_args = 2, value_names = ["URL", "MODEL"])]
    embeddings: Option<Vec<String>>,
    /// Use this embeddings cache database. Requires --embeddings.
    #[arg(long, help_heading = "Advanced options", value_name = "PATH", requires = "embeddings", value_parser = path())]
    embeddings_db: Option<PathBuf>,
    /// Set the file history database. Use with --versions-db and --workspace-id.
    #[arg(long, help_heading = "Advanced options", value_name = "PATH", requires_all = ["versions_db", "workspace_id"], value_parser = path())]
    history_db: Option<PathBuf>,
    /// Set the database for saved file versions.
    #[arg(long, help_heading = "Advanced options", value_name = "PATH", requires = "history_db", value_parser = path())]
    versions_db: Option<PathBuf>,
    /// Identify this working tree in the file history database.
    #[arg(
        long,
        help_heading = "Advanced options",
        value_name = "ID",
        requires = "history_db"
    )]
    workspace_id: Option<String>,
    /// Use a separate memory database. Requires --memory-scope.
    #[arg(long, help_heading = "Advanced options", value_name = "PATH", requires = "memory_scope", value_parser = path())]
    memory_db: Option<PathBuf>,
    /// Set the memory scope: user or project:ID.
    #[arg(long, help_heading = "Advanced options", value_name = "SCOPE", requires = "memory_db", value_parser = memory_scope)]
    memory_scope: Option<MemoryScope>,
    /// Load write hooks from this file.
    #[arg(long, help_heading = "Advanced options", value_name = "PATH", value_parser = path())]
    write_hooks: Option<PathBuf>,
}

#[derive(Args)]
struct JournalArgs {
    /// Use an explicit session database. Requires --session.
    #[arg(long, help_heading = "Advanced options", value_name = "PATH", requires = "session", value_parser = path())]
    session_db: Option<PathBuf>,
    /// Open this journal ID in --session-db.
    #[arg(
        long,
        help_heading = "Advanced options",
        value_name = "ID",
        requires = "session_db"
    )]
    session: Option<String>,
}

pub(super) fn parse(args: &[OsString]) -> io::Result<Command> {
    let launch = match Launch::try_parse_from(
        std::iter::once(OsString::from("agentor")).chain(args.iter().cloned()),
    ) {
        Ok(launch) => launch,
        Err(error) if error.kind() == ErrorKind::DisplayHelp => {
            return Ok(Command::RenderedHelp(error.to_string()));
        }
        Err(error) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                error.to_string(),
            ));
        }
    };
    match launch.action {
        None => {
            let journal = launch
                .journal
                .session_db
                .zip(launch.journal.session)
                .map(|(database, id)| JournalOptions { database, id });
            launch
                .options
                .command(LaunchSession::Default, false, journal)
        }
        Some(Action::Sessions { json }) => Ok(Command::ProjectSessions { json }),
        Some(Action::New { name, options }) => options.command(
            LaunchSession::New(name.unwrap_or_else(|| "Untitled".to_owned())),
            false,
            None,
        ),
        Some(Action::Resume { id, last, options }) => options.command(
            id.map_or(LaunchSession::Last, LaunchSession::Resume),
            !last && id.is_none(),
            None,
        ),
        Some(Action::Fork { id, name, options }) => options.command(
            LaunchSession::Fork {
                number: id,
                title: name.unwrap_or_else(|| "Untitled".to_owned()),
            },
            false,
            None,
        ),
    }
}

impl Options {
    fn command(
        self,
        selection: LaunchSession,
        pick_session: bool,
        journal: Option<JournalOptions>,
    ) -> io::Result<Command> {
        let history = self
            .history_db
            .zip(self.versions_db)
            .zip(self.workspace_id)
            .map(|((journal_database, version_database), workspace)| {
                let workspace = super::HistoryWorkspaceId::new(workspace).map_err(invalid)?;
                Ok::<_, io::Error>(Box::new(HistoryOptions {
                    journal_database,
                    version_database,
                    workspace,
                }))
            })
            .transpose()?;
        let memory = self
            .memory_db
            .zip(self.memory_scope)
            .map(|(database, scope)| Box::new(MemoryOptions { database, scope }));
        if let Some(memory) = &memory
            && (journal
                .as_ref()
                .is_some_and(|journal| journal.database == memory.database)
                || history.as_ref().is_some_and(|history| {
                    history.journal_database == memory.database
                        || history.version_database == memory.database
                }))
        {
            return Err(invalid("memory requires a separate database file"));
        }
        let delegate = match (self.delegate, self.no_delegate) {
            (true, _) => Some(true),
            (_, true) => Some(false),
            _ => None,
        };
        Ok(Command::Interactive {
            selection: Box::new(selection),
            pick_session,
            config: self.config,
            agent: self.agent,
            mode: self.mode,
            trust_database: self.trust_db,
            delegate,
            confirm_delete: self.confirm_delete,
            mcp_config: self.mcp_config,
            lsp: self.lsp,
            embeddings: self
                .embeddings
                .and_then(|values| <[String; 2]>::try_from(values).ok())
                .map(|[url, model]| (url, model)),
            embeddings_database: self.embeddings_db,
            journal,
            history,
            memory,
            write_hooks: self.write_hooks,
        })
    }
}

fn invalid(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, error.to_string())
}

fn path() -> impl TypedValueParser<Value = PathBuf> {
    OsStringValueParser::new().try_map(|value| {
        if value.is_empty() {
            return Err("Expected a non-empty path.");
        }
        Ok(value.into())
    })
}

fn profile(value: &str) -> Result<String, &'static str> {
    if value.trim().is_empty() {
        return Err("Expected a non-empty agent name.");
    }
    Ok(value.to_owned())
}

fn mode(value: &str) -> Result<PermissionMode, &'static str> {
    parse_mode(value).ok_or("Use read-only, read-write, or bypass.")
}

fn session_name(value: &str) -> Result<String, &'static str> {
    let value = value.trim();
    if value.is_empty() || value.starts_with("--") || value.chars().any(char::is_control) {
        return Err("Expected a non-empty session name on one line.");
    }
    Ok(value.to_owned())
}

fn memory_scope(value: &str) -> Result<MemoryScope, io::Error> {
    if value == "user" {
        return Ok(MemoryScope::User);
    }
    let project = value
        .strip_prefix("project:")
        .ok_or_else(|| invalid("Use user or project:ID."))?;
    ScopeId::new(project)
        .map(MemoryScope::Project)
        .map_err(invalid)
}
