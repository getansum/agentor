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

/// Latest assessment of the active specification, not a board status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalVerification {
    pub passed: bool,
    pub evidence: String,
    /// Operation journal IDs in the owning conversation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub check_ids: Vec<i64>,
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
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum GoalError {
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
        }
    }

    /// Restores a goal without advancing its revision. Revision 1 is always active.
    pub fn from_snapshot(snapshot: GoalSnapshot) -> Result<Self, GoalError> {
        let GoalSnapshot {
            id,
            revision,
            spec,
            status,
            verification,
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

    /// Replaces the entire specification of an active goal.
    pub fn replace_spec(
        &mut self,
        expected: GoalRevision,
        spec: GoalSpec,
    ) -> Result<GoalRevision, GoalError> {
        let revision = self.next_revision(expected, GoalStatus::Active)?;
        self.spec = spec;
        self.verification = None;
        self.revision = revision;
        Ok(revision)
    }

    /// Records evidence against the exact active revision without changing the specification.
    pub fn verify(
        &mut self,
        expected: GoalRevision,
        verification: GoalVerification,
    ) -> Result<(), GoalError> {
        self.require(expected, GoalStatus::Active)?;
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
