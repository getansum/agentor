//! Локальное состояние команды агентов: участники, личная почта и доска работ.

mod board;
mod error;
mod id;
mod team;

pub use board::{WorkGoal, WorkItem, WorkItemSpec, WorkOutcome, WorkRequirement, WorkStatus};
pub use error::TeamError;
pub use id::{AgentIdentityId, AgentInstanceId, AgentProfileId, TeamId, WorkItemId};
pub use team::{DirectMessage, MailDelivery, Member, Team, TeamSnapshot};
