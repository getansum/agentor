use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::{AgentInstanceId, TeamError, WorkItemId};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkItemSpec {
    pub id: WorkItemId,
    pub expected_result: String,
    pub dependencies: BTreeSet<WorkItemId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkStatus {
    Open,
    Assigned(AgentInstanceId),
    Completed(AgentInstanceId),
    Failed(AgentInstanceId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkOutcome {
    Completed,
    Failed,
}

/// Goal ID and revision in the owning conversation's namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkGoal {
    pub id: u64,
    pub revision: u64,
}

/// Снимок пункта. Его изменение не влияет на доску.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkItem {
    pub spec: WorkItemSpec,
    pub status: WorkStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<WorkGoal>,
    /// Ссылки, оставленные исполнителем при завершении работы.
    pub artifacts: Vec<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Board {
    items: BTreeMap<WorkItemId, WorkItem>,
}

impl Board {
    pub(crate) fn add(
        &mut self,
        spec: WorkItemSpec,
        goal: Option<WorkGoal>,
    ) -> Result<(), TeamError> {
        if self.items.contains_key(&spec.id) {
            return Err(TeamError::WorkItemExists(spec.id));
        }
        if let Some(dependency) = spec
            .dependencies
            .iter()
            .find(|id| !self.items.contains_key(*id))
        {
            return Err(TeamError::UnknownDependency {
                item: spec.id,
                dependency: dependency.clone(),
            });
        }
        self.items.insert(
            spec.id.clone(),
            WorkItem {
                spec,
                status: WorkStatus::Open,
                goal,
                artifacts: Vec::new(),
            },
        );
        Ok(())
    }

    pub(crate) fn item(&self, id: &WorkItemId) -> Result<&WorkItem, TeamError> {
        self.items
            .get(id)
            .ok_or_else(|| TeamError::UnknownWorkItem(id.clone()))
    }

    pub(crate) fn list(&self) -> Vec<WorkItem> {
        self.items.values().cloned().collect()
    }

    pub(crate) fn list_ready(&self, goal: Option<WorkGoal>) -> Vec<WorkItem> {
        self.items
            .values()
            .filter(|work| self.require_ready(work, goal).is_ok())
            .cloned()
            .collect()
    }

    pub(crate) fn assign(
        &mut self,
        item: &WorkItemId,
        member: &AgentInstanceId,
        goal: Option<WorkGoal>,
    ) -> Result<(), TeamError> {
        let work = self.item(item)?;
        self.require_ready(work, goal)?;
        self.item_mut(item)?.status = WorkStatus::Assigned(member.clone());
        Ok(())
    }

    pub(crate) fn unassign(&mut self, item: &WorkItemId) -> Result<(), TeamError> {
        let work = self.item_mut(item)?;
        if !matches!(work.status, WorkStatus::Assigned(_)) {
            return Err(TeamError::WorkItemUnavailable(item.clone()));
        }
        work.status = WorkStatus::Open;
        Ok(())
    }

    pub(crate) fn retry(&mut self, item: &WorkItemId) -> Result<(), TeamError> {
        let work = self.item_mut(item)?;
        if !matches!(work.status, WorkStatus::Failed(_)) {
            return Err(TeamError::WorkItemUnavailable(item.clone()));
        }
        work.status = WorkStatus::Open;
        work.artifacts.clear();
        Ok(())
    }

    pub(crate) fn finish(
        &mut self,
        item: &WorkItemId,
        member: &AgentInstanceId,
        outcome: WorkOutcome,
        artifacts: Vec<String>,
        goal: Option<WorkGoal>,
    ) -> Result<(), TeamError> {
        let work = self.item_mut(item)?;
        Self::require_current(work, goal)?;
        match &work.status {
            WorkStatus::Assigned(assignee) if assignee == member => {}
            WorkStatus::Assigned(_) => {
                return Err(TeamError::NotAssignee {
                    item: item.clone(),
                    member: member.clone(),
                });
            }
            _ => return Err(TeamError::WorkItemUnavailable(item.clone())),
        }
        work.status = match outcome {
            WorkOutcome::Completed => WorkStatus::Completed(member.clone()),
            WorkOutcome::Failed => WorkStatus::Failed(member.clone()),
        };
        work.artifacts = artifacts;
        Ok(())
    }

    fn require_current(work: &WorkItem, goal: Option<WorkGoal>) -> Result<(), TeamError> {
        if work.goal != goal {
            return Err(TeamError::StaleWorkItem(work.spec.id.clone()));
        }
        Ok(())
    }

    fn require_ready(&self, work: &WorkItem, goal: Option<WorkGoal>) -> Result<(), TeamError> {
        Self::require_current(work, goal)?;
        if work.status != WorkStatus::Open {
            return Err(TeamError::WorkItemUnavailable(work.spec.id.clone()));
        }
        for dependency in &work.spec.dependencies {
            let dependency_item = self.item(dependency)?;
            if dependency_item.goal != goal
                || !matches!(dependency_item.status, WorkStatus::Completed(_))
            {
                return Err(TeamError::Blocked {
                    item: work.spec.id.clone(),
                    dependency: dependency.clone(),
                });
            }
        }
        Ok(())
    }

    fn item_mut(&mut self, item: &WorkItemId) -> Result<&mut WorkItem, TeamError> {
        self.items
            .get_mut(item)
            .ok_or_else(|| TeamError::UnknownWorkItem(item.clone()))
    }
}
