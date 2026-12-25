//! Background workers, the local team board and managed coding turns. This
//! crate answers one question: who is in the team, what is assigned, who is
//! busy, and how is a worker's result collected?
//!
//! The team never opens a session by itself. Everything a session runtime
//! provides — opening workers and preparing their setup — is declared here
//! as [`host::TeamHost`] and implemented by `agentor-runtime`; the team
//! observes and steers workers only through [`session::WorkerSession`]. A
//! [`coordination::Coordination`] view owns the board, the open workers and
//! their receipts for one runtime. Durable team state — the board, the goal
//! reference and the record of worker turns and publications — lives on the
//! owner conversation's tape in the environment ([`tape::SessionTape`]), which
//! the runtime hands to the team; nothing here reads a snapshot journal.

pub mod agents;
pub mod coordination;
pub mod effects;
pub mod host;
pub mod session;
pub mod tape;
pub mod team;
pub mod work_item;
pub mod worker_view;

pub use agents::{AgentError, AgentHandle, AgentTurn, BackgroundAgents};
pub use coordination::{
    AgentStatus, AgentSummary, AgentView, Coordination, CoordinationError, TeamState, TrackedTurn,
    WorkerCheckoutStatus, WorkerLaunch,
};
pub use effects::{
    ExternalAction, ExternalActionAttempt, ExternalActionError, ExternalActionKind,
    ExternalActionStatus, ExternalActions, WorkItemPublication,
};
pub use host::{DelegationSettings, TeamHost, WorkerBootstrap, WorkerSelection};
pub use session::{
    DelegationContext, InputKind, PendingMessage, WorkerError, WorkerSession, WorkerTurn,
};
pub use tape::{SessionTape, SharedEnvironment, TapeError};
pub use team::{LocalTeam, LocalTeamError, LocalTeamSnapshot, LocalWorkItem};
pub use work_item::{
    IsolatedOptions, IsolatedRun, IsolatedRunError, IsolatedTurnError, IsolatedWorkItemRun,
    WorkItemRunError, WorkItemSelection, run_work_item,
};
pub use worker_view::{
    RestoredEntry, RestoredTool, RestoredToolDetails, RestoredTranscript, WorkerActivity,
    WorkerTool,
};
