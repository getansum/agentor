//! FIFO admission. Only the head owns the session lock, including between turns.

use std::collections::VecDeque;

use tokio::sync::{OwnedMutexGuard, oneshot};

use super::*;
use crate::journal::ExternalActionAttempt;

/// Вид записи ленты из фиксированного каталога.
fn timeline_kind(name: &str) -> agentor_storage::RecordKind {
    agentor_storage::RecordKind::new(name)
        .map_err(|error| panic!("fixed timeline kind {name}: {error}"))
        .unwrap_or_else(|_| unreachable!())
}

type Guard = OwnedMutexGuard<Option<LiveSession>>;

#[derive(Clone, Default)]
pub(super) struct Queue {
    state: Arc<Mutex<Admission>>,
}

#[derive(Default)]
struct Admission {
    next: u64,
    active: Option<(CommandId, CancellationToken)>,
    waiting: VecDeque<Waiting>,
}

struct Waiting {
    editable: bool,
    edited_text: Option<String>,
    id: CommandId,
    token: CancellationToken,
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
            state.active = Some((next.id, next.token));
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

    fn cancel(&self, id: CommandId, view: &View) -> bool {
        let mut state = self.lock();
        if let Some((active, token)) = &state.active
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
            view.for_command(id)
                .publish(SessionEventKind::Cancelled, |_| {});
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
    suspend: Arc<std::sync::atomic::AtomicBool>,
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

    /// Cancel live work while preserving a safe Desktop recovery point, if one exists.
    pub fn suspend_for_reopen(&self) {
        self.suspend
            .store(true, std::sync::atomic::Ordering::Release);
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
        let Some(timeline) = self.inner.timeline.as_ref() else {
            return;
        };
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
        timeline.put_state("queue", None, None, payload);
    }
    /// Submit a detached command. Commands behind another turn are validated
    /// against its resulting state when they reach the head of the queue.
    pub fn submit(&self, command: SessionCommand) -> Result<RunningTurn, RuntimeError> {
        self.submit_with_progress(command, |_| Ok(()))
    }

    /// Like `submit`, with a progress sink scoped to this command, not the whole queue.
    pub fn submit_with_progress(
        &self,
        command: SessionCommand,
        progress: impl for<'a> FnMut(Progress<'a>) -> io::Result<()> + Send + 'static,
    ) -> Result<RunningTurn, RuntimeError> {
        self.submit_with_mode_and_progress(command, None, progress)
    }

