//! Runs one turn using the same session and tools as the console.

use std::{
    fmt::Display,
    io,
    path::{Path, PathBuf},
};

use agentor_core::{Session, SessionError};
use agentor_model::{CancellationToken, ModelError, ModelProvider};
use agentor_protocol::{CommandResult, FinishReason, Progress, Question};
use agentor_storage::SessionId;
use agentor_tools::Workspace;
use serde::Serialize;

use crate::{
    BootstrapOptions,
    bootstrap::bootstrap_async,
    execution::{OneShot, OneShotError, QuestionCheckpointError, SaveError, run_once},
    journal::Journal,
    memory::LocalMemory,
    project_data, tools,
};

#[cfg(test)]
#[path = "headless_tests.rs"]
mod tests;

/// Paths are resolved relative to the supplied absolute workspace directory.
pub struct Options<'a> {
    pub directory: &'a Path,
    pub home: Option<&'a Path>,
    pub config_path: Option<&'a Path>,
    pub profile: Option<&'a str>,
    pub session_id: &'a SessionId,
    /// Лента сессии: своя среда или разделяемое хранилище.
    pub environment: Option<crate::runtime::TapeSource>,
}

pub enum Command {
    SendImages {
        prompt: String,
        paths: Vec<PathBuf>,
        database: Option<PathBuf>,
    },
    /// A missing database path selects an ephemeral turn.
    Send {
        prompt: String,
        database: Option<PathBuf>,
    },
    /// Continue an answered question without adding a new prompt.
    Resume { database: PathBuf },
}

/// Borrowed progress deliberately excludes tool arguments and returned data.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event<'a> {
    TextDelta {
        text: &'a str,
    },
    ToolStarted {
        tool_call_id: &'a str,
        name: &'a str,
    },
    ToolFinished {
        tool_call_id: &'a str,
        name: &'a str,
        ok: bool,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
    Completed {
        result: Option<String>,
        finish_reason: FinishReason,
        #[serde(skip)]
        artifacts: Vec<Artifact>,
    },
    NeedsInput {
        question: Question,
    },
    Failed {
        error: FailureCode,
        /// Local diagnostics may contain private details and are never serialized.
        #[serde(skip)]
        diagnostic: String,
    },
}

#[derive(Debug, Serialize)]
pub struct Artifact {
    pub id: String,
    pub text: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureCode {
    Setup,
    Model,
    Session,
    Cancelled,
}

impl Outcome {
    pub fn artifacts(&self) -> &[Artifact] {
        match self {
            Self::Completed { artifacts, .. } => artifacts,
            _ => &[],
        }
    }
    pub fn failed(error: FailureCode, diagnostic: impl Display) -> Self {
        Self::Failed {
            error,
            diagnostic: diagnostic.to_string(),
        }
    }

