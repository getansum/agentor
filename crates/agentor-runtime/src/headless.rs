//! Runs one turn using the same session and tools as the console.

use std::{
    collections::HashMap,
    fmt::Display,
    io,
    path::{Path, PathBuf},
};

use agentor_core::{Session, SessionError};
use agentor_model::{CancellationToken, ModelError, ModelProvider};
use agentor_protocol::{
    CommandResult, FinishReason, ModelPayload, Payload, Question, Record, ToolsPayload,
};
use agentor_session_store::{SessionTape, TapeFollower};
use agentor_storage::SessionId;
use agentor_tools::Workspace;
use serde::Serialize;

use crate::{
    BootstrapOptions,
    bootstrap::bootstrap_async,
    execution::{OneShot, OneShotError, run_once},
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
    /// The saved session the turn belongs to, created by its first prompt.
    /// Without one the turn is ephemeral and leaves nothing.
    pub session: Option<SavedSession>,
}

/// A session of the working directory in an environment.
pub struct SavedSession {
    pub environment: agentor_storage::EnvironmentRoot,
    pub id: SessionId,
}

pub enum Command {
    SendImages {
        prompt: String,
        paths: Vec<PathBuf>,
    },
    Send {
        prompt: String,
    },
    /// Continue an answered question or a safe interrupted model request
    /// without adding a new prompt.
    Resume,
}

/// What a record of the turn tells the caller. Tool arguments and returned data
/// are deliberately left out.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event<'a> {
    TextDelta {
        text: &'a str,
    },
    /// The model asked for a tool. A call that never ran has no
    /// `tool_finished`.
    ToolCalled {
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

/// Runs one read-only turn and reports its records as they are written. Only
/// errors of `progress` escape as I/O errors; they stop the turn.
/// A saved session is owned for the whole turn: a concurrent caller is refused
/// before it contacts the model. A cancelled turn keeps the admitted prompt.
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
    });
    let setup = match tokio::select! {
        biased;
        () = cancellation.cancelled() => return Ok(Outcome::failed(FailureCode::Cancelled, "turn cancelled")),
        result = prepare => result,
    } {
        Ok(setup) => setup,
        Err(error) => return Ok(Outcome::failed(FailureCode::Setup, error)),
    };
    // A saved session records its attempts on its tape: without one the turn
    // could repeat an effect it cannot see, so it does not start. A new prompt
    // opens the session's conversation; a resumed session has one.
    let resuming = matches!(command, Command::Resume);
    let tape = match options.session {
        Some(saved) => {
            let opened: Result<_, Box<dyn std::error::Error>> = if resuming {
                SessionTape::of_session(&saved.environment, &saved.id, &setup.root)
                    .map_err(Into::into)
            } else {
                crate::runtime::TapeSource::Root(saved.environment)
                    .tape(&saved.id, &setup.root)
                    .map(Some)
            };
            match opened {
                Ok(tape) => tape,
                Err(error) => {
                    agentor_diagnostics::warn!(event = "session_tape_unavailable", %error);
                    return Ok(Outcome::failed(
                        FailureCode::Session,
                        "could not open session tape",
                    ));
                }
            }
        }
        None => None,
    };
    if resuming && tape.is_none() {
        return Ok(Outcome::failed(
            FailureCode::Session,
            OneShotError::NoCheckpoint,
        ));
    }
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
        Command::Send { prompt } | Command::SendImages { prompt, .. } => {
            OneShot::Send { images, prompt }
        }
        Command::Resume => OneShot::Resume,
    };
    execute_as(
        headless_origin(setup.origin),
        setup.session,
        setup.provider.as_ref(),
        (&setup.workspace, setup.skill_home, setup.web_search),
        (input, tape),
        cancellation,
        progress,
    )
    .await
}

