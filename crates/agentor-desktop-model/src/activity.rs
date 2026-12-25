//! What surrounds a transcript: the goal, the queue and the work in progress.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Goal {
    pub outcome: String,
    pub status: GoalStatus,
    pub criteria: Vec<(String, CriterionStatus)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CriterionStatus {
    Pending,
    InProgress,
    Verified,
    Failed,
    Blocked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoalStatus {
    Active,
    Completed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Running,
    Done,
    Failed,
    Stopped,
    Info,
    Queued,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueId {
    Input(u64),
    FollowUp(u64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedMessage {
    pub id: QueueId,
    pub text: String,
    pub images: usize,
}

/// Work shown after the transcript. It comes from the client, not from records.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Activity {
    pub queued: Vec<QueuedMessage>,
    pub working: bool,
    pub waiting_permission: bool,
    pub agents: crate::agents::Props,
}