    /// Capture the mode for a new user turn; continuations retain their existing policy.
    pub(crate) fn submit_with_mode_and_progress(
        &self,
        command: SessionCommand,
        mode: Option<(PermissionMode, SaveMode)>,
        progress: impl for<'a> FnMut(Progress<'a>) -> io::Result<()> + Send + 'static,
    ) -> Result<RunningTurn, RuntimeError> {
        self.submit_mode(command, mode, false, progress)
    }

    pub(crate) fn submit_mode(
        &self,
        command: SessionCommand,
        mode: Option<(PermissionMode, SaveMode)>,
        recoverable: bool,
        progress: impl for<'a> FnMut(Progress<'a>) -> io::Result<()> + Send + 'static,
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
            progress,
        )
    }

    /// Start immediately, returning `RuntimeError::Busy` instead of queuing.
    pub fn try_submit(&self, command: SessionCommand) -> Result<RunningTurn, RuntimeError> {
        self.enqueue(
            TurnCommand::Client(command),
            false,
            CancelRecovery::KeepCheckpoint,
            (None, None),
            |_| Ok(()),
        )
    }

    /// Start immediately with a progress sink owned by the worker. Cancelling
    /// aborts a recorded continuation, as in `SessionHandle::execute_turn`.
    pub fn try_submit_with_progress(
        &self,
        command: SessionCommand,
        progress: impl for<'a> FnMut(agentor_protocol::Progress<'a>) -> std::io::Result<()>
        + Send
        + 'static,
    ) -> Result<RunningTurn, RuntimeError> {
        self.enqueue(
            TurnCommand::Client(command),
            false,
            CancelRecovery::Abort,
            (None, None),
            progress,
        )
    }

    /// Submit a claimed follow-up. On rejection it returns to the paused queue.
    pub fn try_submit_pending(&self, id: u64) -> Result<RunningTurn, RuntimeError> {
        self.submit_handoff(id, CancelRecovery::KeepCheckpoint, |_| Ok(()))
    }

    pub fn try_submit_pending_with_progress(
        &self,
        id: u64,
        progress: impl for<'a> FnMut(Progress<'a>) -> io::Result<()> + Send + 'static,
    ) -> Result<RunningTurn, RuntimeError> {
        self.submit_handoff(id, CancelRecovery::Abort, progress)
    }

    fn submit_handoff(
        &self,
        id: u64,
        cancellation: CancelRecovery,
        progress: impl for<'a> FnMut(Progress<'a>) -> io::Result<()> + Send + 'static,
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
            progress,
        );
        if result.is_err() {
            queue
                .release(id)
                .map_err(|error| RuntimeError::Persistence(error.to_string()))?;
        }
        result
    }

    /// Request cancellation without a receipt. Returns false for unknown or finished IDs.
    pub fn cancel_command(&self, id: CommandId) -> bool {
        let cancelled = self.inner.queue.cancel(id, &self.inner.view);
        if cancelled {
            self.record_queue_change(
                "command_cancelled",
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
        let edited = {
            let mut state = self.inner.queue.lock();
            let Some(entry) = state.waiting.iter_mut().find(|e| e.id == id && e.editable) else {
                return false;
            };
            entry.edited_text = Some(text.clone());
            true
        };
        if !edited {
            return false;
        }
        if let Some(timeline) = self.inner.timeline.as_ref() {
            timeline.put_state(
                "queue",
                None,
                None,
                WirePayload::Queue(QueuePayload::Edited(CommandEdited {
                    command_id: id,
                    command: SessionCommand::Send(text),
                })),
            );
        }
        true
    }

    /// Never cancel a turn that has already started.
    pub fn remove_queued(&self, id: CommandId) -> bool {
        let removed = Queue::remove_waiting(&mut self.inner.queue.lock(), id, &self.inner.view);
        if removed {
            self.record_queue_change(
                "command_removed",
                WirePayload::Queue(QueuePayload::Removed(CommandRemoved { command_id: id })),
            );
        }
        removed
    }

    /// Запись изменения очереди в ленту (edited/removed/cancelled).
    fn record_queue_change(&self, kind: &str, payload: WirePayload) {
        let Some(timeline) = self.inner.timeline.as_ref() else {
            return;
        };
        timeline.append(timeline_kind(kind), payload);
    }

    pub fn query(&self, query: SessionQuery) -> QueryResult {
        match query {
            SessionQuery::Snapshot => QueryResult::Snapshot(Box::new(self.snapshot())),
            SessionQuery::Phase => QueryResult::Phase(self.phase()),
            SessionQuery::Tasks(filter) => {
                let snapshot = self.inner.view.snapshot.borrow();
                QueryResult::Tasks(
                    snapshot
                        .tasks
                        .iter()
                        .filter(|task| filter.is_none_or(|kind| task.id.task_type == kind))
                        .copied()
                        .collect(),
                )
            }
        }
    }

    pub(super) fn reserve(
        &self,
        command: &TurnCommand,
        token: &CancellationToken,
        queue_if_busy: bool,
    ) -> Result<(CommandId, oneshot::Receiver<Slot>), RuntimeError> {
        let queue = &self.inner.queue;
        let mut admission = queue.lock();
        admission.next += 1;
        let id = CommandId(admission.next);
        let view = self.inner.view.for_command(id);
        let (ready, receiver) = oneshot::channel();
        if admission.active.is_some() {
            if !queue_if_busy {
                return Err(RuntimeError::Busy);
            }
            let attempt = self
                .inner
                .task_journal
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
            admission.active = Some((id, token.clone()));
            let _ = ready.send(Slot {
                edited_text: None,
                queue: queue.clone(),
                guard: Some(guard),
                attempt: None,
            });
        }
        if queue_if_busy {
            view.publish(SessionEventKind::Queued, |_| {});
        }
        Ok((id, receiver))
    }

    pub(super) fn enqueue(
        &self,
        command: TurnCommand,
        queue_if_busy: bool,
        cancellation: CancelRecovery,
        (handoff, mode): (Option<u64>, Option<(PermissionMode, SaveMode)>),
        progress: impl for<'a> FnMut(agentor_protocol::Progress<'a>) -> std::io::Result<()>
        + Send
        + 'static,
    ) -> Result<RunningTurn, RuntimeError> {
        let executor = Handle::try_current().map_err(|_| RuntimeError::NoExecutor)?;
        let token = CancellationToken::new();
        let (id, receiver) = self.reserve(&command, &token, queue_if_busy)?;
        // Лента: команда поставлена в очередь или началась сразу.
        self.record_queued(id, &command, queue_if_busy);
        let reconfigure = self.inner.reconfigure.clone();
        let view = self.inner.view.for_command(id);
        let (key, task) = self.register_turn_task()?;
        let task_handle = task.handle().clone();
        let queue = self.inner.queue.clone();
        let pending = handoff.map(|_| self.pending_input().clone());
        let timeline = self.inner.timeline.clone();
        let mode = mode.map(|(value, save)| QueuedMode {
            value,
            save,
            coordination: self.coordination(),
        });
        let suspend = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let suspend_worker = suspend.clone();
        let worker = executor.spawn(
            async move {
                let result = {
                    let mut entered_runtime = false;
                    let execution =
                        async {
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
                                if matches!(command, TurnCommand::Recover)
                                    && !suspend_worker.load(std::sync::atomic::Ordering::Acquire)
                                {
                                    state.checkpoints.set_recovery_marker(None).map_err(
                                        |error| RuntimeError::Persistence(error.to_string()),
                                    )?;
                                }
                                if let Some(attempt) = attempt {
                                    attempt.finish_turn(ExternalActionStatus::Cancelled);
                                }
                                view.publish(SessionEventKind::Cancelled, |_| {});
                                return Err(RuntimeError::Cancelled);
                            }
                            if let Err(error) = state.validate(&command) {
                                if let Some(attempt) = attempt {
                                    attempt.finish_turn(ExternalActionStatus::Failed);
                                }
                                view.publish(SessionEventKind::Failed, |_| {});
                                return Err(error);
                            }
                            entered_runtime = true;
                            let mut turn = ScopedTurn {
                                state,
                                view: &view,
                                finished: false,
                            };
                            // Лента хода: записи среды. Отказ ленты не
                            // меняет исход хода.
                            let mut tape = timeline.as_ref().map(|timeline| {
                                let mut recorder = TurnRecorder::new(timeline.clone());
                                recorder.turn_started(
                                    attempt.as_ref().map(ExternalActionAttempt::id),
                                    None,
                                );
                                recorder
                            });
                            let result = turn
                                .state
                                .run(
                                    command,
                                    &view,
                                    &token,
                                    cancellation,
                                    super::RunOptions {
                                        admission: attempt.as_ref().map(ExternalActionAttempt::id),
                                        handoff,
                                        mode,
                                        suspend: Some(&suspend_worker),
                                        reconfigure: &reconfigure,
                                        tape: tape.as_mut(),
                                    },
                                    progress,
                                )
                                .await;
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

    /// Snapshot first, then ordered events. Slow clients recover automatically.
    pub fn updates(&self) -> SessionSubscription {
        SessionSubscription {
            events: self.subscribe(),
            snapshot: self.inner.view.snapshot.subscribe(),
            revision: None,
        }
    }
}

pub struct SessionSubscription {
    events: broadcast::Receiver<SessionEvent>,
    snapshot: watch::Receiver<SessionSnapshot>,
    revision: Option<u64>,
}

impl SessionSubscription {
    pub async fn recv(&mut self) -> Option<SessionUpdate> {
        if let Some(revision) = self.revision {
            loop {
                match self.events.recv().await {
                    Ok(event) if event.revision <= revision => continue,
                    Ok(event) if event.revision == revision + 1 => {
                        self.revision = Some(event.revision);
                        return Some(SessionUpdate::Event(event));
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => break,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        }
        // Discard the buffered prefix covered by the snapshot. Subscribe first
        // so a concurrent publication is included in at least one delivery.
        self.events = self.events.resubscribe();
        let snapshot = self.snapshot.borrow().clone();
        self.revision = Some(snapshot.revision);
        Some(SessionUpdate::Snapshot(snapshot))
    }
}
