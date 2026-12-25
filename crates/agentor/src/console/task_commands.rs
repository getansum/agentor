use std::{
    error::Error,
    io::{self, Write},
    path::PathBuf,
};

use agentor_runtime::{
    SessionHandle,
    task_control::{WaitFor, WorkflowOutcome},
    tasks::{CancelOutcome, TaskKey, TaskOutcome, TaskType},
};
use agentor_tui::{TerminalEvent, TerminalRenderer};

const MAX_WAIT_IDS: usize = 64;
const TASK_ID_ERROR: &str = "Specify a task ID from /tasks.";

#[cfg(test)]
pub(super) async fn handle(
    command: &str,
    argument: &str,
    session: &SessionHandle,
    output: &mut impl Write,
) -> Result<bool, Box<dyn Error>> {
    handle_across(command, argument, session, &[], output).await
}

pub(super) async fn handle_across(
    command: &str,
    argument: &str,
    session: &SessionHandle,
    others: &[(i64, SessionHandle)],
    output: &mut impl Write,
) -> Result<bool, Box<dyn Error>> {
    let mut renderer = TerminalRenderer::new(output);
    match command {
        "/workflow-check" => {
            if argument.trim().is_empty() {
                renderer.render(TerminalEvent::Error("Usage: /workflow-check <path>"))?;
            } else {
                let (key, _) = session.start_workflow_check(PathBuf::from(argument))?;
                renderer.render(TerminalEvent::Result(&format!(
                    "Workflow check #{} · {argument} · Started",
                    key.local_number(),
                )))?;
            }
        }
        "/tasks" => show(session, others, &mut renderer)?,
        "/stop" if argument.trim() == "wake" => {
            renderer.render(TerminalEvent::Result(if session.cancel_wakeup() {
                "Automatic continuation cancelled."
            } else {
                "No automatic continuation pending."
            }))?;
        }
        "/wait" | "/stop" if argument.trim().starts_with("process ") => {
            let id = argument.trim()["process ".len()..]
                .trim()
                .trim_start_matches('#');
            let Some(key) = super::find_task(session, TaskType::Process, id)? else {
                renderer.render(TerminalEvent::Error(TASK_ID_ERROR))?;
                return Ok(true);
            };
            let label = session.process_label(key.identity()).map_or_else(
                || format!("Process #{id}"),
                |command| format!("#{id} · {command}"),
            );
            if command == "/stop" {
                let state = cancel_label(session.cancel_task(key)?);
                renderer.render(TerminalEvent::Result(&format!("{label} · {state}")))?;
            } else if let Some(result) = super::wait_or_interrupt(session.wait_process(key)).await?
            {
                let Some(result) = result? else {
                    renderer.render(TerminalEvent::Error(TASK_ID_ERROR))?;
                    return Ok(true);
                };
                let status = match result.as_ref() {
                    TaskOutcome::Completed(data) | TaskOutcome::Failed(data) => {
                        format!("{:?}, exit code {}", result.status(), data["exit_code"])
                    }
                    _ => format!("{:?}", result.status()),
                };
                renderer.render(TerminalEvent::Result(&format!("{label} · {status}")))?;
            } else {
                renderer.render(TerminalEvent::Result(
                    "Stopped waiting; process still in background.",
                ))?;
            }
        }
        "/wait" | "/wait-any" | "/wait-all" | "/stop" if argument.contains(':') => {
            let ids: Vec<_> = argument.split_whitespace().take(MAX_WAIT_IDS + 1).collect();
            if ids.is_empty()
                || ids.len() > MAX_WAIT_IDS
                || (matches!(command, "/wait" | "/stop") && ids.len() != 1)
            {
                renderer.render(TerminalEvent::Error(TASK_ID_ERROR))?;
                return Ok(true);
            }
            let sessions: Vec<_> = std::iter::once(session.clone())
                .chain(others.iter().map(|(_, owner)| owner.clone()))
                .collect();
            let mut tasks = Vec::new();
            for owner in &sessions {
                tasks.extend(
                    owner
                        .list_tasks()?
                        .into_iter()
                        .map(|task| (owner, task.key)),
                );
            }
            let keys: Option<Vec<_>> = ids
                .iter()
                .map(|id| tasks.iter().find(|(_, key)| label(*key) == *id).copied())
                .collect();
            let Some(keys) = keys else {
                renderer.render(TerminalEvent::Error(TASK_ID_ERROR))?;
                return Ok(true);
            };
            if command == "/stop" {
                renderer.render(TerminalEvent::Result(&format!(
                    "{} · {}",
                    ids[0],
                    cancel_label(keys[0].0.cancel_task(keys[0].1)?)
                )))?;
            } else {
                let mode = if command == "/wait-any" {
                    WaitFor::Any
                } else {
                    WaitFor::All
                };
                let keys: Vec<_> = keys.into_iter().map(|(_, key)| key).collect();
                match tokio::select! {
                    outcomes = SessionHandle::wait_session_tasks(&sessions, &keys, mode) => outcomes?,
                    signal = tokio::signal::ctrl_c() => {
                        signal?;
                        renderer.render(TerminalEvent::Result("Stopped waiting; tasks were not cancelled."))?;
                        return Ok(true);
                    }
                } {
                    Some(outcomes) => {
                        for (key, status) in outcomes {
                            renderer.render(TerminalEvent::Result(&format!(
                                "{}: {status:?}",
                                label(key)
                            )))?;
                        }
                    }
                    None => renderer.render(TerminalEvent::Error(TASK_ID_ERROR))?,
                }
            }
        }
        "/stop" => {
            let Some(key) = super::find_task(session, TaskType::WorkflowCheck, argument.trim())?
            else {
                renderer.render(TerminalEvent::Error(TASK_ID_ERROR))?;
                return Ok(true);
            };
            renderer.render(match session.cancel_task(key)? {
                CancelOutcome::Requested => TerminalEvent::Result("Cancellation requested."),
                CancelOutcome::AlreadyFinishedOrCancelling => {
                    TerminalEvent::Result("Task is already finished or cancelling.")
                }
                CancelOutcome::NotFound => TerminalEvent::Error(TASK_ID_ERROR),
            })?;
        }
        "/wait" | "/wait-any" | "/wait-all" => {
            let ids = argument.split_whitespace();
            let count = ids.clone().take(MAX_WAIT_IDS + 1).count();
            if command == "/wait" && count != 1 {
                renderer.render(TerminalEvent::Error(TASK_ID_ERROR))?;
                return Ok(true);
            }
            if count == 0 {
                renderer.render(TerminalEvent::Error(&format!(
                    "Usage: {command} <id> [id ...]"
                )))?;
                return Ok(true);
            }
            if count > MAX_WAIT_IDS {
                renderer.render(TerminalEvent::Error(&format!(
                    "{command} accepts at most {MAX_WAIT_IDS} task IDs."
                )))?;
                return Ok(true);
            }
            let mut keys = Vec::with_capacity(count);
            for id in ids {
                let Some(key) = super::find_task(session, TaskType::WorkflowCheck, id)? else {
                    renderer.render(TerminalEvent::Error(TASK_ID_ERROR))?;
                    return Ok(true);
                };
                keys.push(key);
            }
            let wait = if command == "/wait-any" {
                WaitFor::Any
            } else {
                WaitFor::All
            };
            let Some(outcomes) = session.wait_workflows(&keys, wait).await? else {
                renderer.render(TerminalEvent::Error(TASK_ID_ERROR))?;
                return Ok(true);
            };
            for completion in outcomes {
                if command != "/wait" {
                    renderer.render(TerminalEvent::Result(&format!(
                        "Workflow check #{}:",
                        completion.number
                    )))?;
                }
                render_outcome(&mut renderer, &completion.outcome)?;
            }
        }
        _ => return Ok(false),
    }
    Ok(true)
}

