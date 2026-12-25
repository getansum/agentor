//! Common task queries and cancellation for one set of background services.

use std::{
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::SystemTime,
};

use agentor_core::Session;
use agentor_model::ModelProvider;
use agentor_tasks::{TaskExecution, TaskHandle, TaskId, TaskKind, TaskRegistry};
use serde_json::Value;

pub(crate) type ProcessTask = TaskHandle<Value, Value>;
pub(crate) type ProcessRegistry = Arc<agentor_tasks::TaskRegistry<Value, Value>>;
pub(crate) type TurnExecution = TaskExecution<(), ()>;

use crate::{
    background::{
        BackgroundPrompts, PromptError, PromptTaskHandle, WorkflowTaskHandle, WorkflowTasks,
    },
    compaction::{
        CompactionInstallError, CompactionStartError, CompactionTaskHandle, CompactionTasks,
    },
};

pub use agentor_tasks::{TaskInfo, TaskOutcome, TaskOwner, TaskStatus};

pub use agentor_protocol::{TaskIdentity, TaskProjection, TaskState, TaskType};

/// Process-local task identity, unique across live and dropped service instances.
/// Keep it with its originating service; it is not a persistent identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TaskKey {
    service: u64,
    task_type: TaskType,
    local_id: TaskId,
}

impl TaskKey {
    /// Stable identity used in the session event stream and recovery snapshots.
    pub fn identity(self) -> TaskIdentity {
        TaskIdentity {
            service: self.service,
            task_type: self.task_type,
            local_number: self.local_number(),
        }
    }

    pub fn task_type(self) -> TaskType {
        self.task_type
    }

