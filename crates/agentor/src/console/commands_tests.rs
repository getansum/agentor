use std::sync::Arc;

use agentor_core::{GoalId, GoalRevision, GoalStatus, Session};
use agentor_runtime::Workspace;

use super::*;
use crate::console::tests::{NoModel, handle_fixture};

#[test]
fn goal_commands_close_an_active_goal_without_starting_a_turn() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();

    for (command, status, confirmation) in [
        ("/goal-complete", GoalStatus::Completed, "Goal completed."),
        ("/goal-cancel", GoalStatus::Cancelled, "Goal cancelled."),
    ] {
        let session = handle_fixture(
            Session::new("fixture".into(), String::new(), vec![]),
            Arc::new(NoModel),
            &workspace,
        );
        let run = run_command;

        for line in ["/goal first outcome", "/goal revised outcome"] {
            let (handled, output) = run(line, &session);
            assert!(handled);
            assert!(output.contains("Goal updated."));
        }
        let active = session.goal().unwrap().unwrap();
        assert_eq!(active.id, GoalId(1));
        assert_eq!(active.revision, GoalRevision(2));
        assert_eq!(active.status, GoalStatus::Active);

        let (handling, output) = run(&format!("{command}\tunexpected"), &session);
        assert!(handling);
        assert!(output.contains(&format!("Usage: {command}")));
        assert_eq!(session.goal().unwrap().unwrap(), active);

        let (handling, output) = run(command, &session);
        assert!(handling);
        assert!(output.contains(confirmation));
        let closed = session.goal().unwrap().unwrap();
        assert_eq!(closed.id, active.id);
        assert_eq!(closed.revision, GoalRevision(3));
        assert_eq!(closed.spec, active.spec);
        assert_eq!(closed.status, status);

        for terminal_command in ["/goal-complete", "/goal-cancel"] {
            let (handling, output) = run(terminal_command, &session);
            assert!(handling);
            assert!(output.contains(&format!("found {status:?}")));
            assert_eq!(session.goal().unwrap().unwrap(), closed);
        }

        let (handling, output) = run("/goal", &session);
        assert!(handling);
        assert!(output.contains(&format!(
            "Goal #1 (revision 3, {status:?}): revised outcome"
        )));

        let (handled, output) = run("/goal next outcome", &session);
        assert!(handled);
        assert!(output.contains("Goal updated."));
        let next = session.goal().unwrap().unwrap();
        assert_eq!(next.id, GoalId(2));
        assert_eq!(next.revision, GoalRevision(1));
        assert_eq!(next.status, GoalStatus::Active);
        assert_eq!(next.spec.outcome, "next outcome");
        assert!(session.transcript().unwrap().is_empty());
    }
}

#[test]
fn goal_commands_display_when_no_goal_is_set() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let session = handle_fixture(
        Session::new("fixture".into(), String::new(), vec![]),
        Arc::new(NoModel),
        &workspace,
    );

    for command in ["/goal", "/goal-complete", "/goal-cancel"] {
        let (handling, output) = run_command(command, &session);
        assert!(handling);
        assert!(output.contains("No goal set."));
        assert!(session.goal().unwrap().is_none());
    }
    assert!(session.transcript().unwrap().is_empty());
}

fn run_command(line: &str, session: &SessionHandle) -> (bool, String) {
    let mut output = Vec::new();
    let handling = handle(line, session, None, &mut output).unwrap();
    (handling, String::from_utf8(output).unwrap())
}
