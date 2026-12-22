//! Project controller observations without retaining the runtime or task service.

use agentor_tasks::{TaskHandle, TaskStatus};

use super::{SessionEventKind, TaskKey, View};
use crate::journal::{ExternalActionAttempt, ExternalActionStatus};
use crate::runtime::WirePayload;
use crate::tasks::{TaskProjection, TaskState};

/// Вид записи ленты для проводного имени из фиксированного каталога.
fn kind_wire(name: &str) -> agentor_storage::RecordKind {
    agentor_storage::RecordKind::new(name)
        .map_err(|error| panic!("fixed timeline kind {name}: {error}"))
        .unwrap_or_else(|_| unreachable!())
}

/// Only send bounded status metadata; output stays available via process_output.
pub(super) fn process_context(registry: &crate::tasks::ProcessRegistry) -> Vec<String> {
    let mut tasks: Vec<_> = registry
        .list()
        .into_iter()
        .map(|handle| (handle.id().0, handle.snapshot()))
        .collect();
    // Registration order would hide a long-running command finishing after
    // several short ones. Keep recent completions first, then live processes.
    tasks.sort_by_key(|(_, snapshot)| std::cmp::Reverse(snapshot.finished_at));
    let mut finished = 0;
    let mut rows = Vec::new();
    for (id, snapshot) in tasks {
        if snapshot.outcome.is_some() {
            finished += 1;
            if finished > 6 {
                continue;
            }
        }
        rows.push(crate::process::process_summary(id, &snapshot).to_string());
    }
    rows.chunks(6).map(|chunk| format!(
        "Background processes: recent completions and active tasks (do not poll; process_wait when blocked, process_output for details): [{}]",
        chunk.join(", ")
    )).collect()
}

#[cfg(test)]
#[tokio::test]
async fn process_background_recent_finishes_include_late_first_task_without_output() {
    use agentor_tasks::{TaskInfo, TaskKind, TaskOutcome, TaskOwner, TaskRegistry};
    use serde_json::json;
    let tasks: crate::tasks::ProcessRegistry = std::sync::Arc::new(TaskRegistry::new([]));
    let info = || TaskInfo {
        initiator: "private script".into(),
        owner: TaskOwner::Session("model".into()),
        parent: None,
        workspace: Default::default(),
        kind: TaskKind::Process,
    };
    let (send, receive) = tokio::sync::oneshot::channel();
    let first = tasks.spawn(info(), |_| async move {
        receive.await.unwrap();
        TaskOutcome::Failed(json!({"status":"exited","exit_code":7,"success":false,"stderr":"private data","diagnostics":{"attempt_id":42}}))
    });
    for _ in 0..6 {
        tasks
            .spawn(info(), |_| async {
                TaskOutcome::Completed(json!({"exit_code":0}))
            })
            .wait()
            .await;
    }
    send.send(()).unwrap();
    first.wait().await;
    let notes = process_context(&tasks);
    assert_eq!(notes.len(), 1);
    assert!(notes[0].contains("\"exit_code\":7"));
    assert!(notes[0].contains("\"attempt_id\":42"));
    assert!(!notes[0].contains("private"));
}

fn wire_task_status(status: TaskState) -> agentor_protocol::TaskState {
    match status {
        TaskState::Queued => agentor_protocol::TaskState::Queued,
        TaskState::Running => agentor_protocol::TaskState::Running,
        TaskState::Cancelling => agentor_protocol::TaskState::Cancelling,
        TaskState::Completed => agentor_protocol::TaskState::Completed,
        TaskState::Failed => agentor_protocol::TaskState::Failed,
        TaskState::Cancelled => agentor_protocol::TaskState::Cancelled,
        TaskState::Interrupted => agentor_protocol::TaskState::Interrupted,
    }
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
                if key.task_type() == crate::tasks::TaskType::Wakeup
                    && snapshot.status == TaskStatus::Cancelling
                {
                    view.wakes.cancel_key(key);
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
        // Лента: прерывание выделяется отдельной записью — после перезапуска
        // процессы не живут, задача в состоянии Interrupted не возобновляется.
        // Состояние задач сохраняется в той же транзакции, где обновляется
        // снимок: клиент и лента видят один состав.
        let interrupted = status == TaskState::Interrupted;
        self.publish_if(
            SessionEventKind::TaskUpdated(agentor_protocol::TaskProjection {
                id: task.id,
                status: wire_task_status(status),
            }),
            |snapshot| {
                let advances = if let Some(previous) = snapshot
                    .tasks
                    .iter_mut()
                    .rev()
                    .find(|item| item.id == task.id)
                {
                    let advances = match previous.status {
                        TaskState::Queued => status != TaskState::Queued,
                        TaskState::Running => {
                            status == TaskState::Cancelling || status.is_terminal()
                        }
                        TaskState::Cancelling => status.is_terminal(),
                        _ => false,
                    };
                    if advances {
                        *previous = agentor_protocol::TaskProjection {
                            id: task.id,
                            status: wire_task_status(status),
                        };
                    }
                    advances
                } else {
                    snapshot.tasks.push(agentor_protocol::TaskProjection {
                        id: task.id,
                        status: wire_task_status(status),
                    });
                    true
                };
                if advances && let Some(timeline) = &self.timeline {
                    if interrupted {
                        timeline.append(
                            kind_wire("task_interrupted"),
                            WirePayload::Tasks(agentor_protocol::TasksPayload::Interrupted(
                                agentor_protocol::TaskInterrupted {
                                    task: agentor_protocol::TaskProjection {
                                        id: task.id,
                                        status: wire_task_status(status),
                                    },
                                },
                            )),
                        );
                    }
                    let tasks = snapshot.tasks.clone();
                    timeline.put_state(
                        "tasks",
                        None,
                        None,
                        WirePayload::Tasks(agentor_protocol::TasksPayload::Saved(
                            agentor_protocol::TasksSaved { tasks },
                        )),
                    );
                }
                advances
            },
        );
    }
}