fn cancel_label(outcome: CancelOutcome) -> &'static str {
    match outcome {
        CancelOutcome::Requested => "Stopping",
        CancelOutcome::AlreadyFinishedOrCancelling => "Already finished or stopping",
        CancelOutcome::NotFound => "Task not found",
    }
}

pub(super) fn show(
    session: &SessionHandle,
    others: &[(i64, SessionHandle)],
    renderer: &mut TerminalRenderer<impl Write>,
) -> io::Result<()> {
    let mut empty = true;
    for (number, owner) in
        std::iter::once((None, session)).chain(others.iter().map(|(n, s)| (Some(n), s)))
    {
        let prefix = number.map_or_else(String::new, |n| format!("session #{n} · "));
        for op in owner.operations() {
            empty = false;
            let actor = op.owner.as_deref().unwrap_or("session").escape_debug();
            let attempt = op
                .attempt
                .map_or_else(String::new, |id| format!(" · attempt #{id}"));
            renderer.render(TerminalEvent::Result(&format!(
                "{prefix}{actor} · operation #{} · {} · {:?} · {}s (last activity {}s ago){attempt}",
                op.id, op.name.escape_debug(), op.state, op.elapsed.as_secs(), op.since_activity.as_secs()
            )))?;
        }
        let unsettled = match owner.recovery() {
            Ok(recovery) => recovery.unsettled,
            Err(error) => return renderer.render(TerminalEvent::Error(&error.to_string())),
        };
        for action in unsettled {
            empty = false;
            renderer.render(TerminalEvent::Result(&format!(
                "{prefix}Attempt #{} · {:?} · no recorded outcome (not replayed)",
                action.number(),
                action.kind
            )))?;
        }
        let tasks = match owner.list_tasks() {
            Ok(tasks) => tasks,
            Err(error) => return renderer.render(TerminalEvent::Error(&error.to_string())),
        };
        for snapshot in tasks {
            empty = false;
            let name = owner
                .process_label(snapshot.key.identity())
                .unwrap_or_else(|| snapshot.info.initiator.escape_debug().to_string());
            renderer.render(TerminalEvent::Result(&format!(
                "{prefix}{} · {name} · {:?}",
                label(snapshot.key),
                snapshot.status
            )))?;
        }
    }
    if empty {
        renderer.render(TerminalEvent::Result("No background tasks."))?;
    }
    Ok(())
}

