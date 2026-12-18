//! Console receipts for ordinary turns submitted to their owning session's FIFO.

use std::{
    collections::HashSet,
    io::{self, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use agentor_protocol::{
    AnswerQuestion, CommandId, CommandResult, FinishReason, PermissionRequestId,
    PermissionResponse, SessionCommand, SessionInstanceId, SessionPhase,
};
use agentor_runtime::{RunningTurn, RuntimeError, SessionHandle};
use agentor_tui::{PromptInput, TerminalEvent, TerminalRenderer, TerminalState};
use tokio::task::JoinHandle;

use super::{activity::Notices, permission_prompt, question};

#[cfg(test)]
#[path = "background_turn_tests.rs"]
mod tests;

const USAGE: &str = concat!(
    "/turn start <prompt> | /turn list | /turn show <id> | /turn answer <id> | ",
    "/turn cancel <id> | /turn permission <request-id>"
);

pub(super) struct BackgroundTurns {
    entries: Vec<Turn>,
    notices: Notices,
}

struct Turn {
    owner: SessionHandle,
    instance: SessionInstanceId,
    label: String,
    command: Arc<AtomicU64>,
    outcome: Arc<Mutex<Option<TurnOutcome>>>,
    observer: JoinHandle<()>,
}

type TurnOutcome = Result<CommandResult, RuntimeError>;

impl BackgroundTurns {
    pub(super) fn new(notices: Notices) -> Self {
        Self {
            entries: Vec::new(),
            notices,
        }
    }

    pub(super) fn owns_question(&self, instance: SessionInstanceId, phase: &SessionPhase) -> bool {
        let SessionPhase::WaitingForAnswer(question) = phase else {
            return false;
        };
        self.entries.iter().any(|turn| {
            turn.instance == instance
                && match &*turn.outcome() {
                    None => true,
                    Some(Ok(CommandResult::WaitingForAnswer(pending))) => pending.id == question.id,
                    _ => false,
                }
        })
    }

    pub(super) fn has_owner(&self, instance: SessionInstanceId) -> bool {
        self.entries.iter().any(|turn| turn.instance == instance)
    }

    pub(super) fn cancel_current(&self, instance: SessionInstanceId) -> bool {
        self.entries.iter().any(|turn| {
            turn.instance == instance
                && turn.outcome().is_none()
                && turn.owner.cancel_command(turn.command())
        })
    }

    pub(super) fn running(&self, instance: SessionInstanceId) -> bool {
        self.entries
            .iter()
            .any(|turn| turn.instance == instance && turn.outcome().is_none())
    }

    /// Track the same receipt when the console stops following a foreground turn.
    pub(super) fn detach(
        &mut self,
        owner: &SessionHandle,
        identity: (SessionInstanceId, Option<i64>),
        receipt: RunningTurn,
        renderer: &mut TerminalRenderer<impl Write>,
    ) -> io::Result<()> {
        self.track(owner, identity, receipt, "detached", renderer)
    }

    fn track(
        &mut self,
        owner: &SessionHandle,
        (instance, number): (SessionInstanceId, Option<i64>),
        receipt: RunningTurn,
        state: &str,
        renderer: &mut TerminalRenderer<impl Write>,
    ) -> io::Result<()> {
        let id = self.entries.len() + 1;
        let label = match number {
            Some(number) => format!("Turn #{id} · session #{number}"),
            None => format!("Turn #{id} · session instance #{}", instance.0),
        };
        self.entries.push(Turn::watch(
            id,
            owner.clone(),
            instance,
            label.clone(),
            receipt,
            self.notices.clone(),
        ));
        renderer.render(TerminalEvent::Result(&format!("{label} · {state}")))
    }

    pub(super) async fn stop_all(self) {
        for turn in &self.entries {
            turn.owner.cancel_command(turn.command());
        }
        for turn in self.entries {
            let _ = turn.observer.await;
        }
    }

    pub(super) fn handle(
        &mut self,
        argument: &str,
        owner: &SessionHandle,
        (instance, number): (SessionInstanceId, Option<i64>),
        input: &mut impl PromptInput,
        output: &mut impl Write,
    ) -> io::Result<()> {
        let (action, value) = argument
            .trim()
            .split_once(char::is_whitespace)
            .map_or((argument.trim(), ""), |(action, value)| {
                (action, value.trim())
            });
        let mut renderer = TerminalRenderer::new(&mut *output);
        match action {
            "start" if !value.is_empty() => {
                let receipt = match owner.submit(SessionCommand::Send(value.to_owned())) {
                    Ok(receipt) => receipt,
                    Err(error) => return renderer.render(TerminalEvent::Error(&error.to_string())),
                };
                self.track(owner, (instance, number), receipt, "queued", &mut renderer)?;
            }
            "permission" => {
                let Ok(id) = value.trim_start_matches('#').parse::<u64>() else {
                    return renderer.render(TerminalEvent::Error(USAGE));
                };
                let Some((turn, request)) = self
                    .pending_permissions()
                    .find(|(_, request)| request.id == PermissionRequestId(id))
                else {
                    return renderer.render(TerminalEvent::Error(
                        "Permission request is no longer pending.",
                    ));
                };
                renderer.render(TerminalEvent::Result(&turn.label))?;
                let accepted = permission_prompt::confirm_pending_request(
                    input,
                    &mut renderer,
                    &request,
                    false,
                )?;
                let response = if accepted == Some(true) {
                    PermissionResponse::Approve
                } else {
                    PermissionResponse::Deny
                };
                match turn.owner.permissions().resolve(request.id, response) {
                    Ok(()) => {
                        renderer.render(TerminalEvent::Result("Permission decision submitted."))?
                    }
                    Err(error) => renderer.render(TerminalEvent::Error(&error.to_string()))?,
                }
            }
            "" | "list" if value.is_empty() => {
                if self.entries.is_empty() {
                    renderer.render(TerminalEvent::Result("No background turns."))?;
                }
                for (index, turn) in self.entries.iter().enumerate() {
                    let outcome = turn.outcome();
                    renderer.render(TerminalEvent::Result(
                        &turn.summary(index + 1, outcome.as_ref()),
                    ))?;
                }
                for (turn, request) in self.pending_permissions() {
                    renderer.render(TerminalEvent::Result(&permission_notice(
                        &turn.label,
                        request.id,
                    )))?;
                }
            }
            "show" | "answer" | "cancel" => {
                let Some(id) = value.trim_start_matches('#').parse::<usize>().ok() else {
                    return renderer.render(TerminalEvent::Error(USAGE));
                };
                let Some(turn) = id
                    .checked_sub(1)
                    .and_then(|index| self.entries.get_mut(index))
                else {
                    return renderer.render(TerminalEvent::Error(
                        "Unknown background turn. See /turn list.",
                    ));
                };
                match action {
                    "show" => {
                        let outcome = turn.outcome();
                        renderer
                            .render(TerminalEvent::Result(&turn.summary(id, outcome.as_ref())))?;
                        if let Some(Ok(CommandResult::Completed {
                            text: Some(text), ..
                        })) = &*outcome
                        {
                            if let Some(status) = input.status() {
                                status.markdown_delta(text)?;
                                status.finish_markdown()?;
                            } else {
                                renderer.render(TerminalEvent::TextDelta(text))?;
                                renderer.finish()?;
                            }
                        }
                    }
                    "cancel" if turn.owner.cancel_command(turn.command()) => {
                        renderer.render(TerminalEvent::Result("Cancellation requested."))?;
                    }
                    "cancel" => {
                        renderer.render(TerminalEvent::Error(
                            "Turn is no longer running or queued. See /turn list.",
                        ))?;
                    }
                    _ => turn.answer(id, self.notices.clone(), input, output)?,
                }
            }
            _ => renderer.render(TerminalEvent::Error(USAGE))?,
        }
        Ok(())
    }

    pub(super) fn questions(&self) -> Vec<(usize, String, agentor_protocol::Question)> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(i, t)| {
                let outcome = t.outcome();
                let Some(Ok(CommandResult::WaitingForAnswer(q))) = outcome.as_ref() else {
                    return None;
                };
                Some((i + 1, t.label.clone(), q.clone()))
            })
            .collect()
    }

    pub(super) fn reply(
        &mut self,
        id: usize,
        question_id: agentor_protocol::QuestionId,
        answer: agentor_protocol::QuestionAnswer,
        output: &mut impl Write,
    ) -> io::Result<()> {
        self.entries[id - 1].reply(id, self.notices.clone(), question_id, answer, output)
    }

    pub(super) fn choices(&self) -> impl Fn(&str) -> Vec<agentor_tui::Candidate> + Send + 'static {
        use agentor_tui::Candidate;
        let entries: Vec<_> = self
            .entries
            .iter()
            .map(|turn| {
                (
                    turn.label.clone(),
                    turn.outcome.clone(),
                    turn.owner.clone(),
                    turn.command.clone(),
                )
            })
            .collect();
        move |action| {
            let mut choices = Vec::new();
            for (index, (label, slot, owner, command)) in entries.iter().enumerate() {
                let id = index + 1;
                if action == "permission" {
                    let key = (
                        owner.snapshot().instance_id,
                        CommandId(command.load(Ordering::Acquire)),
                    );
                    choices.extend(
                        owner
                            .permissions()
                            .subscribe()
                            .snapshot()
                            .into_iter()
                            .filter(|r| r.owner == Some(key))
                            .map(|r| Candidate::new(r.id.0.to_string(), label)),
                    );
                    continue;
                }
                let outcome = slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if action == "show"
                    || action == "cancel" && outcome.is_none()
                    || action == "answer"
                        && matches!(
                            outcome.as_ref(),
                            Some(Ok(CommandResult::WaitingForAnswer(_)))
                        )
                {
                    choices.push(Candidate::new(
                        id.to_string(),
                        summary(label, id, outcome.as_ref()),
                    ));
                }
            }
            choices
        }
    }

    fn pending_permissions(
        &self,
    ) -> impl Iterator<Item = (&Turn, agentor_protocol::PermissionRequest)> {
        self.entries.iter().flat_map(|turn| {
            turn.owner
                .permissions()
                .subscribe()
                .snapshot()
                .into_iter()
                .filter(move |request| request.owner == Some((turn.instance, turn.command())))
                .map(move |request| (turn, request))
        })
    }
}

