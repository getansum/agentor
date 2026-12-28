//! Process-level integration: commands dispatched by the runtime are recorded
//! on the session's tape before launch and their outcome is durable before the
//! waiter returns.
use std::{
    error::Error,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

use agentor_core::{
    DeletionPolicy, Goal, GoalId, GoalRevision, GoalSpec, PermissionMode, PermissionPolicy,
    Session, WorkspaceTrust,
};
use agentor_model::{CancellationToken, ToolCall};
use agentor_protocol::{CommandExecution, CommandId};
use agentor_workspace::WorkspaceRoot;
use serde_json::json;

use crate::{
    Workspace,
    permissions::PermissionRequests,
    process::LocalCommand,
    tools::{Dispatcher, ToolOutput},
};
use agentor_session_store::saved_sessions::SavedSessions;
use agentor_session_store::{
    ExternalAction, ExternalActionError, ExternalActionExecution, ExternalActionKind,
    ExternalActionStatus, ExternalActions, SessionTape,
};
use agentor_storage::{EnvironmentRoot, SessionId};

const CRASH_TEST_DIRECTORY: &str = "AGENTOR_TEST_EXTERNAL_ACTION_CRASH_DIR";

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

fn environment(directory: &Path) -> EnvironmentRoot {
    EnvironmentRoot::at(directory.join("environment"))
}

/// The tape of the session `id` working in `directory`, over its own
/// connection to the fixture environment.
fn tape(directory: &Path, id: &str) -> Result<SessionTape, Box<dyn Error>> {
    crate::application::session_tape(environment(directory), &SessionId::new(id)?, directory)
}

fn policy() -> PermissionPolicy {
    PermissionPolicy::new(
        PermissionMode::Bypass,
        DeletionPolicy::Deny,
        WorkspaceTrust::Undecided,
    )
}

/// Child-process fixture: records an external effect when the environment asks for it.
#[test]
fn write_effect_fixture() -> std::io::Result<()> {
    if let Some(directory) = std::env::var_os(CRASH_TEST_DIRECTORY).map(PathBuf::from) {
        let file = directory.join("effect.txt");
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)?
            .write_all(b"effect\n")?;
    }
    Ok(())
}

#[tokio::test]
async fn crash_fixture() -> Result<(), Box<dyn Error>> {
    let Some(directory) = std::env::var_os(CRASH_TEST_DIRECTORY).map(PathBuf::from) else {
        return Ok(());
    };
    let root = WorkspaceRoot::new(&directory)?;
    let mut scope = ExternalActions::for_session(
        tape(&directory, "owner")?,
        &session(),
        Some("executor"),
        Some(CommandId(24)),
    );
    let _turn = scope.begin_turn(None)?;
    let _attempt = scope.begin(
        ExternalActionKind::Exec,
        CommandExecution::Foreground,
        Some("tool-1".into()),
    )?;

    let args = ["--exact", "attempt_tests::write_effect_fixture"];
    let outcome = LocalCommand::direct(
        std::env::current_exe()?,
        args.into_iter().map(Into::into).collect(),
    )
    .run(
        root.as_path(),
        policy(),
        crate::process::Confirmation::NotProvided,
        CancellationToken::new(),
    )
    .await?;
    assert!(
        outcome.status.is_some_and(|status| status.success()),
        "{outcome:?}"
    );
    assert!(directory.join("effect.txt").exists(), "{outcome:?}");
    fs::write(directory.join("crash-boundary"), b"ready")?;
    std::future::pending().await
}

struct CrashChild(Child);

