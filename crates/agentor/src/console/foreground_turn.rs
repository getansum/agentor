//! Follow a turn's progress until it completes, is cancelled, or is detached.

use std::{
    io::{self, Write},
    time::Duration,
};

use agentor_protocol::{CommandResult, PermissionResponse, SessionCommand};
use agentor_runtime::{
    InputKind, RunningTurn, RuntimeError, SessionHandle, permissions::PermissionError,
};
use agentor_tui::{PromptInput, RawInput, TerminalRenderer, TerminalState, TurnAction};
use tokio::sync::mpsc;

use super::{
    pending_input, permission_prompt,
    tool_progress::{ToolProgress, Update},
};

pub(super) enum Outcome {
    Finished {
        result: Result<CommandResult, RuntimeError>,
        interrupted: bool,
    },
    Detached(RunningTurn),
    Redirect(String),
}

pub(super) async fn drive(
    session: &SessionHandle,
    command: SessionCommand,
    input: &mut impl PromptInput,
    renderer: &mut TerminalRenderer<impl Write>,
    signal: impl Future<Output = io::Result<()>>,
) -> io::Result<Outcome> {
    let status = input.status();
    // Read control keys directly, including through Windows ConPTY. The turn
    // keyboard handler also treats Ctrl+C as cancellation in raw mode.
    let _raw = status.is_some().then(RawInput::open).transpose()?;
    if let Some(status) = &status {
        status.activity(TerminalState::WaitingForModel, None)?;
    }
    let mut requests = session.permissions().subscribe();
    let (progress_tx, mut updates) = mpsc::unbounded_channel();
    let mut receipt = match session.try_submit_with_progress(command, move |event| {
        if !progress_tx.is_closed() {
            // Closing the display stream detaches the view, leaving execution running.
            let _ = progress_tx.send(Update::from(event));
        }
        Ok(())
    }) {
        Ok(receipt) => receipt,
        Err(error) => {
            return Ok(Outcome::Finished {
                result: Err(error),
                interrupted: false,
            });
        }
    };
    let mut progress = ToolProgress::default();
    let pending = session.pending_input();
    let mut urgent = None;
    let owner = Some((session.snapshot().instance_id, receipt.id()));
    let mut keyboard = tokio::time::interval(Duration::from_millis(33));
    tokio::pin!(signal);
    let stopped = loop {
        let action = tokio::select! {
            biased;
            signal = &mut signal => signal.map(|()| Some(TurnAction::Cancel)),
            result = receipt.wait_mut() => break Ok((result, false)),
            _ = keyboard.tick(), if input.is_interactive() => input.poll_turn_action(),
            Some(pending) = requests.changed() => (|| {
                while let Ok(update) = updates.try_recv() {
                    progress.render(renderer, update, status.as_ref())?;
                }
                for request in pending.into_iter().filter(|request| request.owner == owner) {
                    let Some(accepted) = permission_prompt::confirm_pending_request(input, renderer, &request, true)? else {
                        return Ok(Some(TurnAction::Detach));
                    };
                    let response = if accepted { PermissionResponse::Approve } else { PermissionResponse::Deny };
                    match session.permissions().resolve(request.id, response) {
                        Ok(()) | Err(PermissionError::NotPending) => (),
                        Err(error) => return Err(io::Error::other(error)),
                    }
                }
                if let Some(status) = &status { progress.show_tools(status)?; }
                Ok(None)
            })(),
            Some(update) = updates.recv() => progress.render(renderer, update, status.as_ref()).map(|()| None),
        };
        let handled = match action {
            Ok(None) => continue,
            Ok(Some(TurnAction::Urgent(text))) => {
                urgent = Some(text);
                receipt.cancel();
                break Ok((receipt.wait_mut().await, true));
            }
            Ok(Some(TurnAction::Recall)) => pending_input::manage("edit", pending, input, renderer),
            Ok(Some(TurnAction::Queue(text))) => {
                pending_input::enqueue(pending, InputKind::Next, text, input, renderer)
            }
            Ok(Some(TurnAction::Submit(text))) => {
                pending_input::submit(text, pending, input, renderer)
            }
            Ok(Some(TurnAction::Cancel)) => {
                receipt.cancel();
                break Ok((receipt.wait_mut().await, true));
            }
            Ok(Some(TurnAction::Detach)) => {
                let finished = progress
                    .finish_pending(renderer, "in background")
                    .and_then(|()| renderer.finish())
                    .and_then(|()| {
                        status
                            .as_ref()
                            .map_or(Ok(()), |status| status.finish_markdown())
                    });
                match finished {
                    Ok(()) => return Ok(Outcome::Detached(receipt)),
                    Err(error) => break Err(error),
                }
            }
            Err(error) => Err(error),
        };
        if let Err(error) = handled {
            break Err(error);
        }
    };
    let (result, interrupted) = match stopped {
        Ok(outcome) => outcome,
        Err(error) => {
            receipt.cancel();
            let _ = receipt.wait().await;
            return Err(error);
        }
    };
    while let Ok(update) = updates.try_recv() {
        progress.render(renderer, update, status.as_ref())?;
    }
    let tool_state = match &result {
        Ok(CommandResult::WaitingForAnswer(_)) => "waiting for answer",
        Err(RuntimeError::Cancelled) => "cancelled",
        _ => "interrupted",
    };
    progress.finish_pending(renderer, tool_state)?;
    if let Some(text) = urgent {
        if matches!(
            result,
            Err(RuntimeError::Cancelled) | Ok(CommandResult::Completed { .. })
        ) {
            return Ok(Outcome::Redirect(pending.redirect(text)?));
        }
        input.restore_draft(text);
    }
    Ok(Outcome::Finished {
        result,
        interrupted,
    })
}