async fn watch_permissions(
    owner: &SessionHandle,
    command: CommandId,
    notices: &Notices,
    label: &str,
) {
    let mut permissions = owner.permissions().subscribe();
    let owner = Some((owner.snapshot().instance_id, command));
    let mut announced = HashSet::new();
    let mut pending = permissions.snapshot();
    loop {
        for request in pending.into_iter().filter(|request| request.owner == owner) {
            if announced.insert(request.id) {
                notices.push(permission_notice(label, request.id));
            }
        }
        let Some(changed) = permissions.changed().await else {
            break;
        };
        pending = changed;
    }
}

fn permission_notice(label: &str, id: PermissionRequestId) -> String {
    format!(
        "{label} · Runtime permission request #{} · /turn permission {}",
        id.0, id.0
    )
}

impl Turn {
    fn command(&self) -> CommandId {
        CommandId(self.command.load(Ordering::Acquire))
    }
    fn watch(
        id: usize,
        owner: SessionHandle,
        instance: SessionInstanceId,
        label: String,
        receipt: RunningTurn,
        notices: Notices,
    ) -> Self {
        let command = Arc::new(AtomicU64::new(receipt.id().0));
        let active = command.clone();
        let outcome = Arc::new(Mutex::new(None));
        let result = outcome.clone();
        let owner_label = label.clone();
        let observed_owner = owner.clone();
        notices.track_turn(id, Some(label.clone()));
        let observer = tokio::spawn(async move {
            let mut receipt = receipt;
            loop {
                let command = receipt.id();
                let wait = receipt.wait();
                tokio::pin!(wait);
                let outcome = tokio::select! {
                    outcome = &mut wait => outcome,
                    () = watch_permissions(&observed_owner, command, &notices, &owner_label) => wait.await,
                };
                let mut slot = result
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let pending = observed_owner.pending_input();
                if matches!(
                    outcome,
                    Ok(CommandResult::Completed {
                        finish_reason: FinishReason::Stop,
                        ..
                    })
                ) {
                    match pending.take_next() {
                        Ok(Some(item)) => match observed_owner
                            .try_submit(SessionCommand::Send(item.text.clone()))
                        {
                            Ok(next) => {
                                active.store(next.id().0, Ordering::Release);
                                receipt = next;
                                notices
                                    .push(format!("{owner_label} · running queued #{}", item.id));
                                continue;
                            }
                            Err(error) => {
                                pending.pause(true);
                                if let Err(save) = pending.push(item.kind, item.text) {
                                    notices.push(save.to_string());
                                }
                                notices.push(error.to_string());
                            }
                        },
                        Err(error) => notices.push(error.to_string()),
                        Ok(None) => (),
                    }
                } else if !matches!(outcome, Ok(CommandResult::WaitingForAnswer(_)))
                    && !pending.snapshot().1.is_empty()
                {
                    pending.pause(true);
                }
                let notice = summary(&owner_label, id, Some(&outcome));
                notices.track_turn(id, None);
                *slot = Some(outcome);
                notices.push(notice);
                break;
            }
        });
        Self {
            owner,
            instance,
            label,
            command,
            outcome,
            observer,
        }
    }

