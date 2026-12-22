//! One live subscription per session. The client drives wait_wakeup in its idle
//! select; no detached task owns the session or can outlive its event loop.
use super::*;
use crate::tools::WakeTrigger;
use agentor_tasks::TaskStatus;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use tokio::time::{Instant, sleep_until};

const MAX_CHAIN: u8 = 8;

pub(super) enum TurnCommand {
    Client(SessionCommand),
    Recoverable(SessionCommand),
    Recover,
    Wake(Arc<Wake>),
}

pub(super) struct Wake {
    trigger: WakeTrigger,
    key: TaskKey,
    handle: agentor_tasks::TaskHandle<(), ()>,
    execution: Mutex<Option<crate::tasks::TurnExecution>>,
    pub(super) assigned: bool,
    goal: Option<(u64, u64)>,
    origin: CancellationToken,
}

fn active_goal(session: &Session) -> Option<(u64, u64)> {
    session
        .goal()
        .filter(|g| g.status() == goal::GoalStatus::Active)
        .map(|g| (g.id().0, g.revision().0))
}

impl Wake {
    pub(super) fn notice(&self) -> String {
        use serde_json::json;
        let id = self.id();
        match &self.trigger {
            WakeTrigger::Process(task) => {
                json!({"event":"process_finished","wake_id":id,"process_id":id,
                "process":crate::process::process_summary(task.id().0,&task.snapshot())})
            }
            WakeTrigger::Monitor { task, matched, .. } => {
                let stream = *matched.borrow();
                json!({"event":if stream.is_some() {"output_matched"} else {"process_finished"},
                    "wake_id":id,"process_id":task.id().0,"matched":stream.is_some(),"stream":stream})
            }
            WakeTrigger::Timer { seconds, .. } => {
                json!({"event":"timer_elapsed","wake_id":id,"seconds":seconds})
            }
            WakeTrigger::Agent { agent, turn, .. } => json!({"event":"agent_finished","wake_id":id,
                "agent_id":agent.0,"command_id":turn.id,"next":"agent_status"}),
        }
        .to_string()
    }

    fn id(&self) -> u64 {
        match &self.trigger {
            WakeTrigger::Process(task) => task.id().0 as u64,
            WakeTrigger::Monitor { id, .. }
            | WakeTrigger::Timer { id, .. }
            | WakeTrigger::Agent { id, .. } => *id,
        }
    }

    async fn wait(&self) {
        match &self.trigger {
            WakeTrigger::Process(task) => {
                task.wait().await;
            }
            WakeTrigger::Monitor { task, matched, .. } => {
                let mut rx = matched.clone();
                tokio::select! {
                    _ = task.wait() => (),
                    _ = rx.wait_for(Option::is_some) => (),
                }
            }
            WakeTrigger::Timer { deadline, .. } => sleep_until(*deadline).await,
            WakeTrigger::Agent { turn, .. } => {
                let _ = turn.done.clone().await;
            }
        }
    }

    // Called under FIFO admission: never drive a worker's checkpoint future here.
    fn ready(&self) -> bool {
        match &self.trigger {
            WakeTrigger::Monitor { matched, .. } if matched.borrow().is_some() => true,
            WakeTrigger::Process(task) | WakeTrigger::Monitor { task, .. } => matches!(
                task.snapshot().status,
                TaskStatus::Completed | TaskStatus::Failed
            ),
            WakeTrigger::Timer { deadline, .. } => Instant::now() >= *deadline,
            WakeTrigger::Agent { turn, .. } => turn.done.peek().is_some(),
        }
    }

    fn cancelled(&self) -> bool {
        self.origin.is_cancelled()
            || self.handle.snapshot().status != TaskStatus::Running
            || match &self.trigger {
                WakeTrigger::Process(task) | WakeTrigger::Monitor { task, .. } => matches!(
                    task.snapshot().status,
                    TaskStatus::Cancelled | TaskStatus::Interrupted | TaskStatus::Cancelling
                ),
                WakeTrigger::Agent { turn, .. } => {
                    matches!(
                        turn.done.peek(),
                        Some(Err(error)) if matches!(
                            error.downcast_ref::<agentor_team::WorkerError>(),
                            Some(agentor_team::WorkerError::Cancelled)
                        )
                    )
                }
                WakeTrigger::Timer { .. } => false,
            }
    }
}

#[derive(Clone, Default)]
pub(super) struct WakeRegistry {
    enabled: Arc<AtomicBool>,
    used: Arc<AtomicU8>,
    pending: watch::Sender<Option<Arc<Wake>>>,
}

impl WakeRegistry {
    pub(super) fn user_turn(&self) {
        if self.pending.borrow().is_none() {
            self.used.store(0, Ordering::Relaxed);
        }
    }

    pub(super) fn allowed(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
            && self.used.load(Ordering::Relaxed) < MAX_CHAIN
            && self.pending.borrow().is_none()
    }