pub(super) fn label(key: TaskKey) -> String {
    let category = match key.task_type() {
        TaskType::Process => "process",
        TaskType::Wakeup => "wakeup",
        TaskType::Prompt => "prompt",
        TaskType::Compaction => "compaction",
        TaskType::WorkflowCheck => "workflow",
        TaskType::Turn => "turn",
        TaskType::Agent => "agent",
    };
    format!(
        "{}:{category}:#{}",
        key.identity().service,
        key.local_number()
    )
}

fn render_outcome(
    renderer: &mut TerminalRenderer<impl Write>,
    outcome: &WorkflowOutcome,
) -> io::Result<()> {
    match outcome {
        WorkflowOutcome::Completed(summary) => {
            renderer.render(TerminalEvent::TextDelta(&summary.to_string()))?
        }
        WorkflowOutcome::Failed(error) => {
            renderer.render(TerminalEvent::Error(&error.to_string()))?
        }
        WorkflowOutcome::Cancelled => renderer.render(TerminalEvent::Result("Task cancelled."))?,
        WorkflowOutcome::Interrupted => {
            renderer.render(TerminalEvent::Result("Task interrupted."))?
        }
    }
    renderer.finish()
}

#[cfg(test)]
mod tests {
    use std::{fs, sync::Arc};

    use crate::console::tests::{NoModel, handle_fixture};
    use agentor_core::Session;
    use agentor_tools::Workspace;

    use agentor_tasks::TaskStatus;

    use super::*;

    async fn run_command(session: &SessionHandle, command: &str, argument: &str) -> String {
        let mut output = Vec::new();
        assert!(
            handle(command, argument, session, &mut output)
                .await
                .unwrap()
        );
        String::from_utf8(output).unwrap()
    }

    #[tokio::test]
    async fn mixed_wait_and_stop_from_another_dialogue_keep_owners_separate() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let session = || {
            handle_fixture(
                Session::new("fixture".into(), String::new(), vec![]),
                Arc::new(NoModel),
                &workspace,
            )
        };
        let first = session();
        let second = session();
        let (first_key, _) = first.start_workflow_check("missing.toml".into()).unwrap();
        let (second_key, _) = second
            .start_workflow_check("also-missing.toml".into())
            .unwrap();
        assert_eq!(first_key.local_number(), second_key.local_number());
        assert_eq!(
            second.cancel_task(first_key).unwrap(),
            CancelOutcome::NotFound
        );
        let others = [(7, first)];
        let mut output = Vec::new();
        assert!(
            handle_across("/tasks", "", &second, &others, &mut output)
                .await
                .unwrap()
        );
        assert!(
            String::from_utf8_lossy(&output)
                .contains(&format!("session #7 · {}", label(first_key)))
        );
        output.clear();
        assert!(
            handle_across(
                "/wait-all",
                &format!("{} {}", label(first_key), label(second_key)),
                &second,
                &others,
                &mut output
            )
            .await
            .unwrap()
        );
        let lines = String::from_utf8(output).unwrap();
        assert!(lines.contains(&format!(
            "{}: Failed\n  {}: Failed",
            label(first_key),
            label(second_key)
        )));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn multi_wait_validates_the_entire_input_before_waiting() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let tasks = handle_fixture(
            Session::new("fixture".into(), String::new(), vec![]),
            Arc::new(NoModel),
            &workspace,
        );
        run_command(&tasks, "/workflow-check", "missing.toml").await;