    fn summary(&self, id: usize, outcome: Option<&TurnOutcome>) -> String {
        summary(&self.label, id, outcome)
    }

    fn outcome(&self) -> std::sync::MutexGuard<'_, Option<TurnOutcome>> {
        self.outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn answer(
        &mut self,
        id: usize,
        notices: Notices,
        input: &mut impl PromptInput,
        output: &mut impl Write,
    ) -> io::Result<()> {
        let question = match &*self.outcome() {
            Some(Ok(CommandResult::WaitingForAnswer(question))) => Some(question.clone()),
            _ => None,
        };
        let mut renderer = TerminalRenderer::new(&mut *output);
        let Some(question) = question.filter(|question| {
            matches!(self.owner.phase(), SessionPhase::WaitingForAnswer(current) if current.id == question.id)
        }) else {
            return renderer.render(TerminalEvent::Error("This turn has no pending question."));
        };
        renderer.render(TerminalEvent::Result(&self.label))?;
        if let Some(status) = input.status() {
            status.activity(TerminalState::WaitingForAnswer, None)?;
        }
        let Some(answer) = question::ask(&question, input, output, true)? else {
            return Ok(());
        };
        self.reply(id, notices, question.id, answer, output)
    }

    fn reply(
        &mut self,
        id: usize,
        notices: Notices,
        question_id: agentor_protocol::QuestionId,
        answer: agentor_protocol::QuestionAnswer,
        output: &mut impl Write,
    ) -> io::Result<()> {
        match self.owner.submit(SessionCommand::Answer(AnswerQuestion {
            question_id,
            answer,
        })) {
            Ok(receipt) => {
                *self = Self::watch(
                    id,
                    self.owner.clone(),
                    self.instance,
                    self.label.clone(),
                    receipt,
                    notices,
                );
                TerminalRenderer::new(output).render(TerminalEvent::Result("Answer submitted."))
            }
            Err(error) => {
                TerminalRenderer::new(output).render(TerminalEvent::Error(&error.to_string()))
            }
        }
    }
}

fn summary(label: &str, id: usize, outcome: Option<&TurnOutcome>) -> String {
    let state = match outcome {
        None => "queued or running".to_owned(),
        Some(Ok(CommandResult::WaitingForAnswer(question))) => {
            format!(
                "question #{} · {} · /question",
                question.id.0,
                question
                    .text
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        }
        Some(Ok(CommandResult::Completed { finish_reason, .. })) => match finish_reason {
            FinishReason::Stop => format!("completed · /turn show {id}"),
            reason => format!("completed ({reason:?}) · /turn show {id}"),
        },
        Some(Err(RuntimeError::Cancelled)) => "cancelled".to_owned(),
        Some(Err(error)) => format!("failed: {error}"),
    };
    format!("{label} · {state}")
}