    /// The number displayed by the corresponding CLI command family.
    pub fn local_number(self) -> usize {
        self.local_id.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskSummary {
    pub key: TaskKey,
    pub info: TaskInfo,
    pub status: TaskStatus,
    pub queued_at: SystemTime,
    pub started_at: Option<SystemTime>,
    pub finished_at: Option<SystemTime>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelOutcome {
    Requested,
    AlreadyFinishedOrCancelling,
    NotFound,
}

/// Shares the dispatcher's process registry and owns the other controllers.
/// Dropping the controllers requests cancellation through
/// their existing lifecycle rules. Typed handles remain usable independently.
pub struct TaskService {
    processes: ProcessRegistry,
    scope: u64,
    prompts: BackgroundPrompts,
    workflows: WorkflowTasks,
    compaction: CompactionTasks,
    turns: TaskRegistry<(), ()>,
    agent_turns: TaskRegistry<(), ()>,
    wakeups: TaskRegistry<(), ()>,
    workspace: PathBuf,
}

impl TaskService {
    /// Creates the task controllers for one workspace. Prompts and workflow
    /// checks retain their existing runtime owner; `compaction_owner` is passed
    /// through to the compaction controller.
    pub fn new(
        workspace: &Path,
        provider: Arc<dyn ModelProvider>,
        model: &str,
        compaction_owner: TaskOwner,
    ) -> Self {
        static NEXT_SCOPE: AtomicU64 = AtomicU64::new(0);
        let scope = NEXT_SCOPE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |scope| {
                scope.checked_add(1)
            })
            .unwrap_or_else(|_| panic!("task service identity space exhausted"));
        Self {
            scope,
            processes: Arc::default(),
            prompts: BackgroundPrompts::new(workspace, Arc::clone(&provider), model),
            workflows: WorkflowTasks::new(workspace),
            compaction: CompactionTasks::new(workspace, compaction_owner, provider),
            turns: TaskRegistry::default(),
            agent_turns: TaskRegistry::default(),
            wakeups: TaskRegistry::default(),
            workspace: workspace.to_owned(),
        }
    }

    pub(crate) fn register_turn(&self, owner: String, agent: bool) -> (TaskKey, TurnExecution) {
        let (kind, registry) = if agent {
            (TaskType::Agent, &self.agent_turns)
        } else {
            (TaskType::Turn, &self.turns)
        };
        let execution = registry.register(TaskInfo {
            initiator: owner.clone(),
            owner: TaskOwner::Session(owner),
            parent: None,
            workspace: self.workspace.clone(),
            kind: if agent {
                TaskKind::Agent
            } else {
                TaskKind::Generation
            },
        });
        (self.key(kind, execution.handle().id()), execution)
    }

    /// Starts tracking a session wakeup. Its driver must acknowledge cancellation and finish it.
    pub(crate) fn register_wakeup(&self, owner: String, label: String) -> (TaskKey, TurnExecution) {
        let execution = self.wakeups.register(TaskInfo {
            initiator: label,
            owner: TaskOwner::Session(owner),
            parent: None,
            workspace: self.workspace.clone(),
            kind: TaskKind::Tool,
        });
        execution.start();
        (
            self.key(TaskType::Wakeup, execution.handle().id()),
            execution,
        )
    }

    /// Starts a prompt from a Tokio runtime and returns its identity and typed handle.
    pub fn start_prompt(
        &mut self,
        prompt: &str,
    ) -> Result<(TaskKey, PromptTaskHandle), PromptError> {
        let handle = self.prompts.start(prompt)?;
        Ok((self.key(TaskType::Prompt, handle.id()), handle))
    }

    /// Starts a workflow check from a Tokio runtime, resolving relative paths from the workspace.
    pub fn start_workflow_check(&self, path: PathBuf) -> (TaskKey, WorkflowTaskHandle) {
        let handle = self.workflows.start(path);
        (self.key(TaskType::WorkflowCheck, handle.id()), handle)
    }

    /// Starts compaction from a Tokio runtime. A successful start replaces the previous slot.
    pub fn start_compaction(
        &mut self,
        session: &Session,
        count: NonZeroUsize,
    ) -> Result<(TaskKey, CompactionTaskHandle), CompactionStartError> {
        let handle = self.compaction.start(session, count)?;
        Ok((self.key(TaskType::Compaction, handle.id()), handle))
    }

    pub(crate) fn bind_processes(
        &mut self,
        processes: ProcessRegistry,
    ) -> impl Fn(TaskId) -> TaskKey + use<> {
        self.processes = processes;
        let service = self.scope;
        move |local_id| TaskKey {
            service,
            task_type: TaskType::Process,
            local_id,
        }
    }

    /// Borrows the compaction controller for explicit installation of its current result.
    pub fn compaction(&self) -> &CompactionTasks {
        &self.compaction
    }

    /// Installs the current summary only for a key issued by this service.
    /// Returns the installed snapshot, or `None` when the key is not the
    /// current compaction task.
    pub(crate) fn install_compaction(
        &self,
        session: &mut Session,
        key: TaskKey,
    ) -> Result<Option<agentor_core::CompactionSnapshot>, CompactionInstallError> {
        let Some(Task::Compaction(task)) = self.lookup(key) else {
            return Ok(None);
        };
        let snapshot = self.compaction.install_local(task.id(), session)?;
        Ok(Some(snapshot))
    }

    /// Lists prompts, then workflow checks, each in registration order, then the
    /// current compaction if present. Superseded compactions remain observable
    /// through their original handles, but no longer appear in these queries.
    pub fn list(&self) -> Vec<TaskSummary> {
        self.prompts
            .list()
            .iter()
            .map(|task| self.summarize(TaskType::Prompt, task))
            .chain(
                self.workflows
                    .handles()
                    .iter()
                    .map(|task| self.summarize(TaskType::WorkflowCheck, task)),
            )
            .chain(
                self.compaction
                    .current()
                    .map(|task| self.summarize(TaskType::Compaction, task)),
            )
            .chain(
                self.processes
                    .list()
                    .iter()
                    .map(|task| self.summarize(TaskType::Process, task)),
            )
            .chain(
                self.turns
                    .list()
                    .iter()
                    .map(|task| self.summarize(TaskType::Turn, task)),
            )
            .chain(
                self.agent_turns
                    .list()
                    .iter()
                    .map(|task| self.summarize(TaskType::Agent, task)),
            )
            .chain(
                self.wakeups
                    .list()
                    .iter()
                    .map(|task| self.summarize(TaskType::Wakeup, task)),
            )
            .collect()
    }

    /// Returns the current state, or `None` for unknown, foreign, or superseded keys.
    pub fn get(&self, key: TaskKey) -> Option<TaskSummary> {
        Some(match self.lookup(key)? {
            Task::Process(task) => self.summarize(key.task_type, &task),
            Task::Prompt(task) => self.summarize(key.task_type, &task),
            Task::WorkflowCheck(task) => self.summarize(key.task_type, &task),
            Task::Compaction(task) => self.summarize(key.task_type, task),
            Task::Unit(task) => self.summarize(key.task_type, &task),
        })
    }

    pub(crate) fn prompt(&self, key: TaskKey) -> Option<PromptTaskHandle> {
        match self.lookup(key)? {
            Task::Prompt(task) => Some(task),
            _ => None,
        }
    }

    pub(crate) fn process(&self, key: TaskKey) -> Option<ProcessTask> {
        match self.lookup(key)? {
            Task::Process(task) => Some(task),
            _ => None,
        }
    }

    pub(crate) fn workflow(&self, key: TaskKey) -> Option<WorkflowTaskHandle> {
        match self.lookup(key)? {
            Task::WorkflowCheck(task) => Some(task),
            _ => None,
        }
    }

    pub(crate) fn key_by_number(&self, task_type: TaskType, number: usize) -> Option<TaskKey> {
        let key = self.key(task_type, TaskId(number));
        self.lookup(key).map(|_| key)
    }

    /// Requests cancellation. A running task can finish before it observes the request.
    pub fn cancel(&self, key: TaskKey) -> CancelOutcome {
        let requested = match self.lookup(key) {
            Some(Task::Process(task)) => task.cancel(),
            Some(Task::Prompt(task)) => task.cancel(),
            Some(Task::WorkflowCheck(task)) => task.cancel(),
            Some(Task::Compaction(task)) => task.cancel(),
            Some(Task::Unit(task)) => task.cancel(),
            None => return CancelOutcome::NotFound,
        };
        if requested {
            CancelOutcome::Requested
        } else {
            CancelOutcome::AlreadyFinishedOrCancelling
        }
    }

    pub(crate) fn waiter(
        &self,
        key: TaskKey,
    ) -> Option<futures_util::future::BoxFuture<'static, TaskStatus>> {
        fn wait<T: Send + Sync + 'static, E: Send + Sync + 'static>(
            task: TaskHandle<T, E>,
        ) -> futures_util::future::BoxFuture<'static, TaskStatus> {
            Box::pin(async move { task.wait().await.status() })
        }
        Some(match self.lookup(key)? {
            Task::Process(task) => wait(task),
            Task::Prompt(task) => wait(task),
            Task::WorkflowCheck(task) => wait(task),
            Task::Compaction(task) => wait(task.clone()),
            Task::Unit(task) => wait(task),
        })
    }

