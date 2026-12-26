//! Follow a turn's progress until it completes, is cancelled, or is detached.

use std::{
    io::{self, Write},
    time::Duration,
};

use agentor_protocol::{CommandResult, SessionCommand};
use agentor_runtime::{
    InputKind, RunningTurn, RuntimeError, SessionHandle, SessionSubscription,
    permissions::PermissionError,
};
use agentor_tui::{
    PromptInput, RawInput, TerminalEvent, TerminalRenderer, TerminalStatus, TurnAction,
};

use super::{pending_input, permission_prompt, tool_progress::ToolProgress};

pub(super) enum Outcome {
    Finished {
        result: Result<CommandResult, RuntimeError>,
        interrupted: bool,
    },
    Detached(RunningTurn),
    Command(String),
    Redirect(agentor_runtime::PendingMessage),
}

/// One receipt and its place in the timeline survive any number of local commands.
pub(super) struct Live {
    pub receipt: RunningTurn,
    pub timeline: SessionSubscription,
    pub progress: ToolProgress,
    interrupt: Option<Interrupt>,
}

enum Interrupt {
    Stop,
    Replace(agentor_runtime::PendingMessage),
}

enum Submission {
    Direct(SessionCommand),
    Pending(u64),
    Wakeup,
}

impl Live {
    /// Keep the replacement with this receipt until cancellation has completed.
    pub fn interrupt(&mut self, replacement: Option<agentor_runtime::PendingMessage>) {
        self.receipt.cancel();
        self.interrupt = Some(replacement.map_or(Interrupt::Stop, Interrupt::Replace));
    }

    pub fn start(session: &SessionHandle, command: SessionCommand) -> Result<Self, RuntimeError> {
        Self::submit(session, Submission::Direct(command))
    }

    pub fn start_pending(session: &SessionHandle, id: u64) -> Result<Self, RuntimeError> {
        Self::submit(session, Submission::Pending(id))
    }

    pub fn start_wakeup(session: &SessionHandle) -> Result<Self, RuntimeError> {
        Self::submit(session, Submission::Wakeup)
    }

    pub fn recover(session: &SessionHandle) -> Result<Option<Self>, RuntimeError> {
        let timeline = session.follow()?;
        Ok(session
            .try_resume_interrupted()?
            .map(|receipt| Self::follow(receipt, timeline)))
    }

    fn submit(session: &SessionHandle, submission: Submission) -> Result<Self, RuntimeError> {
        // Followed first: everything the turn records comes after this point.
        let timeline = session.follow()?;
        let receipt = match submission {
            Submission::Direct(command) => session.try_submit_foreground(command),
            Submission::Pending(id) => session.try_submit_pending_foreground(id),
            Submission::Wakeup => session.try_submit_wakeup(),
        }?;
        Ok(Self::follow(receipt, timeline))
    }

    fn follow(receipt: RunningTurn, timeline: SessionSubscription) -> Self {
        Self {
            receipt,
            timeline,
            progress: ToolProgress::default(),
            interrupt: None,
        }
    }
}

