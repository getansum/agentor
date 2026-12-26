//! FIFO admission. Only the head owns the session lock, including between turns.

use std::{
    collections::VecDeque,
    sync::atomic::{AtomicBool, Ordering},
};

use tokio::sync::{OwnedMutexGuard, oneshot};

use super::*;
use crate::session_store::ExternalActionAttempt;

type Guard = OwnedMutexGuard<Option<LiveSession>>;

#[derive(Clone, Default)]
pub(super) struct Queue {
    state: Arc<Mutex<Admission>>,
}

#[derive(Default)]
struct Admission {
    next: u64,
    active: Option<(CommandId, CancellationToken, Option<Arc<AtomicBool>>)>,
    waiting: VecDeque<Waiting>,
}

struct Waiting {
    editable: bool,
    edited_text: Option<String>,
    id: CommandId,
    token: CancellationToken,
    suspend: Option<Arc<AtomicBool>>,
    ready: oneshot::Sender<Slot>,
    attempt: Option<ExternalActionAttempt>,
}

/// Pass the lock directly to the next command, even on worker unwinding.
pub(super) struct Slot {
    edited_text: Option<String>,
    queue: Queue,
    guard: Option<Guard>,
    attempt: Option<ExternalActionAttempt>,
}

impl Slot {
    pub(super) fn state(&mut self) -> Result<&mut LiveSession, RuntimeError> {
        self.guard
            .as_deref_mut()
            .and_then(Option::as_mut)
            .ok_or(RuntimeError::Closed)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut state = self.queue.lock();
        state.active = None;
        if let Some(next) = state.waiting.pop_front() {
            state.active = Some((next.id, next.token, next.suspend));
            let slot = Self {
                queue: self.queue.clone(),
                guard: self.guard.take(),
                attempt: next.attempt,
                edited_text: next.edited_text,
            };
            drop(state);
            let _ = next.ready.send(slot);
        } else {
            drop(self.guard.take());
        }
    }
}

impl Queue {
    fn lock(&self) -> std::sync::MutexGuard<'_, Admission> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn has_waiting(&self) -> bool {
        !self.lock().waiting.is_empty()
    }

    fn cancel(&self, id: CommandId, view: &View) -> bool {
        let mut state = self.lock();
        if let Some((active, token, _)) = &state.active
            && *active == id
        {
            let token = token.clone();
            drop(state);
            token.cancel();
            return true;
        }
        Self::remove_waiting(&mut state, id, view)
    }

    fn remove_waiting(state: &mut Admission, id: CommandId, view: &View) -> bool {
        if let Some(index) = state.waiting.iter().position(|entry| entry.id == id)
            && let Some(removed) = state.waiting.remove(index)
        {
            if let Some(attempt) = removed.attempt {
                attempt.finish_turn(ExternalActionStatus::Cancelled);
            }
            view.for_command(id).publish(CommandChange::Ended, |_| {});
            drop(removed.ready);
            return true;
        }
        false
    }
}

/// Dropping this receipt detaches the worker, including while it is queued.
pub struct RunningTurn {
    id: CommandId,
    key: TaskKey,
    queue: Queue,
    view: View,
    worker: tokio::task::JoinHandle<Result<CommandResult, RuntimeError>>,
    suspend: Arc<AtomicBool>,
}

impl RunningTurn {
    pub fn task_key(&self) -> TaskKey {
        self.key
    }

    pub fn id(&self) -> CommandId {
        self.id
    }

    pub fn cancel(&self) {
        self.queue.cancel(self.id, &self.view);
    }

    /// Cancel live work while preserving a safe recovery point, if one exists.
    pub fn suspend_for_reopen(&self) {
        self.suspend.store(true, Ordering::Release);
        self.cancel();
    }

    pub fn is_finished(&self) -> bool {
        self.worker.is_finished()
    }

    pub async fn wait(mut self) -> Result<CommandResult, RuntimeError> {
        self.wait_mut().await
    }

    /// Wait without consuming the receipt. The future may be dropped before it completes.
    pub async fn wait_mut(&mut self) -> Result<CommandResult, RuntimeError> {
        (&mut self.worker).await?
    }
}

/// Проводная команда для записи ленты: Wake и Recover не клиентские команды.
fn turn_wire_command(command: &TurnCommand) -> Option<agentor_protocol::SessionCommand> {
    match command {
        TurnCommand::Client(command) | TurnCommand::Recoverable(command) => Some(command.clone()),
        TurnCommand::Wake(_) | TurnCommand::Recover => None,
    }
}