    fn lookup(&self, key: TaskKey) -> Option<Task<'_>> {
        if key.service != self.scope {
            return None;
        }
        match key.task_type {
            TaskType::Turn => self.turns.get(key.local_id).map(Task::Unit),
            TaskType::Agent => self.agent_turns.get(key.local_id).map(Task::Unit),
            TaskType::Wakeup => self.wakeups.get(key.local_id).map(Task::Unit),
            TaskType::Process => self.processes.get(key.local_id).map(Task::Process),
            TaskType::Prompt => self.prompts.get_local(key.local_id).map(Task::Prompt),
            TaskType::WorkflowCheck => self
                .workflows
                .get_local(key.local_id)
                .map(Task::WorkflowCheck),
            TaskType::Compaction => self
                .compaction
                .current()
                .filter(|task| task.id() == key.local_id)
                .map(Task::Compaction),
        }
    }

    fn key(&self, task_type: TaskType, local_id: TaskId) -> TaskKey {
        TaskKey {
            service: self.scope,
            task_type,
            local_id,
        }
    }

    fn summarize<T, E>(&self, task_type: TaskType, task: &TaskHandle<T, E>) -> TaskSummary {
        let snapshot = task.snapshot();
        TaskSummary {
            key: self.key(task_type, task.id()),
            info: task.info().clone(),
            status: snapshot.status,
            queued_at: snapshot.queued_at,
            started_at: snapshot.started_at,
            finished_at: snapshot.finished_at,
        }
    }
}

