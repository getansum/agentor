//! Journal-level behaviour of durable external actions, including the crash
//! fixture that records an effect before the test process is killed.
use std::error::Error;

use agentor_core::{Goal, GoalId, GoalRevision, GoalSpec, Session};
use agentor_protocol::QuestionId;
use agentor_workspace::WorkspaceRoot;
use serde_json::json;

use super::*;
use crate::Journal;

#[test]
fn legacy_project_check_is_read_only_metadata() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let journal = Journal::open(
        directory.path().join("sessions.db"),
        "owner",
        WorkspaceRoot::new(directory.path())?,
    )?;
    let scope = journal.operation_scope();
    let mut saved = serde_json::to_value(scope.intent_for_test(
        ExternalActionKind::Shell,
        CommandExecution::Foreground,
        None,
    ))?;
    assert!(saved.get("project_check").is_none());
    saved["project_check"] = json!({"name":"legacy","criteria":[0]});
    let intent: Intent = serde_json::from_value(saved.clone())?;
    assert_eq!(intent.project_check.as_ref(), saved.get("project_check"));
    assert!(serde_json::to_value(intent)?.get("project_check").is_none());
    Ok(())
}
#[test]
fn worker_questions_require_proven_successful_continuations() -> Result<(), Box<dyn Error>> {
    use ExternalActionStatus::*;
    let directory = tempfile::tempdir()?;
    let journal = Journal::open(
        directory.path().join("sessions.db"),
        "owner",
        WorkspaceRoot::new(directory.path())?,
    )?;
    let mut goal = journal.operation_scope();
    goal.set_goal(GoalId(1), GoalRevision(1));
    let initial = goal.begin_agent("editor", None)?;
    let first = initial.id();
    initial.finish_worker(NeedsInput, None, Some(QuestionId(7)))?;
    goal.begin_agent("editor", None)?.finish(Completed)?;
    let parent = goal.unanswered_worker("editor", QuestionId(7))?;
    assert_eq!(parent.id, first);
    goal.begin_agent_continuation(&parent, QuestionId(7))?
        .finish(Cancelled)?;
    let second = goal.begin_agent_continuation(&parent, QuestionId(7))?;
    let second_id = second.id();
    second.finish_worker(NeedsInput, None, Some(QuestionId(8)))?;
    let mut reopened = journal.operation_scope();
    reopened.set_goal(GoalId(2), GoalRevision(1));
    reopened.begin_agent("editor", None)?.finish(Completed)?;
    reopened.set_goal(GoalId(1), GoalRevision(2));
    let open = reopened.unresolved_for_goal(GoalId(1))?;
    assert_eq!(
        open.iter().map(|attempt| attempt.id).collect::<Vec<_>>(),
        [second_id]
    );
    assert!(reopened.unresolved_for_goal(GoalId(2))?.is_empty());
    let parent = reopened.unanswered_worker("editor", QuestionId(8))?;
    reopened
        .begin_agent_continuation(&parent, QuestionId(8))?
        .finish(Completed)?;
    assert!(reopened.unresolved_for_goal(GoalId(1))?.is_empty());
    let lost = reopened.begin_agent("editor", None)?.id();
    let uncertain = reopened.begin_agent("editor", None)?;
    let uncertain_id = uncertain.id();
    uncertain.finish(EffectsUnconfirmed)?;
    let legacy = reopened.begin_agent("legacy", None)?;
    let legacy_id = legacy.id();
    legacy.finish(NeedsInput)?;
    reopened.begin_agent("editor", None)?.finish(Completed)?;
    assert_eq!(
        journal
            .unresolved_attempts()?
            .iter()
            .map(|attempt| attempt.id)
            .collect::<Vec<_>>(),
        [lost, uncertain_id, legacy_id]
    );
    assert!(reopened.unanswered_worker("legacy", QuestionId(8)).is_err());
    Ok(())
}

fn session() -> Session {
    let mut session = Session::new(String::new(), String::new(), Vec::new());
    assert!(
        session
            .set_goal(Goal::new(
                GoalId(17),
                GoalSpec {
                    outcome: "Run a test command".into(),
                    constraints: Vec::new(),
                },
            ))
            .is_none()
    );
    session
}
#[test]
fn follow_up_delegation_does_not_inherit_a_closed_goal() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let journal = Journal::open(
        directory.path().join("sessions.db"),
        "owner",
        WorkspaceRoot::new(directory.path())?,
    )?;
    let mut session = session();
    let active = journal.action_scope(&session, None, None);
    active
        .begin_agent("original", None)?
        .finish(ExternalActionStatus::Completed)?;
    let mut goal = Goal::from_snapshot(session.goal().unwrap().snapshot())?;
    goal.complete(goal.revision())?;
    session.set_goal(goal);
    let mut follow_up = journal.action_scope(&session, None, None);
    let turn = follow_up.begin_turn(false)?;
    follow_up
        .begin_agent("reviewer", None)?
        .finish(ExternalActionStatus::Completed)?;
    let review = follow_up.latest_agent("reviewer")?.unwrap();
    assert_eq!(review.parent_id, Some(turn.id()));
    assert_eq!(review.goal, None);
    assert_eq!(
        follow_up.latest_agent("original")?.unwrap().goal,
        Some((GoalId(17), GoalRevision(1)))
    );
    turn.finish(ExternalActionStatus::Completed)?;
    Ok(())
}
