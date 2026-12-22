//! Background workers, the local team board and managed coding turns. This
//! crate answers one question: who is in the team, what is assigned, who is
//! busy, and how is a worker's result collected?
//!
//! The team never opens a session by itself. Everything a session runtime
//! provides — opening workers and preparing their setup — is declared here
//! as [`host::TeamHost`] and implemented by `agentor-runtime`; the team
//! observes and steers workers only through [`session::WorkerSession`]. A
//! [`coordination::Coordination`] view owns the board, the open workers and
//! their receipts for one runtime.

pub mod agents;
pub mod coordination;
pub mod host;
pub mod session;
pub mod team;
pub mod work_item;
pub mod worker_view;

pub use agents::{AgentError, AgentHandle, AgentTurn, BackgroundAgents};
pub use coordination::{
    AgentStatus, AgentSummary, AgentView, Coordination, CoordinationError, TeamState, TrackedTurn,
    WorkerCheckoutStatus, WorkerLaunch,
};
pub use host::{DelegationSettings, TeamHost, WorkerBootstrap, WorkerSelection};
pub use session::{DelegationContext, WorkerError, WorkerSession, WorkerTurn};
pub use team::{LocalTeam, LocalTeamError, LocalTeamSnapshot, LocalWorkItem};
pub use work_item::{
    IsolatedOptions, IsolatedRun, IsolatedRunError, IsolatedTurnError, IsolatedWorkItemRun,
    WorkItemRunError, WorkItemSelection, run_work_item,
};
pub use worker_view::{
    RestoredEntry, RestoredTool, RestoredToolDetails, RestoredTranscript, WorkerActivity,
    WorkerTool,
};