enum Task<'a> {
    Process(ProcessTask),
    Prompt(PromptTaskHandle),
    WorkflowCheck(WorkflowTaskHandle),
    Compaction(&'a CompactionTaskHandle),
    Unit(TaskHandle<(), ()>),
}

#[cfg(test)]
mod tests {
    use agentor_model::{AssistantMessage, CancellationToken, Message, ModelRequest, ModelStream};

    use super::*;

    struct PendingProvider;

    impl ModelProvider for PendingProvider {
        fn stream(&self, _: ModelRequest, _: CancellationToken) -> ModelStream {
            Box::pin(futures_util::stream::pending())
        }
    }

    #[tokio::test]
    async fn wakeup_is_listed_and_waitable_through_cancellation() {
        let tasks = TaskService::new(
            Path::new("fixture"),
            Arc::new(PendingProvider),
            "fixture",
            TaskOwner::Runtime,
        );
        let (key, execution) = tasks.register_wakeup("session".into(), "monitor".into());
        let summary = tasks.get(key).unwrap();
        assert_eq!(key.identity().task_type, TaskType::Wakeup);
        assert_eq!(summary.status, TaskStatus::Running);
        assert_eq!(summary.info.initiator, "monitor");
        assert_eq!(summary.info.owner, TaskOwner::Session("session".into()));
        assert_eq!(summary.info.kind, TaskKind::Tool);
        assert_eq!(tasks.list(), [summary]);

        let wait = tasks.waiter(key).unwrap();
        assert_eq!(tasks.cancel(key), CancelOutcome::Requested);
        assert_eq!(tasks.get(key).unwrap().status, TaskStatus::Cancelling);
        execution.finish(TaskOutcome::Cancelled);
        assert_eq!(wait.await, TaskStatus::Cancelled);
    }

    #[tokio::test]
    async fn scopes_equal_local_numbers_by_operation_and_service() {
        let workspace = Path::new("fixture");
        let mut tasks = TaskService::new(
            workspace,
            Arc::new(PendingProvider),
            "fixture",
            TaskOwner::Runtime,
        );
        let mut other = TaskService::new(
            workspace,
            Arc::new(PendingProvider),
            "fixture",
            TaskOwner::Runtime,
        );
        let mut session = Session::new("fixture".into(), String::new(), vec![]);
        session
            .restore_history(vec![
                Message::User {
                    content: "request".into(),
                },
                Message::Assistant(AssistantMessage {
                    content: Some("reply".into()),
                    tool_calls: vec![],
                    continuation: None,
                }),
            ])
            .unwrap();

        let (prompt, _) = tasks.start_prompt("request").unwrap();
        let (workflow, _) = tasks.start_workflow_check("workflow.toml".into());
        let (compaction, handle) = tasks.start_compaction(&session, NonZeroUsize::MIN).unwrap();
        let (foreign, _) = other.start_prompt("request").unwrap();
        assert_eq!(
            [prompt, workflow, compaction, foreign].map(TaskKey::local_number),
            [0; 4]
        );
        assert_eq!(
            tasks
                .list()
                .into_iter()
                .map(|task| task.key)
                .collect::<Vec<_>>(),
            [prompt, workflow, compaction]
        );
        assert_eq!(tasks.get(foreign), None);
        assert_eq!(tasks.cancel(foreign), CancelOutcome::NotFound);
        assert_eq!(other.get(foreign).unwrap().status, TaskStatus::Queued);

        assert_eq!(tasks.cancel(compaction), CancelOutcome::Requested);
        assert_eq!(
            tasks.cancel(compaction),
            CancelOutcome::AlreadyFinishedOrCancelling
        );
        assert_eq!(handle.wait().await.status(), TaskStatus::Cancelled);
        assert_eq!(tasks.get(compaction).unwrap().status, TaskStatus::Cancelled);
        assert_eq!(tasks.get(prompt).unwrap().status, TaskStatus::Queued);
        let (replacement, _) = tasks.start_compaction(&session, NonZeroUsize::MIN).unwrap();
        assert_ne!(replacement, compaction);
        assert_eq!(tasks.get(compaction), None);
        assert_eq!(tasks.cancel(compaction), CancelOutcome::NotFound);
    }
}