        let too_many = "0 ".repeat(MAX_WAIT_IDS + 1);
        for command in ["/wait-any", "/wait-all"] {
            for (argument, error) in [
                (" \t", format!("Usage: {command} <id> [id ...]").as_str()),
                ("0 #", TASK_ID_ERROR),
                ("0 -1", TASK_ID_ERROR),
                ("0 99999999999999999999999999999", TASK_ID_ERROR),
                ("0 #1", TASK_ID_ERROR),
                (
                    &too_many,
                    format!("{command} accepts at most 64 task IDs.").as_str(),
                ),
            ] {
                let output = run_command(&tasks, command, argument).await;
                assert_eq!(output, format!("Error: {error}\n"));
                assert_eq!(tasks.list_tasks().unwrap()[0].status, TaskStatus::Queued);
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_any_reports_a_saved_success_without_waiting_for_other_checks() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("local workflow.toml"),
            "[workflow]\nname = 'local'\n[[steps]]\nid = 'one'\nagent = 'reader'\nprompt = 'check'\n",
        )
        .unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let tasks = handle_fixture(
            Session::new("fixture".into(), String::new(), vec![]),
            Arc::new(NoModel),
            &workspace,
        );
        run_command(&tasks, "/workflow-check", "local workflow.toml").await;
        let summary = run_command(&tasks, "/wait", "0").await;
        assert!(summary.contains("Initially ready: [\"one\"]"));
        run_command(&tasks, "/workflow-check", "missing.toml").await;

        let output = run_command(&tasks, "/wait-any", "1\t#0").await;
        assert_eq!(output, format!("  Workflow check #0:\n{summary}"));
        assert_eq!(tasks.list_tasks().unwrap()[1].status, TaskStatus::Queued);
        assert_eq!(run_command(&tasks, "/wait", "#0").await, summary);
        assert!(
            run_command(&tasks, "/wait", "1")
                .await
                .contains("could not read workflow file")
        );
        assert!(
            run_command(&tasks, "/tasks", "")
                .await
                .contains("#1 · user · Failed")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_any_reports_failed_and_cancelled_outcomes() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let tasks = handle_fixture(
            Session::new("fixture".into(), String::new(), vec![]),
            Arc::new(NoModel),
            &workspace,
        );
        run_command(&tasks, "/workflow-check", "missing.toml").await;
        run_command(&tasks, "/workflow-check", "other.toml").await;
        run_command(&tasks, "/stop", "#1").await;

        let at_limit = "0 ".repeat(MAX_WAIT_IDS);
        let failed = run_command(&tasks, "/wait-any", &at_limit).await;
        assert_eq!(
            failed,
            format!(
                "  Workflow check #0:\n{}",
                run_command(&tasks, "/wait", "0").await
            )
        );
        assert!(failed.contains("could not read workflow file"));
        let cancelled = run_command(&tasks, "/wait-any", "#1").await;
        assert_eq!(cancelled, "  Workflow check #1:\n  Task cancelled.\n");
        assert_eq!(run_command(&tasks, "/wait-any", "1").await, cancelled);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_all_reports_each_outcome_in_input_order_and_keeps_it_available() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("local.toml"),
            "[workflow]\nname = 'local'\n[[steps]]\nid = 'one'\nagent = 'reader'\nprompt = 'check'\n",
        )
        .unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let tasks = handle_fixture(
            Session::new("fixture".into(), String::new(), vec![]),
            Arc::new(NoModel),
            &workspace,
        );
        run_command(&tasks, "/workflow-check", "local.toml").await;
        run_command(&tasks, "/workflow-check", "missing.toml").await;
        run_command(&tasks, "/workflow-check", "other.toml").await;
        run_command(&tasks, "/stop", "#2").await;

        let output = run_command(&tasks, "/wait-all", "#1\t0 #2 1").await;
        let failed = run_command(&tasks, "/wait", "1").await;
        let summary = run_command(&tasks, "/wait", "0").await;
        assert!(failed.contains("could not read workflow file"));
        assert!(summary.contains("Initially ready: [\"one\"]"));
        let expected = [
            "  Workflow check #1:\n",
            &failed,
            "  Workflow check #0:\n",
            &summary,
            "  Workflow check #2:\n  Task cancelled.\n",
            "  Workflow check #1:\n",
            &failed,
        ]
        .concat();
        assert_eq!(output, expected);

        let at_limit = "#0 ".repeat(MAX_WAIT_IDS);
        assert_eq!(
            run_command(&tasks, "/wait-all", &at_limit).await,
            format!("  Workflow check #0:\n{summary}").repeat(MAX_WAIT_IDS)
        );
    }
}
