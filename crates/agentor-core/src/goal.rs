use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Stable identity assigned by the caller within its goal namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct GoalId(pub u64);

/// Revision of one goal, advanced on every successful change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct GoalRevision(pub u64);

/// The requested outcome and constraints for achieving it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalSpec {
    pub outcome: String,
    pub constraints: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    Active,
    Completed,
    Cancelled,
}

/// Exact workspace line cited in a read-only worker's report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalSource {
    pub path: String,
    pub line: usize,
    pub quote: String,
}

/// Latest assessment of the active specification, not a board status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalVerification {
    pub passed: bool,
    pub evidence: String,
    /// Evidence in order: outcome, then each fixed acceptance criterion.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub coverage: Vec<String>,
    /// Operation journal IDs in the owning conversation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub check_ids: Vec<i64>,
    /// Unknown check attempts replaced by fresh, recorded passing checks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub check_replacements: Vec<CheckReplacement>,
    /// Rechecked against the worker workspace at completion.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<GoalSource>,
}

/// The old journal entry is preserved; only its role in verification changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckReplacement {
    pub unknown_id: i64,
    pub passed_id: i64,
    pub evidence: String,
}

/// Original task and acceptance criteria, distinct from its mutable execution plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalAssignment {
    pub user_request: String,
    pub acceptance: GoalSpec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CriterionStatus {
    Pending,
    InProgress,
    Verified,
    Failed,
    Blocked,
}

/// A one-based position in the fixed acceptance list, scoped to a goal revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CriterionProgress {
    pub criterion_id: usize,
    pub status: CriterionStatus,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub evidence: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub check_ids: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<GoalSource>,
}

/// Persisted goal data. Validate it with [`Goal::from_snapshot`] before use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalSnapshot {
    pub id: GoalId,
    pub revision: GoalRevision,
    pub spec: GoalSpec,
    pub status: GoalStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<GoalVerification>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignment: Option<GoalAssignment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks_after: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub progress: Vec<CriterionProgress>,
    /// Progress of the mutable working specification, not acceptance evidence.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plan_progress: Vec<CriterionProgress>,
}

impl GoalSnapshot {
    pub fn acceptance(&self) -> &GoalSpec {
        self.assignment
            .as_ref()
            .map_or(&self.spec, |a| &a.acceptance)
    }

