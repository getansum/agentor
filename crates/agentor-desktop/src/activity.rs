//! The goal of a session as the Desktop shows it.
use agentor_desktop_model::activity::{CriterionStatus, Goal, GoalStatus};
use agentor_runtime::goal::{
    CriterionStatus as RuntimeCriterion, GoalSnapshot, GoalStatus as RuntimeStatus,
};

pub fn goal(snapshot: &GoalSnapshot) -> Goal {
    Goal {
        outcome: snapshot.spec.outcome.clone(),
        status: match snapshot.status {
            RuntimeStatus::Active => GoalStatus::Active,
            RuntimeStatus::Completed => GoalStatus::Completed,
            RuntimeStatus::Cancelled => GoalStatus::Cancelled,
        },
        criteria: snapshot
            .criteria()
            .map(|(text, status, _)| {
                (
                    text.to_owned(),
                    match status {
                        RuntimeCriterion::Pending => CriterionStatus::Pending,
                        RuntimeCriterion::InProgress => CriterionStatus::InProgress,
                        RuntimeCriterion::Verified => CriterionStatus::Verified,
                        RuntimeCriterion::Failed => CriterionStatus::Failed,
                        RuntimeCriterion::Blocked => CriterionStatus::Blocked,
                    },
                )
            })
            .collect(),
    }
}

#[test]
fn projects_goal_lifecycle_and_acceptance_progress() {
    let snapshot: GoalSnapshot = serde_json::from_value(serde_json::json!({
        "id": 1,
        "revision": 2,
        "spec": {"outcome": "Run the build", "constraints": ["Compile", "Test"]},
        "status": "active",
        "progress": [{"criterion_id":1, "status":"verified"}]
    }))
    .unwrap();
    let active = goal(&snapshot);
    assert_eq!(active.outcome, "Run the build");
    assert_eq!(active.status, GoalStatus::Active);
    assert_eq!(
        active.criteria,
        [
            ("Compile".into(), CriterionStatus::Verified),
            ("Test".into(), CriterionStatus::Pending),
        ]
    );
    let mut snapshot = snapshot;
    snapshot.status = RuntimeStatus::Completed;
    assert_eq!(goal(&snapshot).status, GoalStatus::Completed);
    snapshot.status = RuntimeStatus::Cancelled;
    assert_eq!(goal(&snapshot).status, GoalStatus::Cancelled);
}
