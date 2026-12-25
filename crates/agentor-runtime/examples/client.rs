//! A client using only the public Agentor API. Run with a configured project:
//! `cargo run -p agentor-runtime --example client -- PROJECT PROMPT`.

use std::{env, error::Error, io, path::PathBuf};

use agentor_protocol::{
    CommandResult, SessionCommand, SessionEventKind, SessionPhase, SessionUpdate,
};
use agentor_runtime::{
    BootstrapOptions, DeletionPolicy, PermissionMode, PermissionPolicy, Runtime, SessionId,
    SessionOptions, WorkspaceTrust,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let directory = args.next().map(PathBuf::from);
    let prompt = args.next().and_then(|value| value.into_string().ok());
    let (Some(directory), Some(prompt), None) = (directory, prompt, args.next()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected PROJECT PROMPT").into());
    };
    let directory = directory.canonicalize()?;
    let home = env::home_dir();
    let runtime = Runtime::default();
    let session = runtime.open_session(SessionOptions {
        bootstrap: BootstrapOptions {
            directory: &directory,
            home: home.as_deref(),
            environment: None,
            config_path: None,
            profile: None,
            policy: PermissionPolicy::new(
                PermissionMode::ReadOnly,
                DeletionPolicy::Deny,
                WorkspaceTrust::Undecided,
            ),
        },
        id: SessionId::new("example")?,
        journal_path: None,
        history: None,
        environment: None,
    })?;
    let mut updates = session.updates();
    let result = session.submit(SessionCommand::Send(prompt))?.wait();
    tokio::pin!(result);
    loop {
        tokio::select! {
            result = &mut result => {
                match result? {
                    CommandResult::Completed { text: Some(text), .. } => println!("{text}"),
                    CommandResult::Completed { text: None, .. } => {}
                    CommandResult::WaitingForAnswer(question) => println!("Question {}: {}", question.id.0, question.text),
                }
                break;
            }
            update = updates.recv() => {
                if let Some(SessionUpdate::Event(update)) = update
                    && let SessionEventKind::ToolStarted(tool) = update.kind
                {
                    eprintln!("Running {}", tool.name);
                }
            }
        }
    }
    assert_ne!(session.snapshot().phase, SessionPhase::Running);
    runtime.close_session(&session)?;
    Ok(())
}