pub(super) async fn drive(
    session: &SessionHandle,
    live: &mut Option<Live>,
    input: &mut impl PromptInput,
    renderer: &mut TerminalRenderer<impl Write>,
    signal: impl Future<Output = io::Result<()>>,
) -> io::Result<Outcome> {
    let status = input.status();
    // Read control keys directly, including through Windows ConPTY. The turn
    // keyboard handler also treats Ctrl+C as cancellation in raw mode.
    let _raw = status.is_some().then(RawInput::open).transpose()?;
    let Some(Live {
        receipt,
        progress,
        timeline,
        interrupt,
    }) = live.as_mut()
    else {
        return Err(io::Error::other("Missing live turn"));
    };
    if let Some(status) = &status {
        progress.show_tools(status)?;
    }
    let mut requests = session.permissions().subscribe();
    let mut initial = Some(requests.snapshot());
    let pending = session.pending_input();
    let stopping = interrupt.take();
    let owner = Some((session.instance_id(), receipt.id()));
    let mut keyboard = tokio::time::interval(Duration::from_millis(33));
    tokio::pin!(signal);
    let stopped = loop {
        if stopping.is_some() {
            break Ok((receipt.wait_mut().await, true));
        }
        let action = tokio::select! {
            biased;
            signal = &mut signal => signal.map(|()| Some(TurnAction::Cancel)),
            result = receipt.wait_mut() => break Ok((result, false)),
            _ = keyboard.tick(), if input.is_interactive() => input.poll_turn_action(),
            Some(pending) = async {if let Some(first)=initial.take(){Some(first)}else{requests.changed().await}} => (|| {
                catch_up(timeline, progress, renderer, status.as_ref())?;
                for request in pending.into_iter().filter(|request| request.owner == owner) {
                    let Some(response) = permission_prompt::confirm_pending_request(input, renderer, &request, true)? else {
                        return Ok(Some(TurnAction::Detach));
                    };
                    match session.permissions().resolve(request.id, response) {
                        Ok(()) | Err(PermissionError::NotPending) => (),
                        Err(error) => return Err(io::Error::other(error)),
                    }
                }
                if let Some(status) = &status { progress.show_tools(status)?; }
                Ok(None)
            })(),
            update = timeline.recv() => update.map_err(io::Error::other).and_then(|update| {
                let Some(update) = update else {
                    return Err(io::Error::other("the session was closed"));
                };
                progress.render(renderer, update, status.as_ref()).map(|()| None)
            }),
        };
        let handled = match action {
            Ok(None) => continue,
            Ok(Some(TurnAction::Recall)) => pending_input::manage("edit", pending, input, renderer),
            Ok(Some(TurnAction::Submit(text)))
                if super::catalog::is_command(&text)
                    || agentor_runtime::file_mentions::has_token(&text) =>
            {
                if let Some(status) = &status {
                    status.restore_prompt(&text)?;
                }
                return Ok(Outcome::Command(text));
            }
            Ok(Some(TurnAction::Submit(text)))
                if super::next_model::accepted(session).is_some() =>
            {
                input.restore_draft(text);
                super::next_model::hold(session).map_or(Ok(()), |reason| {
                    renderer.render(TerminalEvent::Error(&reason))
                })
            }
            Ok(Some(TurnAction::Submit(text))) => {
                pending_input::enqueue(pending, InputKind::Steer, text, input, renderer)
            }
            Ok(Some(TurnAction::Cancel)) => {
                receipt.cancel();
                break Ok((receipt.wait_mut().await, true));
            }
            Ok(Some(TurnAction::Detach)) => {
                let finished = progress
                    .leave_running(renderer, "in background")
                    .and_then(|()| renderer.finish())
                    .and_then(|()| {
                        status
                            .as_ref()
                            .map_or(Ok(()), |status| status.finish_markdown())
                    });
                match finished {
                    Ok(()) => {
                        return Ok(Outcome::Detached(
                            live.take()
                                .ok_or_else(|| io::Error::other("Missing live turn"))?
                                .receipt,
                        ));
                    }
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
            let _ = receipt.wait_mut().await;
            return Err(error);
        }
    };
    // The turn recorded its outcome before the receipt completed.
    catch_up(timeline, progress, renderer, status.as_ref())?;
    *live = None;
    if let Some(Interrupt::Replace(item)) = stopping {
        if matches!(
            result,
            Err(RuntimeError::Cancelled) | Ok(CommandResult::Completed { .. })
        ) {
            return Ok(Outcome::Redirect(item));
        }
        pending.release(item.id)?;
    }
    Ok(Outcome::Finished {
        result,
        interrupted,
    })
}

/// Shows what is already recorded.
fn catch_up(
    timeline: &mut SessionSubscription,
    progress: &mut ToolProgress,
    renderer: &mut TerminalRenderer<impl Write>,
    status: Option<&TerminalStatus>,
) -> io::Result<()> {
    while let Some(update) = timeline.try_recv().map_err(io::Error::other)? {
        progress.render(renderer, update, status)?;
    }
    Ok(())
}
