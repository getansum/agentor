//! One ephemeral session. Only the Tokio worker owns the runtime and turn receipt.
use agentor_protocol::{
    AnswerQuestion, QuestionAnswer, SessionCommand, SessionPhase, SessionSnapshot,
};
use agentor_runtime::{
    BootstrapOptions, DeletionPolicy, PermissionMode, PermissionPolicy, Runtime, SessionId,
    SessionOptions, WorkspaceTrust,
};
use std::{
    env,
    error::Error,
    path::{Path, PathBuf},
};
use tokio::sync::{mpsc, watch};

pub enum Action {
    Send(String),
    Stop,
}

#[derive(Default)]
pub struct State {
    pub snapshot: Option<SessionSnapshot>,
    pub busy: bool,
    pub error: Option<String>,
}

pub fn connect(directory: PathBuf) -> (mpsc::Sender<Action>, watch::Receiver<State>) {
    let (tx, rx) = mpsc::channel(1);
    let (updates, state) = watch::channel(State::default());
    std::thread::spawn(move || {
        let run = || -> Result<(), Box<dyn Error>> {
            tokio::runtime::Runtime::new()?.block_on(serve(&directory, rx, &updates))
        };
        if let Err(error) = run() {
            updates.send_replace(State {
                error: Some(error.to_string()),
                ..State::default()
            });
        }
    });
    (tx, state)
}

fn command(phase: &SessionPhase, text: String) -> SessionCommand {
    match phase {
        SessionPhase::WaitingForAnswer(question) => SessionCommand::Answer(AnswerQuestion {
            question_id: question.id,
            answer: QuestionAnswer::Text(text),
        }),
        _ => SessionCommand::Send(text),
    }
}

async fn serve(
    directory: &Path,
    mut actions: mpsc::Receiver<Action>,
    updates: &watch::Sender<State>,
) -> Result<(), Box<dyn Error>> {
    let runtime = Runtime::default();
    let session = runtime.open_session(SessionOptions {
        bootstrap: BootstrapOptions {
            directory,
            home: env::home_dir().as_deref(),
            config_path: None,
            profile: None,
            policy: PermissionPolicy::new(
                PermissionMode::ReadOnly,
                DeletionPolicy::Deny,
                WorkspaceTrust::Undecided,
            ),
        },
        id: SessionId::new("desktop")?,
        journal_path: None,
        history: None,
    })?;
    let publish = |busy, error| {
        updates.send_replace(State {
            snapshot: Some(session.snapshot()),
            busy,
            error,
        });
    };
    publish(false, None);
    while let Some(action) = actions.recv().await {
        let Action::Send(text) = action else { continue };
        let mut events = session.updates();
        let mut turn = match session.submit(command(&session.snapshot().phase, text)) {
            Ok(turn) => turn,
            Err(error) => {
                publish(false, Some(error.to_string()));
                continue;
            }
        };
        publish(true, None);
        let mut cancelled = false;
        loop {
            tokio::select! {
                result = turn.wait_mut() => {
                    publish(false,result.err().map(|e| e.to_string()));
                    break;
                }
                Some(_) = events.recv() => publish(true,None),
                _ = actions.recv(), if !cancelled => { turn.cancel(); cancelled = true; }
            }
        }
    }
    runtime.close_session(&session)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_protocol::{Question, QuestionId};

    #[test]
    fn preserves_utf8_prompt() {
        let text = String::from("Объясни\nкод");
        assert_eq!(
            command(&SessionPhase::Idle, text.clone()),
            SessionCommand::Send(text)
        );
    }

    #[test]
    fn replies_to_pending_question_instead_of_starting_a_turn() {
        let question = Question {
            id: QuestionId(12),
            text: "Which project?".into(),
            options: vec![],
            multiple: false,
        };
        let phase = SessionPhase::WaitingForAnswer(question);
        assert_eq!(
            command(&phase, "agentor".into()),
            SessionCommand::Answer(AnswerQuestion {
                question_id: QuestionId(12),
                answer: QuestionAnswer::Text("agentor".into()),
            })
        );
    }
}
