use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::{AgentInstanceId, TeamError, WorkItemId};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkItemSpec {
    pub id: WorkItemId,
    pub expected_result: String,
    pub dependencies: BTreeSet<WorkItemId>,
}

/// Manual is reserved for operator-created items and pre-requirement snapshots.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkRequirement {
    #[default]
    Manual,
    Research,
    Implementation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkStatus {
    Open,
    Assigned(AgentInstanceId),
    Submitted(AgentInstanceId),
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
    #[serde(default)]
    pub requirement: WorkRequirement,
    pub status: WorkStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<WorkGoal>,
    /// Ссылки, оставленные исполнителем при завершении работы.
    pub artifacts: Vec<String>,
    /// Journal evidence used by the host to accept an implementation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub check_ids: Vec<i64>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Board {
    items: BTreeMap<WorkItemId, WorkItem>,
}

impl Board {
    pub(crate) fn add(
        &mut self,
        spec: WorkItemSpec,
        requirement: WorkRequirement,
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
                requirement,
                status: WorkStatus::Open,
                goal,
                artifacts: Vec::new(),
                check_ids: Vec::new(),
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
        coding: bool,
    ) -> Result<(), TeamError> {
        let work = self.item(item)?;
        self.require_ready(work, goal)?;
        if coding != (work.requirement == WorkRequirement::Implementation) {
            return Err(TeamError::WrongRequirement(item.clone()));
        }
        self.item_mut(item)?.status = WorkStatus::Assigned(member.clone());
        Ok(())
    }

    pub(crate) fn unassign(&mut self, item: &WorkItemId) -> Result<(), TeamError> {
        let work = self.item_mut(item)?;
        if work.requirement == WorkRequirement::Implementation {
            return Err(TeamError::WrongRequirement(item.clone()));
        }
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
        work.status = match (work.requirement, outcome) {
            (WorkRequirement::Implementation, _) => {
                return Err(TeamError::WrongRequirement(item.clone()));
            }
            (WorkRequirement::Research, WorkOutcome::Completed) => {
                if artifacts.iter().all(|value| value.trim().is_empty()) {
                    return Err(TeamError::MissingResearch(item.clone()));
                }
                WorkStatus::Submitted(member.clone())
            }
            (WorkRequirement::Manual, WorkOutcome::Completed) => {
                WorkStatus::Completed(member.clone())
            }
            (_, WorkOutcome::Failed) => WorkStatus::Failed(member.clone()),
        };
        work.artifacts = artifacts;
        Ok(())
    }

    pub(crate) fn submit_implementation(
        &mut self,
        item: &WorkItemId,
        member: &AgentInstanceId,
        goal: Option<WorkGoal>,
    ) -> Result<(), TeamError> {
        let work = self.item_mut(item)?;
        Self::require_current(work, goal)?;
        if work.requirement == WorkRequirement::Research {
            return Err(TeamError::WrongRequirement(item.clone()));
        }
        if work.status != WorkStatus::Assigned(member.clone()) {
            return Err(TeamError::WorkItemUnavailable(item.clone()));
        }
        // A pre-requirement snapshot can still have a journaled coding result.
        // Only this host callback may upgrade that legacy assignment.
        work.requirement = WorkRequirement::Implementation;
        work.status = WorkStatus::Submitted(member.clone());
        Ok(())
    }

    pub(crate) fn accept(
        &mut self,
        item: &WorkItemId,
        member: &AgentInstanceId,
        goal: Option<WorkGoal>,
        publication: Option<(String, Vec<i64>)>,
    ) -> Result<(), TeamError> {
        let work = self.item_mut(item)?;
        Self::require_current(work, goal)?;
        if work.status != WorkStatus::Submitted(member.clone()) {
            return Err(TeamError::WorkItemUnavailable(item.clone()));
        }
        match (work.requirement, publication) {
            (WorkRequirement::Research, None) => {
                if work
                    .artifacts
                    .iter()
                    .all(|artifact| artifact.trim().is_empty())
                {
                    return Err(TeamError::MissingResearch(item.clone()));
                }
            }
            (WorkRequirement::Implementation, Some((id, check_ids))) if !id.trim().is_empty() => {
                work.artifacts = vec![id];
                work.check_ids = check_ids;
            }
            _ => return Err(TeamError::WrongRequirement(item.clone())),
        }
        work.status = WorkStatus::Completed(member.clone());
        Ok(())
    }

    pub(crate) fn rework(
        &mut self,
        item: &WorkItemId,
        member: &AgentInstanceId,
        goal: Option<WorkGoal>,
    ) -> Result<(), TeamError> {
        let work = self.item_mut(item)?;
        // A stopped assignment can be released even after a goal edit. It
        // retains the old revision, so it cannot be claimed or accepted again.
        if !matches!(work.status, WorkStatus::Assigned(_)) {
            Self::require_current(work, goal)?;
        }
        if !matches!(&work.status, WorkStatus::Assigned(owner) | WorkStatus::Submitted(owner) | WorkStatus::Failed(owner) if owner == member)
        {
            return Err(TeamError::WorkItemUnavailable(item.clone()));
        }
        work.status = WorkStatus::Open;
        work.artifacts.clear();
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

    pub(crate) fn item_mut(&mut self, item: &WorkItemId) -> Result<&mut WorkItem, TeamError> {
        self.items
            .get_mut(item)
            .ok_or_else(|| TeamError::UnknownWorkItem(item.clone()))
    }
}
