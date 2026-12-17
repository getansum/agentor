//! Project controller observations without retaining the runtime or task service.

use agentor_tasks::{TaskHandle, TaskStatus};

use super::{SessionEventKind, TaskKey, View};
use crate::journal::{ExternalActionAttempt, ExternalActionStatus};
use crate::tasks::{TaskProjection, TaskState};

/// Only send bounded status metadata; output stays available via process_output.
pub(super) fn process_context(registry: &crate::tasks::ProcessRegistry) -> Vec<String> {
    use agentor_tasks::TaskOutcome;
    let mut rows = Vec::new();
    let mut finished = 0;
    for handle in registry.list().into_iter().rev() {
        let snapshot = handle.snapshot();
        if snapshot.outcome.is_some() {
            finished += 1;
            if finished > 6 {
                continue;
            }
        }
        let code = match snapshot.outcome.as_deref() {
            Some(TaskOutcome::Completed(data) | TaskOutcome::Failed(data)) => {
                data["exit_code"].as_i64()
            }
            _ => None,
        };
        let suffix = code.map_or_else(String::new, |n| format!(" exit={n}"));
        rows.push(format!("#{} {:?}{suffix}", handle.id().0, snapshot.status));
    }
    if rows.is_empty() {
        return Vec::new();
    }
    vec![format!(
        "Current background processes and recent exits (no polling; process_wait when blocked, process_output for details): {}",
        rows.join(", ")
    )]
}

impl View {
    /// Publish acceptance before returning a handle. Only the subscription and
    /// the projection live in the monitor, so dropping the owner still cancels work.
    pub(super) fn monitor_task<T, E>(
        &self,
        (key, handle): (TaskKey, TaskHandle<T, E>),
        mut attempt: Option<ExternalActionAttempt>,
    ) -> (TaskKey, TaskHandle<T, E>)
    where
        T: Send + Sync + 'static,
        E: Send + Sync + 'static,
    {
        let mut changes = handle.subscribe();
        self.task_transition(key, TaskState::Queued);
        let view = self.clone();
        tokio::spawn(async move {
            while let Some(snapshot) = changes.next().await {
                let terminal = match snapshot.status {
                    TaskStatus::Completed => Some(ExternalActionStatus::Completed),
                    TaskStatus::Failed => Some(ExternalActionStatus::Failed),
                    TaskStatus::Cancelled => Some(ExternalActionStatus::Cancelled),
                    _ => None,
                };
                if let Some(status) = terminal
                    && let Some(attempt) = attempt.take()
                {
                    attempt.finish_turn(status);
                }
                view.observe_task(key, snapshot.status, snapshot.started_at.is_some());
            }
        });
        (key, handle)
    }

    pub(super) fn observe_task(&self, key: TaskKey, status: TaskStatus, started: bool) {
        // A watch subscription can coalesce start and finish. A queued cancellation
        // never acquired a start timestamp and must not appear to have run.
        if started && status != TaskStatus::Running {
            self.task_transition(key, TaskState::Running);
        }
        let status = match status {
            TaskStatus::Queued => TaskState::Queued,
            TaskStatus::Running => TaskState::Running,
            TaskStatus::Cancelling => TaskState::Cancelling,
            TaskStatus::Completed => TaskState::Completed,
            TaskStatus::Failed => TaskState::Failed,
            TaskStatus::Cancelled => TaskState::Cancelled,
            TaskStatus::Interrupted => TaskState::Interrupted,
        };
        self.task_transition(key, status);
    }

    fn task_transition(&self, key: TaskKey, status: TaskState) {
        let task = TaskProjection {
            id: key.identity(),
            status,
        };
        self.publish_if(SessionEventKind::TaskUpdated(task), |snapshot| {
            // A synchronous cancellation can overtake the subscription. Compare
            // and commit under the same lock used for revision assignment.
            if let Some(previous) = snapshot
                .tasks
                .iter_mut()
                .rev()
                .find(|item| item.id == task.id)
            {
                let advances = match previous.status {
                    TaskState::Queued => status != TaskState::Queued,
                    TaskState::Running => status == TaskState::Cancelling || status.is_terminal(),
                    TaskState::Cancelling => status.is_terminal(),
                    _ => false,
                };
                if !advances {
                    return false;
                }
                *previous = task;
            } else {
                snapshot.tasks.push(task);
            }
            true
        });
    }
}
