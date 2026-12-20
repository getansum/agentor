use std::{
    num::NonZeroU16,
    path::{Path, PathBuf},
};

use agentor_tasks::{
    TaskHandle, TaskId, TaskInfo, TaskKind, TaskOutcome, TaskOwner, TaskRegistry, TaskSnapshot,
};

use crate::workflow_check::{self, WorkflowCheckError, WorkflowSummary};

pub type WorkflowTaskHandle = TaskHandle<WorkflowSummary, WorkflowCheckError>;
pub type WorkflowTaskSnapshot = TaskSnapshot<WorkflowSummary, WorkflowCheckError>;

const WORKFLOW_CHECK_OWNER: TaskOwner = TaskOwner::Runtime;

/// Keeps user-requested workflow checks and their outcomes in a local ID namespace.
/// Dropping the controller requests cancellation of all its unfinished checks.
pub struct WorkflowTasks {
    workspace: PathBuf,
    registry: TaskRegistry<WorkflowSummary, WorkflowCheckError>,
}

impl WorkflowTasks {
    pub fn new(workspace: &Path) -> Self {
        Self {
            workspace: workspace.to_owned(),
            registry: TaskRegistry::new([(TaskKind::Tool, NonZeroU16::MIN)]),
        }
    }

    /// Checks the requested path relative to the workspace when it is not absolute.
    /// Call from a Tokio runtime. Use the returned handle to observe progress, cancel or wait.
    /// Cancellation is cooperative: a queued check is skipped; a running file read
    /// and validation finish before cancellation is observed. A late request can
    /// race with publication of the check's result.
    pub fn start(&self, path: PathBuf) -> WorkflowTaskHandle {
        let path = self.workspace.join(path);
        let info = TaskInfo {
            initiator: "user".to_owned(),
            owner: WORKFLOW_CHECK_OWNER,
            parent: None,
            workspace: self.workspace.clone(),
            kind: TaskKind::Tool,
        };
        self.registry.spawn(info, |cancellation| async move {
            let span = agentor_diagnostics::Span::current();
            tokio::task::spawn_blocking(move || {
                span.in_scope(|| {
                    if cancellation.is_cancelled() {
                        return TaskOutcome::Cancelled;
                    }
                    let result = workflow_check::check(&path);
                    if cancellation.is_cancelled() {
                        return TaskOutcome::Cancelled;
                    }
                    match result {
                        Ok(summary) => TaskOutcome::Completed(summary),
                        Err(error) => TaskOutcome::Failed(error),
                    }
                })
            })
            .await
            .unwrap_or(TaskOutcome::Interrupted)
        })
    }

    /// Looks up an ID in this service's local namespace.
    pub fn get_local(&self, id: TaskId) -> Option<WorkflowTaskHandle> {
        self.registry.get(id)
    }

    /// Returns each check's local ID and latest snapshot, in registration order.
    pub fn list(&self) -> Vec<(TaskId, WorkflowTaskSnapshot)> {
        self.handles()
            .into_iter()
            .map(|handle| (handle.id(), handle.snapshot()))
            .collect()
    }

    pub(crate) fn handles(&self) -> Vec<WorkflowTaskHandle> {
        self.registry.list()
    }
}

impl Drop for WorkflowTasks {
    fn drop(&mut self) {
        self.registry.cancel_owner(&WORKFLOW_CHECK_OWNER);
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, io};

    use agentor_tasks::TaskStatus;

    use super::*;

    #[tokio::test]
    async fn records_success_and_file_failure_in_registration_order() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("with spaces.toml");
        fs::write(
            &path,
            "[workflow]\nname = 'example'\n[[steps]]\nid = 'one'\nagent = 'developer'\nprompt = 'check'\n",
        )?;
        let tasks = WorkflowTasks::new(dir.path());
        let valid = tasks.start(PathBuf::from("with spaces.toml"));
        let missing = tasks.start(PathBuf::from("missing.toml"));

        let outcome = valid.wait().await;
        let TaskOutcome::Completed(summary) = outcome.as_ref() else {
            panic!("expected a workflow summary, got {outcome:?}");
        };
        assert_eq!(
            summary.to_string(),
            "Workflow: \"example\"\nSteps: 1\nInitially ready: [\"one\"]"
        );
        assert!(matches!(
            missing.wait().await.as_ref(),
            TaskOutcome::Failed(WorkflowCheckError::Read { path, .. })
                if *path == dir.path().join("missing.toml")
        ));
        assert_eq!(
            tasks
                .list()
                .into_iter()
                .map(|(id, snapshot)| (id, snapshot.status))
                .collect::<Vec<_>>(),
            [
                (valid.id(), TaskStatus::Completed),
                (missing.id(), TaskStatus::Failed),
            ]
        );
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancels_a_queued_check_through_its_handle() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let tasks = WorkflowTasks::new(dir.path());
        let task = tasks.start(PathBuf::from("missing.toml"));
        let Some(handle) = tasks.get_local(task.id()) else {
            panic!("expected the registered handle");
        };

        assert!(handle.cancel());
        assert!(!handle.cancel());
        assert!(matches!(task.wait().await.as_ref(), TaskOutcome::Cancelled));
        assert_eq!(task.snapshot().status, TaskStatus::Cancelled);
        assert_eq!(task.snapshot().started_at, None);
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancels_a_queued_check_when_its_controller_is_dropped() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let tasks = WorkflowTasks::new(dir.path());
        let task = tasks.start(PathBuf::from("missing.toml"));

        // Keep the handle and drop the controller before yielding to the spawned task.
        assert_eq!(task.snapshot().status, TaskStatus::Queued);
        drop(tasks);

        assert!(matches!(task.wait().await.as_ref(), TaskOutcome::Cancelled));
        assert_eq!(task.snapshot().status, TaskStatus::Cancelled);
        assert_eq!(task.snapshot().started_at, None);
        Ok(())
    }
}