    pub fn diagnostic(&self) -> Option<&str> {
        match self {
            Self::Failed { diagnostic, .. } => Some(diagnostic),
            _ => None,
        }
    }
}

fn save_failure(error: SaveError, checkpoint: bool) -> Outcome {
    let diagnostic = match error {
        SaveError::RunConflict => "saved session changed while running",
        SaveError::ResumeConflict => "saved session changed while resuming",
        SaveError::Storage(_) if checkpoint => "could not save session question checkpoint",
        SaveError::Storage(_) => "could not save completed session turn",
    };
    Outcome::failed(FailureCode::Session, diagnostic)
}

/// Runs one read-only turn. Only progress callback errors escape as I/O errors.
/// A completed turn or question replaces the original snapshot conditionally;
/// concurrent callers can contact the model before a conflict is detected.
/// Cancellation before saving preserves the snapshot. An ongoing save finishes.
/// Existing project memory for this workspace may contribute request-only context.
pub async fn run(
    options: Options<'_>,
    command: Command,
    cancellation: &CancellationToken,
    progress: impl FnMut(Event<'_>) -> io::Result<()> + Send,
) -> io::Result<Outcome> {
    let prepare = bootstrap_async(BootstrapOptions {
        directory: options.directory,
        home: options.home,
        config_path: options.config_path,
        profile: options.profile,
        policy: tools::read_only_policy(),
        environment: None,
    });
    let setup = match tokio::select! {
        biased;
        () = cancellation.cancelled() => return Ok(Outcome::failed(FailureCode::Cancelled, "turn cancelled")),
        result = prepare => result,
    } {
        Ok(setup) => setup,
        Err(error) => return Ok(Outcome::failed(FailureCode::Setup, error)),
    };
    let id = options.session_id.as_str();
    let open_failure = || Outcome::failed(FailureCode::Session, "could not open session journal");
    let mut journal;
    let existing;
    let images = if let Command::SendImages { paths, .. } = &command {
        let store = crate::media::MediaStore::new(setup.workspace.root());
        match paths
            .iter()
            .map(|path| store.import(&options.directory.join(path)))
            .collect::<io::Result<Vec<_>>>()
        {
            Ok(images) => images,
            Err(error) => return Ok(Outcome::failed(FailureCode::Setup, error)),
        }
    } else {
        vec![]
    };
    let input = match command {
        Command::Send { prompt, database }
        | Command::SendImages {
            prompt, database, ..
        } => {
            let Ok(opened) = database
                .map(|path| Journal::open(options.directory.join(path), id, setup.root))
                .transpose()
            else {
                return Ok(open_failure());
            };
            journal = opened;
            OneShot::Send {
                images,
                prompt,
                journal: journal.as_mut(),
            }
        }
        Command::Resume { database } => {
            let Ok(opened) =
                Journal::open_existing(options.directory.join(database), id, setup.root)
            else {
                return Ok(open_failure());
            };
            existing = opened;
            OneShot::Resume(&existing)
        }
    };
    execute(
        setup.session,
        setup.provider.as_ref(),
        (&setup.workspace, setup.skill_home),
        input,
        cancellation,
        progress,
    )
    .await
}

async fn execute(
    mut session: Session,
    provider: &dyn ModelProvider,
    (workspace, skill_home): (&Workspace, Option<PathBuf>),
    input: OneShot<'_>,
    cancellation: &CancellationToken,
    mut progress: impl FnMut(Event<'_>) -> io::Result<()> + Send,
) -> io::Result<Outcome> {
    let recall = project_data::project_memory_options(workspace.root()).and_then(|options| {
        Ok(LocalMemory::open_read_only(
            options.database,
            options.scope,
        )?)
    });
    crate::project_memory::attach(
        &mut session,
        workspace.root().to_owned(),
        recall
            .inspect_err(|_| {
                agentor_diagnostics::debug!(event = "headless_project_memory_unavailable")
            })
            .ok(),
    );
    let mut dispatcher = crate::runtime::session_dispatcher(
        workspace,
        tools::read_only_policy(),
        tools::Editing::default(),
    );
    dispatcher.set_skill_home(skill_home);
    let result = run_once(
        session,
        provider,
        &mut dispatcher,
        input,
        cancellation,
        |event| match progress_event(event) {
            Some(event) => progress(event),
            None => Ok(()),
        },
    )
    .await;
    let mut result = outcome(result)?;
    if let Outcome::Completed { artifacts, .. } = &mut result {
        artifacts.extend(dispatcher.artifacts().map(|(id, text)| Artifact {
            id: id.into(),
            text: text.into(),
        }));
    }
    Ok(result)
}

fn outcome(result: Result<CommandResult, OneShotError>) -> io::Result<Outcome> {
    Ok(match result {
        Ok(CommandResult::Completed {
            text,
            finish_reason,
        }) => Outcome::Completed {
            result: text,
            finish_reason,
            artifacts: Vec::new(),
        },
        Ok(CommandResult::WaitingForAnswer(question)) => Outcome::NeedsInput { question },
        Err(OneShotError::Session(SessionError::Output(error))) => return Err(error),
        Err(OneShotError::Session(SessionError::Model(ModelError::Cancelled))) => {
            Outcome::failed(FailureCode::Cancelled, "turn cancelled")
        }
        Err(OneShotError::Session(error @ SessionError::Model(_))) => {
            Outcome::failed(FailureCode::Model, error)
        }
        Err(OneShotError::Session(SessionError::ToolBatchCheckpoint(_))) => {
            Outcome::failed(FailureCode::Session, "could not save completed tool batch")
        }
        Err(OneShotError::Save(error)) => save_failure(error, false),
        Err(OneShotError::Checkpoint(QuestionCheckpointError::Save(error))) => {
            save_failure(error, true)
        }
        Err(error) => Outcome::failed(FailureCode::Session, error),
    })
}

fn progress_event(event: Progress<'_>) -> Option<Event<'_>> {
    Some(match event {
        Progress::TextDelta(text) => Event::TextDelta { text },
        Progress::ToolStarted { id, name, .. } => Event::ToolStarted {
            tool_call_id: id,
            name,
        },
        Progress::ToolFinished { id, name, ok } => Event::ToolFinished {
            tool_call_id: id,
            name,
            ok,
        },
        _ => return None,
    })
}