impl SessionHandle {
    /// Записывает команду в ленту: command_queued (queued) или
    /// command_dispatched (начинается сразу) с состоянием очереди.
    fn record_queued(&self, id: CommandId, command: &TurnCommand, queued: bool) {
        let timeline = &self.inner.timeline;
        let payload = match turn_wire_command(command) {
            Some(command) if queued => WirePayload::Queue(QueuePayload::Queued(CommandQueued {
                command_id: id,
                command,
            })),
            Some(_) => WirePayload::Queue(QueuePayload::Dispatched(CommandDispatched {
                command_id: id,
            })),
            None => return,
        };
        timeline.put_state(crate::session_store::QUEUE_STATE, None, None, payload);
    }
    /// Submit a detached command. Commands behind another turn are validated
    /// against its resulting state when they reach the head of the queue.
    pub fn submit(&self, command: SessionCommand) -> Result<RunningTurn, RuntimeError> {
        self.submit_mode(command, None, false)
    }

    /// Capture the mode for a new user turn; continuations retain their existing policy.
    pub(crate) fn submit_mode(
        &self,
        command: SessionCommand,
        mode: Option<(PermissionMode, SaveMode)>,
        recoverable: bool,
    ) -> Result<RunningTurn, RuntimeError> {
        self.enqueue(
            if recoverable {
                TurnCommand::Recoverable(command)
            } else {
                TurnCommand::Client(command)
            },
            true,
            CancelRecovery::KeepCheckpoint,
            (None, mode),
        )
    }

    /// Start immediately, returning `RuntimeError::Busy` instead of queuing.
    pub fn try_submit(&self, command: SessionCommand) -> Result<RunningTurn, RuntimeError> {
        self.enqueue(
            TurnCommand::Client(command),
            false,
            CancelRecovery::KeepCheckpoint,
            (None, None),
        )
    }

    /// [`Self::try_submit`] for a turn the operator watches: cancelling it
    /// gives up a recorded continuation, as in [`Self::execute_turn`].
    pub fn try_submit_foreground(
        &self,
        command: SessionCommand,
    ) -> Result<RunningTurn, RuntimeError> {
        self.enqueue(
            TurnCommand::Client(command),
            false,
            CancelRecovery::Abort,
            (None, None),
        )
    }

    /// Submit a claimed follow-up. On rejection it returns to the paused queue.
    pub fn try_submit_pending(&self, id: u64) -> Result<RunningTurn, RuntimeError> {
        self.submit_handoff(id, CancelRecovery::KeepCheckpoint)
    }

    /// [`Self::try_submit_pending`] for a turn the operator watches.
    pub fn try_submit_pending_foreground(&self, id: u64) -> Result<RunningTurn, RuntimeError> {
        self.submit_handoff(id, CancelRecovery::Abort)
    }

    fn submit_handoff(
        &self,
        id: u64,
        cancellation: CancelRecovery,
    ) -> Result<RunningTurn, RuntimeError> {
        let queue = self.pending_input();
        let message = queue
            .begin_submission(id)
            .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
        let command = if message.images.is_empty() {
            SessionCommand::Send(message.text)
        } else {
            SessionCommand::SendImages {
                text: message.text,
                images: message.images,
            }
        };
        let result = self.enqueue(
            TurnCommand::Client(command),
            false,
            cancellation,
            (Some(id), None),
        );
        if result.is_err() {
            queue
                .release(id)
                .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
        }
        result
    }

    /// Mark detached turns before shutdown requests task cancellation.
    pub(crate) fn keep_turn_checkpoints_on_shutdown(&self) {
        let admission = self.inner.queue.lock();
        for flag in admission
            .active
            .iter()
            .filter_map(|(_, _, suspend)| suspend.as_ref())
            .chain(
                admission
                    .waiting
                    .iter()
                    .filter_map(|entry| entry.suspend.as_ref()),
            )
        {
            flag.store(true, Ordering::Release);
        }
    }

    /// Request cancellation without a receipt. Returns false for unknown or finished IDs.
    pub fn cancel_command(&self, id: CommandId) -> bool {
        let cancelled = self.inner.queue.cancel(id, &self.inner.view);
        if cancelled {
            self.record_queue_change(
                agentor_protocol::RecordKind::CommandCancelled,
                WirePayload::Queue(QueuePayload::Cancelled(CommandCancelled { command_id: id })),
            );
        }
        cancelled
    }