impl Drop for CrashChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
#[tokio::test]
async fn background_outcome_is_durable_before_wait_returns() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let workspace = Workspace::new(root)?;
    let mut dispatcher = Dispatcher::new(&workspace, policy());
    dispatcher.attach_permissions(PermissionRequests::default());
    let mut scope = ExternalActions::for_session(
        tape(root, "owner")?,
        &session(),
        Some("owner"),
        Some(CommandId(9)),
    );
    let turn = scope.begin_turn(None)?;
    dispatcher.set_external_actions(Some(scope));

    let ToolOutput::Data(started) = dispatcher
        .invoke(&ToolCall {
            id: "start".into(),
            name: "shell".into(),
            arguments: serde_json::from_value(json!({"script": "exit 7", "background": true}))?,
        })
        .await?
    else {
        panic!("expected a process ID")
    };
    let mut observer = Dispatcher::new(&workspace, policy());
    let wait = ToolCall {
        id: "wait".into(),
        name: "process_wait".into(),
        arguments: serde_json::from_value(json!({"id": started["id"]}))?,
    };
    assert!(observer.invoke(&wait).await.is_err());
    // Repeat the read to prove it does not duplicate the outcome.
    for _ in 0..2 {
        let ToolOutput::Data(outcome) = dispatcher.invoke(&wait).await? else {
            panic!("expected a process outcome")
        };
        assert_eq!(outcome["exit_code"], 7);
        let records = read_actions(root, "owner")?;
        let [parent, record] = records.as_slice() else {
            panic!("expected the turn and its command: {records:?}")
        };
        assert_eq!(parent.kind, ExternalActionKind::Turn);
        assert_eq!(record.parent_id.as_ref(), Some(&parent.id));
        assert_eq!(record.kind, ExternalActionKind::Shell);
        assert_eq!(record.execution, ExternalActionExecution::Background);
        assert_eq!(
            record.status,
            ExternalActionStatus::Exited {
                exit_code: Some(7),
                success: false
            }
        );
        assert_eq!(record.command_id, Some(9));
    }
    turn.finish(ExternalActionStatus::Completed)?;
    Ok(())
}
#[tokio::test]
async fn failure_to_record_intent_prevents_launch() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    // The session's conversation is gone from the environment: its tape
    // cannot take the intent.
    let owner = tape(root, "owner")?;
    let scope = ExternalActions::for_session(
        SessionTape::new(
            owner.storage().clone(),
            agentor_storage::ConversationId::new("missing")?,
        ),
        &session(),
        None,
        None,
    );
    let workspace = Workspace::new(root)?;
    let mut dispatcher = Dispatcher::new(&workspace, policy());
    dispatcher.attach_permissions(PermissionRequests::default());
    dispatcher.set_external_actions(Some(scope));
    let Err(error) = dispatcher
        .invoke(&ToolCall {
            id: "start".into(),
            name: "shell".into(),
            arguments: serde_json::from_value(json!({"script": "echo effect >>effect.txt"}))?,
        })
        .await
    else {
        panic!("launch must fail if the tape is unavailable");
    };
    assert!(matches!(
        error.downcast_ref(),
        Some(ExternalActionError::Intent(_))
    ));
    assert!(!root.join("effect.txt").exists());
    assert!(ExternalActions::new(owner).actions()?.is_empty());
    Ok(())
}
#[tokio::test]
async fn command_exit_survives_a_diagnostic_storage_failure() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let mut scope = ExternalActions::new(tape(root, "owner")?);
    scope.set_goal(GoalId(1), GoalRevision(1));
    let workspace = Workspace::new(root)?;
    let mut dispatcher = Dispatcher::new(&workspace, policy());
    dispatcher.attach_permissions(PermissionRequests::default());
    dispatcher.set_external_actions(Some(scope.clone()));

    // The environment cannot take new objects: retaining the output fails,
    // whatever was recorded before it.
    let objects = root.join("environment/tmp");
    fs::remove_dir_all(&objects)?;
    fs::write(&objects, b"not a directory")?;
    let script = if cfg!(windows) {
        // In Windows PowerShell, `>>` creates a UTF-16LE file.
        "Add-Content -Path effect.txt -Value 'run' -Encoding Ascii; echo diagnostic; exit 7"
    } else {
        "printf 'run\\n' >>effect.txt; echo diagnostic; exit 7"
    };
    let ToolOutput::Data(outcome) = dispatcher
        .invoke(&ToolCall {
            id: "check".into(),
            name: "shell".into(),
            arguments: serde_json::from_value(json!({"script": script}))?,
        })
        .await?
    else {
        panic!("expected an observed process result")
    };
    assert_eq!(outcome["exit_code"], 7);
    assert_eq!(
        outcome["stdout"]["text"].as_str().unwrap().trim(),
        "diagnostic"
    );
    assert!(outcome["diagnostics"]["stdout"]["error"].is_string());
    assert_eq!(
        scope.actions()?[0].status,
        ExternalActionStatus::Exited {
            exit_code: Some(7),
            success: false
        }
    );
    assert!(scope.unresolved_for_goal(GoalId(1))?.is_empty());
    assert_eq!(fs::read_to_string(root.join("effect.txt"))?.trim(), "run");
    Ok(())
}
#[tokio::test]
async fn retained_diagnostics_reopen_without_relaunch() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let workspace = Workspace::new(root)?;
    let mut dispatcher = Dispatcher::new(&workspace, policy());
    dispatcher.attach_permissions(PermissionRequests::default());
    let scope = ExternalActions::new(tape(root, "owner")?);
    dispatcher.set_external_actions(Some(scope.clone()));
    let script = if cfg!(windows) {
        "Add-Content effect.txt 'run'; [Console]::Write('A' * 70000); [Console]::Write('MIDDLE ERROR'); [Console]::Write('Z' * 70000); [Console]::Error.Write('stderr diagnostic'); exit 7"
    } else {
        "printf 'run\\n' >>effect.txt; printf '%070000d' 1; printf 'MIDDLE ERROR'; printf '%070000d' 2; printf 'stderr diagnostic' >&2; exit 7"
    };
    let ToolOutput::Data(outcome) = dispatcher
        .invoke(&ToolCall {
            id: "start".into(),
            name: "shell".into(),
            arguments: serde_json::from_value(json!({"script":script}))?,
        })
        .await?
    else {
        panic!("expected an outcome")
    };
    assert_eq!(outcome["exit_code"], 7);
    assert_eq!(outcome["stdout"]["truncated"], true);
    assert!(
        !outcome["stdout"]["text"]
            .as_str()
            .unwrap()
            .contains("MIDDLE ERROR")
    );
    let attempt_id = outcome["diagnostics"]["attempt_id"].as_i64().unwrap();

    let text = format!("{}💡{}", "Ж".repeat(32_767), "worker suffix".repeat(6000));
    let worker = scope.begin_agent("reader", None, None)?;
    let worker_id = worker.number();
    let preview = crate::process::retain_worker_reply(&worker, &text);
    assert_eq!(
        preview.chars().count(),
        agentor_protocol::REPLY_PREVIEW_CHARS
    );
    worker.finish_worker(ExternalActionStatus::Completed, Some(preview), None)?;
    drop(dispatcher);
    drop(scope);

    let mut observer = Dispatcher::new(&workspace, crate::tools::read_only_policy());
    observer.set_external_actions(Some(ExternalActions::new(tape(root, "owner")?)));
    let query = |id, stream, cursor| ToolCall {
        id: "read".into(),
        name: if stream == "reply" {
            "agent_reply"
        } else {
            "process_log"
        }
        .into(),
        arguments: if stream == "reply" {
            json!({"attempt_id": id, "cursor": cursor})
        } else {
            // The largest page, so that the second one reaches the middle of the log.
            json!({"attempt_id": id, "stream": stream, "cursor": cursor, "bytes": 64 * 1024})
        }
        .as_object()
        .unwrap()
        .clone(),
    };
    let ToolOutput::Data(first) = observer.invoke(&query(attempt_id, "stdout", 0)).await? else {
        panic!("expected first page")
    };
    let ToolOutput::Data(second) = observer
        .invoke(&query(
            attempt_id,
            "stdout",
            first["next_cursor"].as_u64().unwrap(),
        ))
        .await?
    else {
        panic!("expected next page")
    };
    assert!(second["text"].as_str().unwrap().contains("MIDDLE ERROR"));
    let ToolOutput::Data(stderr) = observer.invoke(&query(attempt_id, "stderr", 0)).await? else {
        panic!("expected stderr")
    };
    assert_eq!(stderr["text"], "stderr diagnostic");

    let mut reconstructed = String::new();
    let mut cursor = 0;
    loop {
        let mut call = query(worker_id, "reply", cursor);
        call.name = "agent_reply".into();
        call.arguments.remove("stream");
        let ToolOutput::Data(page) = observer.invoke(&call).await? else {
            panic!("expected worker page")
        };
        reconstructed.push_str(page["text"].as_str().unwrap());
        match page["next_cursor"].as_u64() {
            Some(next) => {
                assert!(next > cursor);
                cursor = next;
            }
            None => break,
        }
    }
    assert_eq!(reconstructed, text);
    observer.set_external_actions(Some(ExternalActions::new(tape(root, "other")?)));
    assert!(
        observer
            .invoke(&query(attempt_id, "stdout", 0))
            .await
            .is_err()
    );
    assert!(
        observer
            .invoke(&query(worker_id, "reply", 0))
            .await
            .is_err()
    );
    assert_eq!(
        std::fs::read_to_string(root.join("effect.txt"))?
            .lines()
            .count(),
        1
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn search_live_command_log_and_read_through_completion() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let workspace = Workspace::new(root)?;
    let mut dispatcher = Dispatcher::new(&workspace, policy());
    dispatcher.attach_permissions(PermissionRequests::default());
    dispatcher.set_external_actions(Some(ExternalActions::new(tape(root, "owner")?)));
    let call = |name: &str, arguments: serde_json::Value| ToolCall {
        id: name.into(),
        name: name.into(),
        arguments: serde_json::from_value(arguments).unwrap(),
    };
    let ToolOutput::Data(start) = dispatcher.invoke(&call("shell", json!({
        "background": true,
        "script": "printf 'once\\n' >>effect.txt; printf '%070000d\\n' 1; printf 'MIDDLE ERROR\\n'; printf '%070000d\\n' 2; while [ ! -f release ]; do sleep 0.02; done; printf 'finished\\n'; exit 7"
    }))).await? else { panic!("expected background process") };
    let id = start["id"].as_u64().unwrap();
    let (attempt, cursor) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let ToolOutput::Data(live) = dispatcher
                .invoke(&call("process_output", json!({"id": id})))
                .await?
            else {
                panic!("expected live status")
            };
            if let Some(attempt) = live["diagnostics"]["attempt_id"].as_u64() {
                let ToolOutput::Data(page) = dispatcher
                    .invoke(&call(
                        "process_log",
                        json!({"attempt_id":attempt,"stream":"stdout","mode":"tail","lines":1}),
                    ))
                    .await?
                else {
                    panic!("expected tail")
                };
                if page["total_bytes"] == 140015 {
                    assert_eq!(page["live"], true);
                    return Ok::<_, Box<dyn Error>>((
                        attempt,
                        page["total_bytes"].as_u64().unwrap(),
                    ));
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await??;
    let search = call(
        "process_log",
        json!({"attempt_id":attempt,"stream":"stdout","mode":"search","query":"MIDDLE ERROR"}),
    );
    let ToolOutput::Data(found) = dispatcher.invoke(&search).await? else {
        panic!("expected matches")
    };
    assert!(
        found["matches"].to_string().contains("MIDDLE ERROR"),
        "{found}"
    );
    fs::write(root.join("release"), b"")?;
    let ToolOutput::Data(finished) = dispatcher
        .invoke(&call("process_wait", json!({"id":id})))
        .await?
    else {
        panic!("expected finished process")
    };
    assert_eq!(finished["exit_code"], 7);
    assert_eq!(finished["diagnostics"]["attempt_id"], attempt);
    let read = call(
        "process_log",
        json!({"attempt_id":attempt,"stream":"stdout","cursor":cursor}),
    );
    let ToolOutput::Data(page) = dispatcher.invoke(&read).await? else {
        panic!("expected continuation")
    };
    assert_eq!(page["text"], "finished\n");
    assert_eq!(page["complete"], true);
    drop(dispatcher);
    let mut observer = Dispatcher::new(&workspace, crate::tools::read_only_policy());
    observer.set_external_actions(Some(ExternalActions::new(tape(root, "owner")?)));
    let ToolOutput::Data(found) = observer.invoke(&search).await? else {
        panic!("expected archived matches")
    };
    assert!(
        found["matches"].to_string().contains("MIDDLE ERROR"),
        "{found}"
    );
    assert_eq!(fs::read_to_string(root.join("effect.txt"))?, "once\n");
    Ok(())
}

#[test]
fn killed_after_external_effect_recovers_unknown_without_replaying() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let mut child = CrashChild(
        Command::new(std::env::current_exe()?)
            .args(["--nocapture", "--exact", "attempt_tests::crash_fixture"])
            .env(CRASH_TEST_DIRECTORY, root)
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while !root.join("crash-boundary").exists() {
        assert!(
            child.0.try_wait()?.is_none(),
            "fixture exited before the crash boundary"
        );
        assert!(Instant::now() < deadline, "timed out waiting for fixture");
        thread::sleep(Duration::from_millis(20));
    }
    child.0.kill()?;
    assert!(!child.0.wait()?.success());

    let records = read_actions(root, "owner")?;
    let [turn, record] = records.as_slice() else {
        panic!("expected the turn and its command, got {records:?}")
    };
    assert_eq!(turn.kind, ExternalActionKind::Turn);
    assert_eq!(turn.status, ExternalActionStatus::OutcomeUnknown);
    assert_eq!(record.parent_id.as_ref(), Some(&turn.id));
    assert_eq!(record.status, ExternalActionStatus::OutcomeUnknown);
    assert_eq!(record.executor.as_deref(), Some("executor"));
    assert_eq!(record.command_id, Some(24));
    assert_eq!(record.tool_call_id.as_deref(), Some("tool-1"));
    assert_eq!(record.goal, Some((GoalId(17), GoalRevision(1))));
    // Another workspace cannot read this session's attempts.
    let other = tempfile::tempdir()?;
    let saved = SavedSessions::new(other.path(), environment(root))?;
    assert!(
        saved
            .external_actions(&SessionId::new("owner")?)?
            .is_empty()
    );
    assert!(read_actions(root, "other-session")?.is_empty());

    // Opening the session again reports both attempts and repeats nothing.
    let tape = tape(root, "owner")?;
    let recovery = ExternalActions::new(tape.clone()).recovery(tape.head()?)?;
    assert_eq!(recovery.unsettled, records);
    assert!(!recovery.latest_turn_cancelled);
    assert_eq!(read_actions(root, "owner")?, records);
    assert_eq!(
        fs::read_to_string(root.join("effect.txt"))?.trim(),
        "effect"
    );
    Ok(())
}

fn read_actions(directory: &Path, id: &str) -> Result<Vec<ExternalAction>, Box<dyn Error>> {
    Ok(SavedSessions::new(directory, environment(directory))?
        .external_actions(&SessionId::new(id)?)?)
}
