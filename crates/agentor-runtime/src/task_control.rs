//! Session-scoped task observation. Waits retain handles without locking the session.

use std::sync::Arc;

use agentor_tasks::{TaskId, wait_all, wait_any};

use crate::{
    RuntimeError, SessionHandle,
    background::PromptError,
    compaction::{CompactionInstallError, CompactionRequestError, CompactionResult},
    tasks::{TaskKey, TaskOutcome, TaskStatus, TaskType},
    workflow_check::{WorkflowCheckError, WorkflowSummary},
};

pub type WorkflowOutcome = TaskOutcome<WorkflowSummary, WorkflowCheckError>;
pub type PromptOutcome = TaskOutcome<Box<str>, PromptError>;
type CompactionOutcome = TaskOutcome<CompactionResult, CompactionRequestError>;

#[derive(Clone, Copy, Debug)]
pub enum WaitFor {
    Any,
    All,
}

pub struct WorkflowCompletion {
    pub number: usize,
    pub outcome: Arc<WorkflowOutcome>,
}

/// Status and failure details only; reading these never consumes a summary.
pub struct CompactionStatus {
    pub number: usize,
    pub status: TaskStatus,
    outcome: Option<Arc<CompactionOutcome>>,
}

impl CompactionStatus {
    pub fn error(&self) -> Option<&CompactionRequestError> {
        match self.outcome.as_deref() {
            Some(TaskOutcome::Failed(error)) => Some(error),
            _ => None,
        }
    }
}

impl SessionHandle {
    /// Wait for mixed task families without consuming outputs. All keys are checked
    /// before waiting; cancelling this future does not cancel the work.
    pub async fn wait_tasks(
        &self,
        keys: &[TaskKey],
        wait: WaitFor,
    ) -> Result<Option<Vec<(TaskKey, TaskStatus)>>, RuntimeError> {
        Self::wait_session_tasks(std::slice::from_ref(self), keys, wait).await
    }

    /// Suspend recoverable turns and cancel other tasks of the conversations and
    /// their workers. Allow bounded time to save outcomes; a timeout does not
    /// assert that work stopped.
    pub async fn shutdown_tasks(
        sessions: &[Self],
        grace: std::time::Duration,
    ) -> Result<(), RuntimeError> {
        let mut waits = Vec::new();
        for owner in sessions.iter().flat_map(|session| {
            std::iter::once(session.clone())
                .chain(crate::team_host::worker_handles(&session.coordination()))
        }) {
            owner.keep_turn_checkpoints_on_shutdown();
            owner.with_tasks(|tasks| {
                for task in tasks
                    .list()
                    .into_iter()
                    .filter(|task| task.finished_at.is_none())
                {
                    if let Some(wait) = tasks.waiter(task.key) {
                        tasks.cancel(task.key);
                        waits.push(wait);
                    }
                }
                Ok(())
            })?;
        }
        if tokio::time::timeout(grace, futures_util::future::join_all(waits))
            .await
            .is_err()
        {
            agentor_diagnostics::warn!(event = "task_shutdown_timed_out");
        }
        Ok(())
    }

    /// Wait across the explicitly supplied conversations and their workers.
    pub async fn wait_session_tasks(
        sessions: &[Self],
        keys: &[TaskKey],
        wait: WaitFor,
    ) -> Result<Option<Vec<(TaskKey, TaskStatus)>>, RuntimeError> {
        use futures_util::{
            future::join_all,
            stream::{FuturesUnordered, StreamExt},
        };
        let owners: Vec<_> = sessions
            .iter()
            .flat_map(|session| {
                std::iter::once(session.clone())
                    .chain(crate::team_host::worker_handles(&session.coordination()))
            })
            .collect();
        let mut waits = Vec::with_capacity(keys.len());
        for &key in keys {
            let mut waiter = None;
            for owner in &owners {
                if let Some(found) = owner.with_tasks(|tasks| Ok(tasks.waiter(key)))? {
                    waiter = Some(found);
                    break;
                }
            }
            let Some(waiter) = waiter else {
                return Ok(None);
            };
            waits.push(async move { (key, waiter.await) });
        }
        Ok(Some(match wait {
            WaitFor::All => join_all(waits).await,
            WaitFor::Any => waits
                .into_iter()
                .collect::<FuturesUnordered<_>>()
                .next()
                .await
                .into_iter()
                .collect(),
        }))
    }

    /// Returns `None` for a foreign or non-prompt key.
    pub async fn wait_prompt(
        &self,
        key: TaskKey,
    ) -> Result<Option<Arc<PromptOutcome>>, RuntimeError> {
        let Some(task) = self.prompt_task(key)? else {
            return Ok(None);
        };
        Ok(Some(task.wait().await))
    }

    /// Validate all keys before waiting. `None` means an unknown or non-workflow key.
    /// Waiting for all preserves input order and duplicates. Empty input returns no results.
    pub async fn wait_workflows(
        &self,
        keys: &[TaskKey],
        wait: WaitFor,
    ) -> Result<Option<Vec<WorkflowCompletion>>, RuntimeError> {
        let mut handles = Vec::with_capacity(keys.len());
        for &key in keys {
            let Some(task) = self.workflow_task(key)? else {
                return Ok(None);
            };
            handles.push(task);
        }
        Ok(Some(match wait {
            WaitFor::All => keys
                .iter()
                .map(|key| key.local_number())
                .zip(wait_all(&handles).await)
                .map(|(number, outcome)| WorkflowCompletion { number, outcome })
                .collect(),
            WaitFor::Any => wait_any(&handles)
                .await
                .into_iter()
                .map(|(id, outcome)| WorkflowCompletion {
                    number: id.0,
                    outcome,
                })
                .collect(),
        }))
    }

    pub fn compaction_status(&self) -> Result<Option<CompactionStatus>, RuntimeError> {
        Ok(self.current_compaction()?.map(|task| {
            let snapshot = task.snapshot();
            CompactionStatus {
                number: task.id().0,
                status: snapshot.status,
                outcome: snapshot.outcome,
            }
        }))
    }

    /// Wait for the specified current compaction, even if later replaced.
    pub async fn wait_compaction(
        &self,
        number: usize,
    ) -> Result<Option<CompactionStatus>, RuntimeError> {
        let Some(task) = self
            .current_compaction()?
            .filter(|task| task.id().0 == number)
        else {
            return Ok(None);
        };
        let outcome = task.wait().await;
        Ok(Some(CompactionStatus {
            number,
            status: outcome.status(),
            outcome: Some(outcome),
        }))
    }

    /// Reject stale numbers, including replacement between lookup and installation.
    pub fn install_compaction_number(&self, number: usize) -> Result<(), RuntimeError> {
        if let Some(key) = self.task_key(TaskType::Compaction, number)?
            && self.install_compaction(key)?.is_some()
        {
            return Ok(());
        }
        Err(CompactionInstallError::NotCurrent(TaskId(number)).into())
    }
}