    /// Replace text under the same lock that promotes queued turns.
    ///
    /// The edit is committed to the tape as `command_edited` with the updated
    /// queue in the same transaction as the record. The queue stores only the
    /// edited text; the dispatched turn reads it from the slot, so the tape
    /// records the edit with the command id and the new text.
    pub fn edit_queued(&self, id: CommandId, text: String) -> bool {
        if text.trim().is_empty() {
            return false;
        }
        {
            let mut state = self.inner.queue.lock();
            let Some(entry) = state.waiting.iter_mut().find(|e| e.id == id && e.editable) else {
                return false;
            };
            entry.edited_text = Some(text.clone());
        }
        self.inner.timeline.put_state(
            crate::session_store::QUEUE_STATE,
            None,
            None,
            WirePayload::Queue(QueuePayload::Edited(CommandEdited {
                command_id: id,
                command: SessionCommand::Send(text),
            })),
        );
        true
    }

    /// Never cancel a turn that has already started.
    pub fn remove_queued(&self, id: CommandId) -> bool {
        let removed = Queue::remove_waiting(&mut self.inner.queue.lock(), id, &self.inner.view);
        if removed {
            self.record_queue_change(
                agentor_protocol::RecordKind::CommandRemoved,
                WirePayload::Queue(QueuePayload::Removed(CommandRemoved { command_id: id })),
            );
        }
        removed
    }

    /// Запись изменения очереди в ленту (edited/removed/cancelled).
    fn record_queue_change(&self, kind: agentor_protocol::RecordKind, payload: WirePayload) {
        let timeline = &self.inner.timeline;
        timeline.append(kind, payload);
    }

    pub(super) fn reserve(
        &self,
        command: &TurnCommand,
        token: &CancellationToken,
        queue_if_busy: bool,
        suspend: Option<Arc<AtomicBool>>,
    ) -> Result<(CommandId, oneshot::Receiver<Slot>), RuntimeError> {
        let queue = &self.inner.queue;
        let mut admission = queue.lock();
        admission.next += 1;
        let id = CommandId(admission.next);
        let view = self.inner.view.for_command(id);
        let (ready, receiver) = oneshot::channel();
        if admission.active.is_some() {
            // A message for a one-time choice does not wait behind a turn
            // that may change what the choice was made under.
            if !queue_if_busy
                || next_model::is_message(command) && self.inner.next_model.accepted().is_some()
            {
                return Err(RuntimeError::Busy);
            }
            let attempt = self
                .inner
                .task_attempts
                .as_ref()
                .map(|scope| scope.begin_queued_turn(id))
                .transpose()
                .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
            admission.waiting.push_back(Waiting {
                editable: matches!(
                    command,
                    TurnCommand::Client(
                        SessionCommand::Send(_) | SessionCommand::SendImages { .. }
                    ) | TurnCommand::Recoverable(
                        SessionCommand::Send(_) | SessionCommand::SendImages { .. }
                    )
                ),
                edited_text: None,
                id,
                token: token.clone(),
                suspend,
                ready,
                attempt,
            });
        } else {
            let guard = Arc::clone(&self.inner.state)
                .try_lock_owned()
                .map_err(|_| RuntimeError::Busy)?;
            let state = guard.as_ref().ok_or(RuntimeError::Closed)?;
            state.validate(command)?;
            if let TurnCommand::Wake(wake) = command {
                view.wakes.claim(wake, &state.session, &view.input)?;
            }
            admission.active = Some((id, token.clone(), suspend));
            if next_model::is_message(command) {
                self.inner.next_model.bind(id.0);
            }
            let _ = ready.send(Slot {
                edited_text: None,
                queue: queue.clone(),
                guard: Some(guard),
                attempt: None,
            });
        }
        if queue_if_busy {
            view.publish(CommandChange::Queued, |_| {});
        }
        Ok((id, receiver))
    }