    /// Also projects older snapshots with only a passing, ordered verification.
    pub fn criteria(&self) -> impl Iterator<Item = (&str, CriterionStatus, &str)> {
        let criteria = &self.acceptance().constraints;
        let passed = self
            .verification
            .as_ref()
            .filter(|v| v.passed && v.coverage.len() == criteria.len() + 1);
        criteria.iter().enumerate().map(move |(index, text)| {
            let id = index + 1;
            let (status, evidence) = if let Some(v) = passed {
                (CriterionStatus::Verified, v.coverage[id].as_str())
            } else if let Some(item) = self.progress.iter().find(|item| item.criterion_id == id) {
                (item.status, item.evidence.as_str())
            } else {
                (CriterionStatus::Pending, "")
            };
            (text.as_str(), status, evidence)
        })
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum GoalError {
    #[error("invalid criterion ID {0}")]
    InvalidCriterion(usize),
    #[error("evidence is required for criterion {0}")]
    MissingCriterionEvidence(usize),
    #[error("expected goal revision {expected:?}, found {actual:?}")]
    StaleRevision {
        expected: GoalRevision,
        actual: GoalRevision,
    },
    #[error("goal must be {required:?} for this operation, found {actual:?}")]
    InvalidStatus {
        required: GoalStatus,
        actual: GoalStatus,
    },
    #[error("goal revision exhausted")]
    RevisionExhausted,
    #[error("invalid saved goal revision {revision:?} for status {status:?}")]
    InvalidSnapshotRevision {
        revision: GoalRevision,
        status: GoalStatus,
    },
}

/// Owns the current specification and status of an in-memory goal.
///
/// Callers sharing a goal serialize updates via exclusive access. Each mutating
/// operation checks the expected revision before the status, returns the new
/// revision on success, and leaves the goal unchanged on error.
#[derive(Debug)]
pub struct Goal {
    id: GoalId,
    revision: GoalRevision,
    spec: GoalSpec,
    status: GoalStatus,
    verification: Option<GoalVerification>,
    assignment: Option<GoalAssignment>,
    checks_after: Option<i64>,
    progress: Vec<CriterionProgress>,
    plan_progress: Vec<CriterionProgress>,
}

impl Goal {
    /// Creates an active goal at revision 1.
    pub fn new(id: GoalId, spec: GoalSpec) -> Self {
        Self {
            id,
            revision: GoalRevision(1),
            spec,
            status: GoalStatus::Active,
            verification: None,
            assignment: None,
            checks_after: None,
            progress: vec![],
            plan_progress: vec![],
        }
    }

    /// Captures the current goal without advancing its revision.
    pub fn snapshot(&self) -> GoalSnapshot {
        GoalSnapshot {
            id: self.id,
            revision: self.revision,
            spec: self.spec.clone(),
            status: self.status,
            verification: self.verification.clone(),
            assignment: self.assignment.clone(),
            checks_after: self.checks_after,
            progress: self.progress.clone(),
            plan_progress: self.plan_progress.clone(),
        }
    }

    /// Restores a goal without advancing its revision. Revision 1 is always active.
    pub fn from_snapshot(snapshot: GoalSnapshot) -> Result<Self, GoalError> {
        let count = snapshot.acceptance().constraints.len();
        let mut seen = std::collections::HashSet::new();
        for item in &snapshot.progress {
            item.validate(count)?;
            if !seen.insert(item.criterion_id) {
                return Err(GoalError::InvalidCriterion(item.criterion_id));
            }
        }
        let mut seen_plan = std::collections::HashSet::new();
        for item in &snapshot.plan_progress {
            item.validate(snapshot.spec.constraints.len())?;
            if !seen_plan.insert(item.criterion_id) {
                return Err(GoalError::InvalidCriterion(item.criterion_id));
            }
        }
        let GoalSnapshot {
            id,
            revision,
            spec,
            status,
            verification,
            assignment,
            checks_after,
            progress,
            plan_progress,
        } = snapshot;
        let minimum_revision = match status {
            GoalStatus::Active => 1,
            GoalStatus::Completed | GoalStatus::Cancelled => 2,
        };
        if revision.0 < minimum_revision {
            return Err(GoalError::InvalidSnapshotRevision { revision, status });
        }
        Ok(Self {
            id,
            revision,
            spec,
            status,
            verification,
            assignment,
            checks_after,
            progress,
            plan_progress,
        })
    }

    pub fn id(&self) -> GoalId {
        self.id
    }

    pub fn revision(&self) -> GoalRevision {
        self.revision
    }

    pub fn spec(&self) -> &GoalSpec {
        &self.spec
    }

    pub fn status(&self) -> GoalStatus {
        self.status
    }

    /// Captures the initiating user message exactly once.
    pub fn bind_assignment(&mut self, user_request: String) {
        self.assignment.get_or_insert_with(|| GoalAssignment {
            user_request,
            acceptance: self.spec.clone(),
        });
    }

    pub fn has_assignment(&self) -> bool {
        self.assignment.is_some()
    }

    /// Invalidate an assessment before a known mutation can change the result.
    pub fn invalidate_checks(&mut self, through: Option<i64>) {
        self.verification = None;
        self.progress
            .retain(|p| p.status != CriterionStatus::Verified);
        self.plan_progress
            .retain(|p| p.status != CriterionStatus::Verified);
        self.checks_after = self.checks_after.max(through);
    }

    /// Replaces the mutable working specification of an active goal.
    pub fn replace_spec(
        &mut self,
        expected: GoalRevision,
        spec: GoalSpec,
    ) -> Result<GoalRevision, GoalError> {
        let revision = self.next_revision(expected, GoalStatus::Active)?;
        self.spec = spec;
        self.progress.clear();
        self.plan_progress.clear();
        self.verification = None;
        self.revision = revision;
        Ok(revision)
    }

    /// Progress is an assessment, not a specification revision or a completion request.
    pub fn record_progress(
        &mut self,
        expected: GoalRevision,
        item: CriterionProgress,
    ) -> Result<(), GoalError> {
        self.require(expected, GoalStatus::Active)?;
        let spec = self
            .assignment
            .as_ref()
            .map_or(&self.spec, |a| &a.acceptance);
        item.validate(spec.constraints.len())?;
        self.verification = None;
        self.progress
            .retain(|p| p.criterion_id != item.criterion_id);
        if item.status != CriterionStatus::Pending {
            self.progress.push(item);
        }
        Ok(())
    }

    /// Records working-plan progress separately from the original acceptance criteria.
    pub fn record_plan_progress(
        &mut self,
        expected: GoalRevision,
        item: CriterionProgress,
    ) -> Result<(), GoalError> {
        self.require(expected, GoalStatus::Active)?;
        item.validate(self.spec.constraints.len())?;
        self.verification = None;
        self.plan_progress
            .retain(|p| p.criterion_id != item.criterion_id);
        if item.status != CriterionStatus::Pending {
            self.plan_progress.push(item);
        }
        Ok(())
    }

    /// Records evidence against the exact active revision without changing the specification.
    pub fn verify(
        &mut self,
        expected: GoalRevision,
        verification: GoalVerification,
    ) -> Result<(), GoalError> {
        self.require(expected, GoalStatus::Active)?;
        if verification.passed {
            self.progress.clear();
        }
        self.verification = Some(verification);
        Ok(())
    }

    /// Marks an active goal as completed. Completion is final.
    pub fn complete(&mut self, expected: GoalRevision) -> Result<GoalRevision, GoalError> {
        self.transition(expected, GoalStatus::Active, GoalStatus::Completed)
    }

    /// Cancels an active goal while retaining its current specification.
    pub fn cancel(&mut self, expected: GoalRevision) -> Result<GoalRevision, GoalError> {
        self.transition(expected, GoalStatus::Active, GoalStatus::Cancelled)
    }

    /// Returns a cancelled goal to active status with its unchanged specification.
    pub fn resume(&mut self, expected: GoalRevision) -> Result<GoalRevision, GoalError> {
        self.transition(expected, GoalStatus::Cancelled, GoalStatus::Active)
    }

    fn transition(
        &mut self,
        expected: GoalRevision,
        required: GoalStatus,
        status: GoalStatus,
    ) -> Result<GoalRevision, GoalError> {
        let revision = self.next_revision(expected, required)?;
        self.status = status;
        if status != GoalStatus::Completed {
            self.verification = None;
            self.progress.clear();
            self.plan_progress.clear();
        }
        self.revision = revision;
        Ok(revision)
    }

    fn next_revision(
        &self,
        expected: GoalRevision,
        required: GoalStatus,
    ) -> Result<GoalRevision, GoalError> {
        self.require(expected, required)?;
        self.revision
            .0
            .checked_add(1)
            .map(GoalRevision)
            .ok_or(GoalError::RevisionExhausted)
    }

    fn require(&self, expected: GoalRevision, required: GoalStatus) -> Result<(), GoalError> {
        if self.revision != expected {
            return Err(GoalError::StaleRevision {
                expected,
                actual: self.revision,
            });
        }
        if self.status != required {
            return Err(GoalError::InvalidStatus {
                required,
                actual: self.status,
            });
        }
        Ok(())
    }
}

impl CriterionProgress {
    fn validate(&self, count: usize) -> Result<(), GoalError> {
        if !(1..=count).contains(&self.criterion_id) {
            return Err(GoalError::InvalidCriterion(self.criterion_id));
        }
        if matches!(
            self.status,
            CriterionStatus::Verified | CriterionStatus::Failed | CriterionStatus::Blocked
        ) && self.evidence.trim().is_empty()
        {
            return Err(GoalError::MissingCriterionEvidence(self.criterion_id));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_the_entire_spec_only_at_the_current_revision() {
        let id = GoalId(42);
        let original = GoalSpec {
            outcome: "Restore the conversation".into(),
            constraints: vec!["Use SQLite".into()],
        };
        let refined = GoalSpec {
            outcome: "Restore the conversation after a crash".into(),
            constraints: vec!["Do not rerun commands with unknown outcomes".into()],
        };
        let mut goal = Goal::new(id, original.clone());
        let initial = goal.revision();
        assert_eq!(initial, GoalRevision(1));
        let revised = goal.replace_spec(initial, refined.clone()).unwrap();

        assert_eq!(
            goal.replace_spec(initial, original),
            Err(GoalError::StaleRevision {
                expected: initial,
                actual: revised,
            })
        );
        assert_eq!(goal.id(), id);
        assert_eq!(goal.revision(), GoalRevision(2));
        assert_eq!(goal.status(), GoalStatus::Active);
        assert_eq!(goal.spec(), &refined);
    }

    #[test]
    fn lifecycle_checks_revisions_even_across_cancel_and_resume() {
        let spec = GoalSpec {
            outcome: "Restore the conversation".into(),
            constraints: vec![],
        };
        let mut goal = Goal::new(GoalId(42), spec.clone());
        let initial = goal.revision();
        assert_eq!(
            goal.resume(initial),
            Err(GoalError::InvalidStatus {
                required: GoalStatus::Cancelled,
                actual: GoalStatus::Active,
            })
        );

        let cancelled = goal.cancel(initial).unwrap();
        assert_eq!(goal.status(), GoalStatus::Cancelled);
        assert_eq!(
            goal.resume(initial),
            Err(GoalError::StaleRevision {
                expected: initial,
                actual: cancelled,
            })
        );
        assert_eq!(
            goal.replace_spec(cancelled, spec.clone()),
            Err(GoalError::InvalidStatus {
                required: GoalStatus::Active,
                actual: GoalStatus::Cancelled,
            })
        );

        let resumed = goal.resume(cancelled).unwrap();
        assert_eq!(goal.status(), GoalStatus::Active);
        assert_eq!(
            goal.complete(initial),
            Err(GoalError::StaleRevision {
                expected: initial,
                actual: resumed,
            })
        );
        let completed = goal.complete(resumed).unwrap();
        assert_eq!(
            goal.cancel(resumed),
            Err(GoalError::StaleRevision {
                expected: resumed,
                actual: completed,
            })
        );
        assert_eq!(
            goal.resume(completed),
            Err(GoalError::InvalidStatus {
                required: GoalStatus::Cancelled,
                actual: GoalStatus::Completed,
            })
        );
        assert_eq!(goal.revision(), GoalRevision(4));
        assert_eq!(goal.status(), GoalStatus::Completed);
        assert_eq!(goal.spec(), &spec);
    }

    #[test]
    fn exhausted_revision_does_not_change_status() {
        let mut goal = Goal::new(
            GoalId(42),
            GoalSpec {
                outcome: "Restore the conversation".into(),
                constraints: vec![],
            },
        );
        let last = GoalRevision(u64::MAX);
        goal.revision = last;

        assert_eq!(goal.cancel(last), Err(GoalError::RevisionExhausted));
        assert_eq!(goal.revision(), last);
        assert_eq!(goal.status(), GoalStatus::Active);
    }
}
