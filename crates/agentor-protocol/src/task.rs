use serde::{Deserialize, Serialize};

/// Operation family. Local numbers can coincide across families and services.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskType {
    Process,
    Prompt,
    WorkflowCheck,
    Compaction,
    Turn,
    Agent,
    Wakeup,
}

/// Process-local identity of a background task, stable across client reconnects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TaskIdentity {
    pub service: u64,
    pub task_type: TaskType,
    pub local_number: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Queued,
    Running,
    Cancelling,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl TaskState {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Queued | Self::Running | Self::Cancelling)
    }
}

/// Session events and recovery snapshots intentionally omit task inputs and results.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskProjection {
    pub id: TaskIdentity,
    pub status: TaskState,
}