    pub(super) fn enqueue(
        &self,
        command: TurnCommand,
        queue_if_busy: bool,
        cancellation: CancelRecovery,
        (handoff, mode): (Option<u64>, Option<(PermissionMode, SaveMode)>),
    ) -> Result<RunningTurn, RuntimeError> {
        let executor = Handle::try_current().map_err(|_| RuntimeError::NoExecutor)?;
        let token = CancellationToken::new();
        let suspend = Arc::new(AtomicBool::new(false));
        let (id, receiver) =
            self.reserve(&command, &token, queue_if_busy, Some(suspend.clone()))?;
        // A message the operator sends before deciding a model proposal
        // answers something else: the proposal is stale.
        if next_model::is_message(&command) {
            self.inner.next_model.message_accepted();
        }
        let next_model = self.inner.next_model.clone();
        // Лента: команда поставлена в очередь или началась сразу.
        self.record_queued(id, &command, queue_if_busy);
        let reconfigure = self.inner.reconfigure.clone();
        let view = self.inner.view.for_command(id);
        let (key, task) = self.register_turn_task()?;
        let task_handle = task.handle().clone();
        let queue = self.inner.queue.clone();
        let pending = handoff.map(|_| self.pending_input().clone());
        let mode = mode.map(|(value, save)| QueuedMode { value, save });
        let suspend_worker = suspend.clone();
        let worker = executor.spawn(
            async move {
                let result = {
                    let mut entered_runtime = false;
                    let execution = async {
                        let mut slot = receiver.await.map_err(|_| RuntimeError::Cancelled)?;
                        let mut command = command;
                        if let Some(value) = slot.edited_text.take()
                            && let TurnCommand::Client(
                                SessionCommand::Send(text)
                                | SessionCommand::SendImages { text, .. },
                            )
                            | TurnCommand::Recoverable(
                                SessionCommand::Send(text)
                                | SessionCommand::SendImages { text, .. },
                            ) = &mut command
                        {
                            *text = value;
                        }
                        let attempt = slot.attempt.take();
                        let state = slot.state()?;
                        if token.is_cancelled() || !task.start() {
                            next_model.release(id.0);
                            if matches!(command, TurnCommand::Recover)
                                && !suspend_worker.load(std::sync::atomic::Ordering::Acquire)
                            {
                                state.log.dismiss_interrupted()?;
                            }
                            if let Some(attempt) = attempt {
                                attempt.finish_turn(ExternalActionStatus::Cancelled);
                            }
                            view.publish(CommandChange::Ended, |_| {});
                            return Err(RuntimeError::Cancelled);
                        }
                        let ready = state
                            .sync_mode()
                            .and_then(|()| state.validate(&command))
                            .and_then(|()| {
                                state.begin_once(id, &command, mode.as_ref().map(|mode| mode.value))
                            });
                        if let Err(error) = ready {
                            if let Some(attempt) = attempt {
                                attempt.finish_turn(ExternalActionStatus::Failed);
                            }
                            view.publish(CommandChange::Ended, |_| {});
                            return Err(error);
                        }
                        entered_runtime = true;
                        let mut turn = ScopedTurn {
                            state,
                            view: &view,
                            finished: false,
                        };
                        let result = turn
                            .state
                            .run(
                                command,
                                &view,
                                &token,
                                cancellation,
                                super::RunOptions {
                                    admission: attempt.as_ref().map(|attempt| attempt.id().clone()),
                                    handoff,
                                    mode,
                                    suspend: Some(&suspend_worker),
                                    reconfigure: &reconfigure,
                                },
                            )
                            .await;
                        turn.state.settle_once();
                        turn.finished = true;
                        if let Some(attempt) = attempt {
                            match &result {
                                Ok(CommandResult::Completed { .. }) => {
                                    attempt.finish_turn(ExternalActionStatus::Completed)
                                }
                                Ok(CommandResult::WaitingForAnswer(_)) => {
                                    attempt.finish_turn(ExternalActionStatus::NeedsInput)
                                }
                                Err(RuntimeError::Cancelled) => {
                                    attempt.finish_turn(ExternalActionStatus::Cancelled)
                                }
                                Err(RuntimeError::Persistence(_)) => (),
                                Err(_) => attempt.finish_turn(ExternalActionStatus::Failed),
                            }
                        }
                        result
                    };
                    let result = {
                        tokio::pin!(execution);
                        tokio::select! {
                            result = &mut execution => result,
                            () = task_handle.cancellation_requested() => {
                                queue.cancel(id, &view);
                                execution.await
                            }
                        }
                    };
                    if !entered_runtime && let Some((pending, id)) = pending.zip(handoff) {
                        pending
                            .release(id)
                            .map_err(|err| RuntimeError::Persistence(err.to_string()))
                            .and(result)
                    } else {
                        result
                    }
                };
                task.finish(match &result {
                    Ok(_) => crate::tasks::TaskOutcome::Completed(()),
                    Err(RuntimeError::Cancelled) => crate::tasks::TaskOutcome::Cancelled,
                    Err(RuntimeError::Persistence(_)) => crate::tasks::TaskOutcome::Interrupted,
                    Err(_) => crate::tasks::TaskOutcome::Failed(()),
                });
                result
            }
            .instrument(self.inner.span.clone()),
        );
        Ok(RunningTurn {
            key,
            id,
            queue: self.inner.queue.clone(),
            view: self.inner.view.clone(),
            worker,
            suspend,
        })
    }
}
