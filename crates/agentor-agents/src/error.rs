use std::fmt;

use crate::{AgentInstanceId, WorkItemId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeamError {
    Unavailable,
    Persistence,
    StaleWorkItem(WorkItemId),
    MemberExists(AgentInstanceId),
    UnknownMember(AgentInstanceId),
    NotCoordinator(AgentInstanceId),
    WorkItemExists(WorkItemId),
    UnknownWorkItem(WorkItemId),
    UnknownDependency {
        item: WorkItemId,
        dependency: WorkItemId,
    },
    Blocked {
        item: WorkItemId,
        dependency: WorkItemId,
    },
    WorkItemUnavailable(WorkItemId),
    WrongRequirement(WorkItemId),
    MissingResearch(WorkItemId),
    SelfReview(WorkItemId),
    ReviewRequired(WorkItemId),
    NotAssignee {
        item: WorkItemId,
        member: AgentInstanceId,
    },
}

impl fmt::Display for TeamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleWorkItem(id) => write!(
                f,
                "work item {:?} belongs to a different goal revision",
                id.0
            ),
            Self::Unavailable => write!(f, "team state is unavailable"),
            Self::Persistence => write!(
                f,
                "team state could not be saved; reopen the session if another client changed it"
            ),
            Self::MemberExists(id) => write!(f, "member {:?} already exists", id.0),
            Self::UnknownMember(id) => write!(f, "unknown member {:?}", id.0),
            Self::NotCoordinator(id) => write!(f, "member {:?} is not the coordinator", id.0),
            Self::WorkItemExists(id) => write!(f, "work item {:?} already exists", id.0),
            Self::UnknownWorkItem(id) => write!(f, "unknown work item {:?}", id.0),
            Self::UnknownDependency { item, dependency } => {
                write!(
                    f,
                    "work item {:?} has unknown dependency {:?}",
                    item.0, dependency.0
                )
            }
            Self::Blocked { item, dependency } => {
                write!(f, "work item {:?} is blocked by {:?}", item.0, dependency.0)
            }
            Self::WrongRequirement(id) => write!(
                f,
                "work item {:?} requires a different workflow: use agent_start with item and paths, agent_publish and agent_accept for implementation; claim and submit research for coordinator review",
                id.0
            ),
            Self::MissingResearch(id) => write!(
                f,
                "submit findings or source references in artifacts for research {:?}",
                id.0
            ),
            Self::SelfReview(id) => write!(
                f,
                "research {:?} requires an independent submitter; delegate it to a different team member",
                id.0
            ),
            Self::ReviewRequired(id) => write!(
                f,
                "read the submitted artifacts for {:?} via team_board before accepting",
                id.0
            ),
            Self::WorkItemUnavailable(id) => {
                write!(f, "work item {:?} is not in the required state", id.0)
            }
            Self::NotAssignee { item, member } => {
                write!(
                    f,
                    "member {:?} cannot finish work item {:?}",
                    member.0, item.0
                )
            }
        }
    }
}

impl std::error::Error for TeamError {}