    // Called only after the tool round is durable. TaskHandle retains the outcome
    // even if the process finished between tool execution and this commit.
    pub(super) fn arm(
        &self,
        subscription: (WakeTrigger, String),
        context: (&View, &TaskService),
        session: &Session,
        assigned: bool,
        token: &CancellationToken,
    ) {
        let (trigger, reason) = subscription;
        let (view, tasks) = context;
        let title = match &trigger {
            WakeTrigger::Process(task) => format!("Wait for process #{}", task.id().0),
            WakeTrigger::Monitor { task, .. } => format!("Monitor process #{}", task.id().0),
            WakeTrigger::Agent { agent, .. } => format!("Wait for agent {}", agent.0),
            WakeTrigger::Timer { seconds, .. } => format!("Timer {seconds}s"),
        };
        let owner = {
            let s = view.snapshot.borrow();
            s.session_id
                .clone()
                .unwrap_or_else(|| format!("instance {}", s.instance_id.0))
        };
        let (key, execution) = tasks.register_wakeup(owner, format!("{title} · {reason}"));
        let handle = execution.handle().clone();
        let wake = Wake {
            key,
            handle: handle.clone(),
            execution: Mutex::new(Some(execution)),
            trigger,
            assigned,
            goal: active_goal(session),
            origin: token.clone(),
        };
        let wake = Arc::new(wake);
        self.pending.send_replace(Some(wake.clone()));
        view.monitor_task((key, handle), None);
        if wake.cancelled() {
            self.discard(&wake);
        }
    }

    pub(super) fn cancel_key(&self, key: TaskKey) {
        let current = self.pending.borrow().clone();
        if let Some(wake) = current.filter(|w| w.key == key) {
            self.discard(&wake);
        }
    }

    fn discard(&self, wake: &Arc<Wake>) -> bool {
        self.remove(wake, false)
    }

    fn remove(&self, wake: &Arc<Wake>, claim: bool) -> bool {
        let removed = self.pending.send_if_modified(|slot| {
            if slot.as_ref().is_some_and(|w| Arc::ptr_eq(w, wake)) {
                *slot = None;
                true
            } else {
                false
            }
        });
        if !removed {
            return false;
        }
        let completed = claim && !wake.cancelled();
        if let Some(execution) = wake
            .execution
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            execution.finish(if completed {
                crate::tasks::TaskOutcome::Completed(())
            } else {
                crate::tasks::TaskOutcome::Cancelled
            });
        }
        !claim || completed
    }

    // Called under FIFO admission with exclusive access to the live session.
    pub(super) fn claim(
        &self,
        wake: &Arc<Wake>,
        session: &Session,
        input: &crate::PendingInput,
    ) -> Result<(), RuntimeError> {
        if wake.cancelled() || wake.goal != active_goal(session) {
            self.discard(wake);
            return Err(RuntimeError::Cancelled);
        }
        if !wake.ready() || !input_clear(input) {
            return Err(RuntimeError::Busy);
        }
        if !self.remove(wake, true) {
            return Err(RuntimeError::Cancelled);
        }
        self.used.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

fn input_clear(input: &crate::PendingInput) -> bool {
    let (paused, items) = input.snapshot();
    !paused && items.is_empty() && input.question().is_none()
}

impl SessionHandle {
    /// Opt in only when an interactive owner drives `wait_wakeup` while idle.
    pub fn enable_wakeup(&self) -> Result<(), RuntimeError> {
        self.with_idle(|state| {
            state.dispatcher.enable_yield(&mut state.session)?;
            self.inner.view.wakes.enabled.store(true, Ordering::Relaxed);
            Ok(())
        })
    }

    pub fn pending_wakeup(&self) -> Option<u64> {
        let registry = &self.inner.view.wakes;
        let wake = registry.pending.borrow().clone()?;
        if wake.cancelled() {
            registry.discard(&wake);
            return None;
        }
        Some(wake.id())
    }

    /// Withdraw only the subscription; a running command has its own receipt.
    pub fn cancel_wakeup(&self) -> bool {
        let pending = self.inner.view.wakes.pending.borrow().clone();
        pending.is_some_and(|wake| {
            wake.handle.cancel();
            self.inner.view.wakes.discard(&wake);
            true
        })
    }

    /// Cancel-safe. Readiness does not consume the event: only successful FIFO
    /// admission can claim it, so user input can win a simultaneous select.
    /// Also returns when the subscription goes away; recheck pending_wakeup.
    pub async fn wait_wakeup(&self) {
        let view = &self.inner.view;
        let mut pending = view.wakes.pending.subscribe();
        let mut snapshots = view.snapshot.subscribe();
        let mut goals = view.goal.subscribe();
        let mut input = view.input.subscribe();
        loop {
            let wake = pending.borrow_and_update().clone();
            let Some(wake) = wake else {
                return;
            };
            let goal = goals
                .borrow_and_update()
                .as_ref()
                .filter(|g| g.status == goal::GoalStatus::Active)
                .map(|g| (g.id.0, g.revision.0));
            if wake.cancelled() || goal != wake.goal {
                view.wakes.discard(&wake);
                return;
            }
            let idle = matches!(snapshots.borrow_and_update().phase, SessionPhase::Idle)
                && input_clear(&view.input);
            tokio::select! {
                biased;
                _ = pending.changed() => (),
                _ = goals.changed() => (),
                _ = input.changed() => (),
                _ = snapshots.changed() => (),
                _ = wake.origin.cancelled() => (),
                _ = wake.wait(), if idle => if !wake.cancelled() { return; },
            }
        }
    }

    pub fn try_submit_wakeup(&self) -> Result<RunningTurn, RuntimeError> {
        self.try_submit_wakeup_with_progress(|_| Ok(()))
    }

    pub fn try_submit_wakeup_with_progress(
        &self,
        progress: impl for<'a> FnMut(Progress<'a>) -> io::Result<()> + Send + 'static,
    ) -> Result<RunningTurn, RuntimeError> {
        let wake = self
            .inner
            .view
            .wakes
            .pending
            .borrow()
            .clone()
            .ok_or(RuntimeError::Cancelled)?;
        self.enqueue(
            TurnCommand::Wake(wake),
            false,
            CancelRecovery::Abort,
            (None, None),
            progress,
        )
    }
}
