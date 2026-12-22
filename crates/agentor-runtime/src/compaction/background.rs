use std::{
    fmt,
    num::NonZeroUsize,
    path::Path,
    sync::{Arc, Mutex, PoisonError},
};

use agentor_core::{CompactionCandidate, Session, SessionError};
use agentor_model::ModelProvider;
use agentor_tasks::{TaskHandle, TaskId, TaskInfo, TaskKind, TaskOutcome, TaskOwner, TaskRegistry};
use thiserror::Error;

use super::{CompactionRequestError, SummarizeError, request_summary};

#[cfg(test)]
#[path = "background_tests.rs"]
mod tests;

pub type CompactionTaskHandle = TaskHandle<CompactionResult, CompactionRequestError>;

#[derive(Debug, Error)]
pub enum CompactionStartError {
    #[error("compaction task {0:?} is already active")]
    Busy(TaskId),
    #[error(transparent)]
    Session(#[from] SessionError),
}

#[derive(Debug, Error)]
pub enum CompactionInstallError {
    #[error("compaction task {0:?} is not the current task")]
    NotCurrent(TaskId),
    #[error("compaction task {0:?} is still active")]
    Pending(TaskId),
    #[error("compaction task {0:?} has no summary available to install")]
    NoSummary(TaskId),
    #[error(transparent)]
    Session(#[from] SessionError),
}

/// A completed request's private payload. Multiple task observers can share the
/// outcome, but only the controller can take the candidate and its summary.
pub struct CompactionResult(Mutex<Option<(CompactionCandidate, String)>>);

impl CompactionResult {
    fn take(&self) -> Option<(CompactionCandidate, String)> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl fmt::Debug for CompactionResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CompactionResult")
            .finish_non_exhaustive()
    }
}

/// Owns a background summary slot and a local task ID namespace. Only an explicit
/// start sends a request, and only an explicit installation changes the session.
/// Dropping this service requests cancellation of its current task.
pub struct CompactionTasks {
    info: TaskInfo,
    provider: Arc<dyn ModelProvider>,
    registry: TaskRegistry<CompactionResult, CompactionRequestError>,
    current: Option<CompactionTaskHandle>,
}

impl CompactionTasks {
    pub fn new(workspace: &Path, owner: TaskOwner, provider: Arc<dyn ModelProvider>) -> Self {
        Self {
            info: TaskInfo {
                initiator: "user".to_owned(),
                owner,
                parent: None,
                workspace: workspace.to_owned(),
                kind: TaskKind::Generation,
            },
            provider,
            registry: TaskRegistry::default(),
            current: None,
        }
    }

    /// Call from a Tokio runtime. Captures the completed prefix and model before
    /// spawning. A new accepted start replaces any prior completed result.
    pub fn start(
        &mut self,
        session: &Session,
        count: NonZeroUsize,
    ) -> Result<CompactionTaskHandle, CompactionStartError> {
        let previous = match &self.current {
            Some(task) => Some(
                task.snapshot()
                    .outcome
                    .ok_or_else(|| CompactionStartError::Busy(task.id()))?,
            ),
            None => None,
        };
        let candidate = session.prepare_compaction(count.get())?;
        let model = session.model().to_owned();
        let window = session.model_context_window();
        let provider = Arc::clone(&self.provider);
        let task = self
            .registry
            .spawn(self.info.clone(), move |cancellation| async move {
                match request_summary(provider.as_ref(), &model, &candidate, window, &cancellation)
                    .await
                {
                    _ if cancellation.is_cancelled() => TaskOutcome::Cancelled,
                    Ok(text) => TaskOutcome::Completed(CompactionResult(Mutex::new(Some((
                        candidate, text,
                    ))))),
                    Err(CompactionRequestError::Summary(SummarizeError::Cancelled)) => {
                        TaskOutcome::Cancelled
                    }
                    Err(error) => TaskOutcome::Failed(error),
                }
            });
        // The registry retains task observations; release history and text from
        // superseded requests even if a handle to that outcome is still alive.
        if let Some(TaskOutcome::Completed(result)) = previous.as_deref() {
            drop(result.take());
        }
        self.current = Some(task.clone());
        Ok(task)
    }

    /// Latest task, including after it finishes. Use its handle to subscribe to
    /// progress, request cancellation, take a snapshot, or wait for the outcome.
    pub fn current(&self) -> Option<&CompactionTaskHandle> {
        self.current.as_ref()
    }

    /// Installs the current result identified by an ID local to this service.
    /// Consumes the result once, even if the session rejects it as stale or over
    /// budget. Session owns validation and leaves its previous summary unchanged
    /// on rejection.
    pub fn install_local(
        &self,
        id: TaskId,
        session: &mut Session,
    ) -> Result<agentor_core::CompactionSnapshot, CompactionInstallError> {
        let task = self
            .current()
            .filter(|task| task.id() == id)
            .ok_or(CompactionInstallError::NotCurrent(id))?;
        let outcome = task
            .snapshot()
            .outcome
            .ok_or(CompactionInstallError::Pending(id))?;
        let TaskOutcome::Completed(result) = outcome.as_ref() else {
            return Err(CompactionInstallError::NoSummary(id));
        };
        let (candidate, text) = result.take().ok_or(CompactionInstallError::NoSummary(id))?;
        session
            .install_compaction(candidate, text)
            .map_err(CompactionInstallError::from)
    }
}

impl Drop for CompactionTasks {
    fn drop(&mut self) {
        if let Some(task) = &self.current {
            task.cancel();
        }
    }
}