/// A one-shot run has no operator to confirm anything.
fn headless_origin(origin: agentor_protocol::SessionOrigin) -> agentor_protocol::SessionOrigin {
    agentor_protocol::SessionOrigin {
        client: agentor_protocol::ClientKind::Headless,
        ..origin
    }
}

/// [`execute_as`] for a session whose profile and model were not resolved by
/// a bootstrap.
#[cfg(test)]
async fn execute(
    session: Session,
    provider: &dyn ModelProvider,
    (workspace, skill_home): (&Workspace, Option<PathBuf>),
    input: (OneShot, Option<SessionTape>),
    cancellation: &CancellationToken,
    progress: impl FnMut(Event<'_>) -> io::Result<()> + Send,
) -> io::Result<Outcome> {
    execute_as(
        headless_origin(Default::default()),
        session,
        provider,
        (workspace, skill_home, Default::default()),
        input,
        cancellation,
        progress,
    )
    .await
}

async fn execute_as(
    origin: agentor_protocol::SessionOrigin,
    mut session: Session,
    provider: &dyn ModelProvider,
    (workspace, skill_home, web_search): (&Workspace, Option<PathBuf>, tools::WebSearch),
    (input, tape): (OneShot, Option<SessionTape>),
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
        web_search,
        origin,
    );
    dispatcher.set_skill_home(skill_home);
    let tape = match tape.map_or_else(SessionTape::in_memory, Ok) {
        Ok(tape) => tape,
        Err(error) => return Ok(Outcome::failed(FailureCode::Session, error)),
    };
    let follower = tape
        .head()
        .and_then(|head| TapeFollower::new(tape.clone(), head));
    let mut follower = match follower {
        Ok(follower) => follower,
        Err(error) => return Ok(Outcome::failed(FailureCode::Session, error)),
    };
    // The caller's stop request and a failed delivery end the turn the same way.
    let turn = cancellation.child_token();
    let mut report = Report::default();
    let mut delivered = Ok(());
    let result = {
        let run = run_once(session, provider, &mut dispatcher, input, tape, &turn);
        tokio::pin!(run);
        loop {
            tokio::select! {
                biased;
                result = &mut run => break result,
                () = follower.moved(), if delivered.is_ok() => {
                    delivered = report.deliver(&mut follower, &mut progress);
                    if delivered.is_err() {
                        turn.cancel();
                    }
                }
            }
        }
    };
    delivered.and_then(|()| report.deliver(&mut follower, &mut progress))?;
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
        Err(error) => Outcome::failed(FailureCode::Session, error),
    })
}

/// Turns the records of the turn into events. Results name their tool only by
/// its call.
#[derive(Default)]
struct Report {
    calls: HashMap<String, String>,
}

impl Report {
    fn deliver(
        &mut self,
        follower: &mut TapeFollower,
        progress: &mut impl FnMut(Event<'_>) -> io::Result<()>,
    ) -> io::Result<()> {
        for record in follower.read().map_err(io::Error::other)? {
            self.record(&record, progress)?;
        }
        Ok(())
    }

    fn record(
        &mut self,
        record: &Record,
        progress: &mut impl FnMut(Event<'_>) -> io::Result<()>,
    ) -> io::Result<()> {
        match &record.payload {
            Payload::Model(ModelPayload::TextDelta(delta)) => {
                progress(Event::TextDelta { text: &delta.text })
            }
            Payload::Tools(ToolsPayload::Call(call)) => {
                self.calls.insert(call.call_id.clone(), call.name.clone());
                progress(Event::ToolCalled {
                    tool_call_id: &call.call_id,
                    name: &call.name,
                })
            }
            Payload::Tools(ToolsPayload::Result(result)) => {
                match self.calls.remove(&result.call_id) {
                    Some(name) => progress(Event::ToolFinished {
                        tool_call_id: &result.call_id,
                        name: &name,
                        ok: result.ok,
                    }),
                    // The answer to a question asked by an earlier turn.
                    None => Ok(()),
                }
            }
            _ => Ok(()),
        }
    }
}
