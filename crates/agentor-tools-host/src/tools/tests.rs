use std::fs;

use agentor_config::EditFormat;
use agentor_storage::{
    ChangeSetId, FileHistoryError, FileHistoryStore, FileVersionStore, HistoryPath,
    HistoryWorkspaceId, RecordedFileChange,
};

use super::*;

#[test]
fn team_snapshot_reads_once_per_step_and_keeps_distinct_revision_filters() {
    use agentor_agents::{
        AgentInstanceId, WorkGoal, WorkItem, WorkItemId, WorkItemSpec, WorkStatus,
    };
    use agentor_core::TeamWorkCounts;
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    let current = WorkGoal { id: 7, revision: 2 };
    let old = WorkGoal {
        revision: 1,
        ..current
    };
    let worker = AgentInstanceId("worker".into());
    let item = |id: &str, goal, status| WorkItem {
        spec: WorkItemSpec {
            id: WorkItemId(id.into()),
            expected_result: "private".into(),
            dependencies: Default::default(),
        },
        goal: Some(goal),
        requirement: Default::default(),
        status,
        artifacts: Vec::new(),
    };
    let mut reads = 0;
    let mut step = |status| {
        dispatcher
            .read_team_snapshot(Some(current), || {
                reads += 1;
                Ok(vec![
                    item("task", current, status),
                    item("open", current, WorkStatus::Open),
                    item("failed", current, WorkStatus::Failed(worker.clone())),
                    item("running", old, WorkStatus::Assigned(worker.clone())),
                    item("stale", old, WorkStatus::Submitted(worker.clone())),
                    item("other", WorkGoal { id: 8, ..current }, WorkStatus::Open),
                ])
            })
            .unwrap()
    };
    let (before, first) = step(WorkStatus::Assigned(worker.clone()));
    let (after, second) = step(WorkStatus::Submitted(worker.clone()));
    assert_eq!(reads, 2);
    assert_eq!(
        before,
        TeamWorkCounts {
            open: 1,
            assigned: 2,
            failed: 1,
            submitted: 0
        }
    );
    assert_eq!(
        after,
        TeamWorkCounts {
            assigned: 1,
            submitted: 1,
            ..before
        }
    );
    assert_ne!(first, second);
    for observation in [first, second] {
        assert!(observation.contains("stale"));
        assert!(!observation.contains("other"));
        assert!(!observation.contains("private"));
    }
    assert_eq!(
        dispatcher
            .read_team_snapshot(Some(current), || Err("unavailable".into()))
            .unwrap_err(),
        "unavailable"
    );
    dispatcher.local_only = true;
    assert_eq!(
        dispatcher
            .read_team_snapshot(Some(current), || panic!("unexpected board read"))
            .unwrap(),
        Default::default()
    );
}

#[tokio::test]
async fn session_yield_requires_opt_in_and_only_arms_a_live_local_process()
-> Result<(), Box<dyn Error>> {
    use agentor_tasks::{TaskInfo, TaskKind, TaskOutcome, TaskOwner};
    let directory = tempfile::tempdir()?;
    let workspace = Workspace::new(directory.path())?;
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    let (send, recv) = tokio::sync::oneshot::channel();
    let task = dispatcher.process_registry().spawn(
        TaskInfo {
            initiator: "shell".into(),
            owner: TaskOwner::Session("model".into()),
            parent: None,
            workspace: directory.path().to_owned(),
            kind: TaskKind::Process,
        },
        |_| async move {
            let _ = recv.await;
            TaskOutcome::Failed(json!({"exit_code":7,"stderr":"private"}))
        },
    );
    let id = task.id().0;
    let name = "session_yield";
    let args = json!({"process_id":id,"reason":"Review build"});
    let published = |d: &Dispatcher| {
        session_definitions(d.policy, EditFormat::Exact, &d.extensions(), None)
            .unwrap()
            .iter()
            .any(|tool| tool.name == name)
    };
    dispatcher.set_yield_allowed(true);
    assert!(!published(&dispatcher));
    assert!(invoke(&mut dispatcher, name, args.clone()).await.is_err());
    let mut session = Session::new("test".into(), String::new(), vec![]);
    dispatcher.enable_yield(&mut session)?;
    assert!(published(&dispatcher));
    dispatcher.set_yield_allowed(false);
    assert!(invoke(&mut dispatcher, name, args.clone()).await.is_err());
    dispatcher.set_yield_allowed(true);
    for invalid in [
        json!({"process_id":id+1,"reason":"missing"}),
        json!({"seconds":0,"reason":"zero"}),
        json!({"seconds":86401,"reason":"too long"}),
        json!({"process_id":id,"seconds":1,"reason":"mixed"}),
        json!({"agent_id":"unknown","reason":"no delegation"}),
        json!({"process_id":id,"reason":" "}),
    ] {
        assert!(invoke(&mut dispatcher, name, invalid).await.is_err());
    }
    assert!(!dispatcher.yield_pending());
    let armed = invoke(&mut dispatcher, name, args.clone()).await?;
    assert_eq!(armed["status"], "armed");
    assert_eq!(armed["wake_id"], id);
    assert!(invoke(&mut dispatcher, name, args.clone()).await.is_err());
    dispatcher.reset_turn();
    assert!(!dispatcher.yield_pending());
    dispatcher.set_yield_allowed(true);
    invoke(&mut dispatcher, name, args.clone()).await?;
    send.send(()).unwrap();
    task.wait().await;
    let Some((WakeTrigger::Process(handle), _)) = dispatcher.take_yield() else {
        panic!("expected process subscription");
    };
    assert_eq!(handle.id(), task.id());
    assert!(handle.snapshot().outcome.is_some());
    let ready = invoke(&mut dispatcher, name, args).await?;
    assert_eq!(ready["status"], "ready");
    assert_eq!(ready["process"]["exit_code"], 7);
    assert!(!ready.to_string().contains("private"));
    assert!(!dispatcher.yield_pending());
    Ok(())
}

#[tokio::test]
async fn wait_any_observes_first_ready_process_without_cancelling_the_other() {
    use agentor_tasks::{TaskInfo, TaskKind, TaskOutcome, TaskOwner};
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    let registry = dispatcher.process_registry();
    let info = || TaskInfo {
        initiator: "test".into(),
        owner: TaskOwner::Session("model".into()),
        parent: None,
        workspace: directory.path().to_owned(),
        kind: TaskKind::Process,
    };
    let (send, recv) = tokio::sync::oneshot::channel();
    let slow = registry.spawn(info(), |_| async move {
        let _ = recv.await;
        TaskOutcome::Completed(json!({"exit_code":0}))
    });
    let fast = registry.spawn(info(), |_| async {
        TaskOutcome::Failed(json!({"exit_code":7}))
    });
    let ids = json!({"id":slow.id().0, "also":[fast.id().0]});
    let first = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        invoke(&mut dispatcher, "process_wait", ids),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(first["id"], fast.id().0);
    assert_eq!(first["exit_code"], 7);
    send.send(()).unwrap();
    let other = invoke(&mut dispatcher, "process_wait", json!({"id":slow.id().0}))
        .await
        .unwrap();
    assert_eq!(other["exit_code"], 0);
}

#[tokio::test]
async fn dispatch_uses_current_source_across_batched_reads_and_workspace_maps() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let file = first.path().join("lib.rs");
    fs::write(&file, "fn old() {}\n").unwrap();
    fs::write(second.path().join("lib.rs"), "fn other() {}\n").unwrap();
    let workspace = Workspace::new(first.path()).unwrap();
    let second_workspace = Workspace::new(second.path()).unwrap();
    let mut first = Dispatcher::new(&workspace, read_only_policy());
    let mut fork = first.read_only_fork();
    let mut second = Dispatcher::new(&second_workspace, read_only_policy());
    let symbols = call("symbols", json!({"path":"lib.rs"}));
    assert_eq!(
        fork.invoke_inspection(&symbols).unwrap()["symbols"][0]["name"],
        "old"
    );
    assert_eq!(
        second.invoke_inspection(&symbols).unwrap()["symbols"][0]["name"],
        "other"
    );

    // A same-length external replacement must be visible before the next scan.
    fs::write(&file, "fn new() {}\n").unwrap();
    let map = invoke(&mut first, "project_map", json!({"paths":["lib.rs"]}))
        .await
        .unwrap();
    assert_eq!(map["files"][0]["result"]["symbols"][0]["name"], "new");
    let map = crate::project_map::build(&workspace, vec!["lib.rs".into()]).unwrap();
    assert_eq!(map[0].result.as_ref().unwrap().entries[0].name, "new");

    fs::remove_file(file).unwrap();
    let error = fork.invoke_inspection(&symbols).unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(
        second.invoke_inspection(&symbols).unwrap()["symbols"][0]["name"],
        "other"
    );
}

async fn invoke(
    dispatcher: &mut Dispatcher,
    name: &str,
    arguments: Value,
) -> Result<Value, Box<dyn Error>> {
    dispatcher
        .invoke(&call(name, arguments))
        .await
        .map(output_data)
}

fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: "test-call".into(),
        name: name.into(),
        arguments: serde_json::from_value(arguments).unwrap(),
    }
}

fn output_data(result: ToolOutput) -> Value {
    match result {
        ToolOutput::Data(value) => value,
        ToolOutput::Question(_) => panic!("expected file tool output"),
    }
}

fn policy(mode: PermissionMode) -> PermissionPolicy {
    PermissionPolicy::new(mode, DeletionPolicy::Deny, WorkspaceTrust::Undecided)
}

#[tokio::test]
async fn local_state_and_system_temp_need_no_path_approval() {
    let directory = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::ReadWrite));
    let local = ".agentor/local/fixture.txt";
    let temp = scratch.path().join("fixture.txt");
    for path in [std::path::Path::new(local), temp.as_path()] {
        invoke(
            &mut dispatcher,
            "write",
            json!({"path":path,"text":"sample"}),
        )
        .await
        .unwrap();
        let value = invoke(
            &mut dispatcher,
            "grep",
            json!({"directory":path,"pattern":"sample"}),
        )
        .await
        .unwrap();
        assert_eq!(value["lines"][0]["text"], "sample");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn external_path_requires_one_explicit_approval_even_in_bypass() {
    use agentor_protocol::{PermissionOperation, PermissionResponse};
    use std::{os::unix::fs::symlink, path::PathBuf, time::Duration};

    let directory = tempfile::tempdir().unwrap();
    symlink("/", directory.path().join("external")).unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    let args = json!({"path":"external"});
    assert!(invoke(&mut dispatcher, "read", args.clone()).await.is_err());

    let permissions = PermissionRequests::default();
    dispatcher.attach_permissions(permissions.clone());
    for decision in [
        PermissionResponse::Deny,
        PermissionResponse::Approve,
        PermissionResponse::Deny,
    ] {
        let mut requests = permissions.subscribe();
        let approve = decision == PermissionResponse::Approve;
        let resolve = async {
            let pending = tokio::time::timeout(Duration::from_secs(2), requests.changed())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(
                pending[0].operation,
                PermissionOperation::ExternalPaths {
                    tool: "read".into(),
                    paths: vec![PathBuf::from("/")],
                    access: agentor_protocol::PathAccess::Read,
                    scopes: vec![],
                }
            );
            permissions.resolve(pending[0].id, decision).unwrap();
        };
        let (result, ()) = tokio::join!(invoke(&mut dispatcher, "read", args.clone()), resolve);
        assert_eq!(result.is_ok(), approve);
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn model_shell_can_omit_the_executable_path() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    dispatcher.attach_permissions(PermissionRequests::default());
    let script = if cfg!(windows) {
        "Write-Output 'default shell'"
    } else {
        "printf '%s\\n' 'default shell'"
    };
    for args in [
        json!({"script":script}),
        json!({"script":script, "shell":""}),
    ] {
        let result = invoke(&mut dispatcher, "shell", args).await.unwrap();
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(
            result["stdout"]["text"].as_str().unwrap().trim(),
            "default shell"
        );
    }
    assert!(
        invoke(
            &mut dispatcher,
            "shell",
            json!({"script":script, "shell":"unsupported-shell"})
        )
        .await
        .is_err()
    );
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn empty_shell_still_requires_command_approval() {
    use agentor_protocol::{PermissionOperation, PermissionResponse};

    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::ReadWrite));
    let permissions = PermissionRequests::default();
    dispatcher.attach_permissions(permissions.clone());
    let mut requests = permissions.subscribe();
    let invocation = invoke(
        &mut dispatcher,
        "shell",
        json!({"script":"echo approval", "shell":""}),
    );
    let deny = async {
        let pending = requests.changed().await.unwrap();
        assert!(matches!(
            &pending[0].operation,
            PermissionOperation::LocalCommand { .. }
        ));
        permissions
            .resolve(pending[0].id, PermissionResponse::Deny)
            .unwrap();
    };
    let (result, ()) = tokio::join!(invocation, deny);
    assert!(result.is_err());
}

#[cfg(windows)]
#[tokio::test]
async fn powershell_round_trips_bomless_project_text() {
    let directory = tempfile::tempdir().unwrap();
    let source = "/// Проверка фоновой задачи · ✓";
    fs::write(directory.path().join("source.rs"), source).unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    dispatcher.attach_permissions(PermissionRequests::default());
    let result = invoke(
        &mut dispatcher,
        "shell",
        json!({"script":"Get-Content source.rs | Select-Object -First 1"}),
    )
    .await
    .unwrap();
    assert_eq!(result["stdout"]["text"].as_str().unwrap().trim(), source);
    assert_eq!(result["stderr"]["text"], "");
}

#[tokio::test]
async fn directory_read_and_scoped_search_are_model_tools() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("src")).unwrap();
    fs::write(
        directory.path().join("src/main.txt"),
        "before\nNEEDLE\nafter\n",
    )
    .unwrap();
    fs::write(directory.path().join("outside.txt"), "NEEDLE").unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, read_only_policy());
    let page = invoke(
        &mut dispatcher,
        "read",
        json!({"path":".", "after":"outside.txt"}),
    )
    .await
    .unwrap();
    assert_eq!(page["entries"], json!([{"name":"src","kind":"directory"}]));
    let paths = invoke(
        &mut dispatcher,
        "glob",
        json!({"pattern":"*.txt","directory":"src"}),
    )
    .await
    .unwrap();
    assert_eq!(
        paths["paths"],
        json!([std::path::Path::new("src")
            .join("main.txt")
            .to_string_lossy()])
    );
    let hits = invoke(
        &mut dispatcher,
        "grep",
        json!({"pattern":"needle","directory":"src","case_insensitive":true,"context":1}),
    )
    .await
    .unwrap();
    let hits = hits["lines"].as_array().unwrap();
    assert_eq!(hits.len(), 3);
    assert_eq!(
        hits.iter()
            .map(|line| line["matched"].as_bool().unwrap())
            .collect::<Vec<_>>(),
        [false, true, false]
    );
}

#[tokio::test]
async fn ordinary_reads_normalize_reversed_line_bounds() {
    let directory = tempfile::tempdir().unwrap();
    let source = (1..=230).map(|n| format!("line {n}\n")).collect::<String>();
    fs::write(directory.path().join("source.txt"), source).unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    let page = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"source.txt", "start_line":220, "end_line":100}),
    )
    .await
    .unwrap();
    let lines = page["lines"].as_array().unwrap();
    assert_eq!(lines.first().unwrap()["number"], 100);
    assert_eq!(lines.last().unwrap()["number"], 220);
    assert!(page["argument_adjustments"].is_array());

    let batch = invoke(
        &mut dispatcher,
        "read_batch",
        json!({"paths":["source.txt"], "start_line":180, "end_line":140}),
    )
    .await
    .unwrap();
    let lines = batch["results"][0]["result"]["lines"].as_array().unwrap();
    assert_eq!(lines.first().unwrap()["number"], 140);
    assert_eq!(lines.last().unwrap()["number"], 180);
    assert!(batch["argument_adjustments"].is_array());

    // The snapshot model is gone: unknown read options are rejected outright.
    for args in [
        json!({"path":"source.txt", "for_edit":true, "start_line":220, "end_line":100}),
        json!({"path":"source.txt", "start_line":1, "end_line":0}),
        json!({"path":"source.txt", "snapshot_id":"a".repeat(32)}),
        json!({"path":"source.txt", "if_unchanged":"a".repeat(32)}),
    ] {
        assert!(invoke(&mut dispatcher, "read", args).await.is_err());
    }
}

#[tokio::test]
async fn read_rejects_ambiguous_cursors() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("source.txt"), "first\nsecond\n").unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    for args in [
        json!({"path":"source.txt", "after":"nonempty", "start_byte":1}),
        json!({"path":"source.txt", "start_byte":1, "end_line":1}),
    ] {
        assert!(invoke(&mut dispatcher, "read", args).await.is_err());
    }
    let page = invoke(&mut dispatcher, "read", json!({"path":"source.txt"}))
        .await
        .unwrap();
    assert_eq!(page["lines"][0]["text"], "first");
}

#[tokio::test]
async fn patch_combines_repeated_file_entries_without_weakening_validation() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::write(root.join("file.txt"), "alpha\nbeta\n").unwrap();
    let workspace = Workspace::new(root).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    let conflict = json!({"files":[
        {"path":"file.txt", "changes":[{"old":"alpha", "new":"one"}]},
        {"path":"file.txt", "changes":[{"old":"one", "new":"two"}]}
    ]});
    assert!(
        invoke(&mut dispatcher, "apply_patch", conflict)
            .await
            .is_err()
    );
    assert_eq!(
        fs::read_to_string(root.join("file.txt")).unwrap(),
        "alpha\nbeta\n"
    );
    let patch = json!({"files":[
        {"path":"file.txt", "changes":[{"old":"alpha", "new":"one"}]},
        {"path":"file.txt", "changes":[{"old":"beta", "new":"two"}]}
    ]});
    let result = invoke(&mut dispatcher, "apply_patch", patch).await.unwrap();
    assert!(result["argument_adjustments"].is_array());
    assert_eq!(
        fs::read_to_string(root.join("file.txt")).unwrap(),
        "one\ntwo\n"
    );
}

#[test]
fn automatic_delegation_catalog_lists_only_configured_profiles() {
    for names in [
        vec![],
        vec!["reviewer".to_owned(), "implementer".to_owned()],
    ] {
        let definitions = session_definitions(
            read_only_policy(),
            EditFormat::Exact,
            &Extensions {
                delegation: true,
                automatic_delegation: true,
                worker_profiles: names.clone(),
                ..Extensions::default()
            },
            None,
        )
        .unwrap();
        let tool = definitions
            .iter()
            .find(|tool| tool.name == "agent_start")
            .unwrap();
        let profile = tool.parameters["properties"].get("profile");
        if names.is_empty() {
            assert!(profile.is_none());
        } else {
            assert_eq!(profile.unwrap()["enum"], json!(names));
        }
        assert!(tool.description.as_deref().unwrap().contains("inherit"));
    }
}

/// A limited session must still tell the model that research workers exist and
/// why implementation is unavailable; replacing the text with "Research only: ..."
/// made models that read preconditions as prohibitions stop delegating at all.
#[test]
fn limited_sessions_keep_when_to_use_and_state_the_missing_access() {
    let trusted = PermissionPolicy::new(
        PermissionMode::ReadWrite,
        DeletionPolicy::Deny,
        WorkspaceTrust::Trusted,
    );
    let untrusted_read_only = PermissionPolicy::new(
        PermissionMode::ReadOnly,
        DeletionPolicy::Deny,
        WorkspaceTrust::Undecided,
    );
    for (policy, automatic, project_services, expected) in [
        (trusted, true, true, None),
        (untrusted_read_only, true, true, Some("workspace trust")),
        (
            PermissionPolicy::new(
                PermissionMode::ReadOnly,
                DeletionPolicy::Deny,
                WorkspaceTrust::Trusted,
            ),
            true,
            true,
            Some("write access"),
        ),
        (trusted, true, false, Some("project session")),
        (trusted, false, true, Some("delegation is disabled")),
    ] {
        let tool = session_definitions(
            policy,
            EditFormat::Exact,
            &Extensions {
                delegation: true,
                automatic_delegation: automatic,
                project_services,
                ..Extensions::default()
            },
            None,
        )
        .unwrap()
        .into_iter()
        .find(|tool| tool.name == "agent_start")
        .unwrap();
        let description = tool.description.as_deref().unwrap();
        assert!(description.contains("## When to use"), "{description}");
        assert!(description.contains("inherit"), "{description}");
        match expected {
            Some(reason) => {
                assert!(
                    description.contains("research workers only"),
                    "{description}"
                );
                assert!(description.contains(reason), "{description}");
                assert!(
                    !description.contains("Research only:"),
                    "blanket replacement hides research: {description}"
                );
            }
            None => assert!(
                !description.contains("research workers only"),
                "{description}"
            ),
        }
    }
}

#[tokio::test]
async fn path_mutations_require_the_known_version_and_never_clobber() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::write(root.join("source.txt"), "original").unwrap();
    fs::write(root.join("occupied.txt"), "unrelated").unwrap();
    let workspace = Workspace::new(root).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    invoke(&mut dispatcher, "mkdir", json!({"path":"nested"}))
        .await
        .unwrap();
    // A move needs the version this session read.
    assert!(
        invoke(
            &mut dispatcher,
            "move",
            json!({"path":"source.txt","destination":"occupied.txt"})
        )
        .await
        .is_err()
    );
    invoke(&mut dispatcher, "read", json!({"path":"source.txt"}))
        .await
        .unwrap();
    assert!(
        invoke(
            &mut dispatcher,
            "move",
            json!({"path":"source.txt","destination":"occupied.txt"})
        )
        .await
        .is_err()
    );
    assert_eq!(
        fs::read_to_string(root.join("occupied.txt")).unwrap(),
        "unrelated"
    );
    invoke(
        &mut dispatcher,
        "move",
        json!({"path":"source.txt","destination":"nested/moved.txt"}),
    )
    .await
    .unwrap();
    assert!(!root.join("source.txt").exists());
    let moved = root.join("nested/moved.txt");
    assert_eq!(fs::read_to_string(&moved).unwrap(), "original");
    // The known version carries over to the destination.
    fs::write(&moved, "newer").unwrap();
    let error = invoke(
        &mut dispatcher,
        "delete",
        json!({"path":"nested/moved.txt"}),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("stale_read"));
    invoke(&mut dispatcher, "read", json!({"path":"nested/moved.txt"}))
        .await
        .unwrap();
    invoke(
        &mut dispatcher,
        "delete",
        json!({"path":"nested/moved.txt"}),
    )
    .await
    .unwrap();
    assert!(!moved.exists());
}

#[tokio::test]
async fn deletion_approval_rechecks_the_version_after_the_user_decides() {
    use agentor_protocol::{PermissionOperation, PermissionResponse};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("file.txt");
    fs::write(&path, "original").unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(
        &workspace,
        PermissionPolicy::new(
            PermissionMode::ReadWrite,
            DeletionPolicy::RequireConfirmation,
            WorkspaceTrust::Undecided,
        ),
    );
    let permissions = PermissionRequests::default();
    dispatcher.attach_permissions(permissions.clone());
    let mut requests = permissions.subscribe();
    invoke(&mut dispatcher, "read", json!({"path":"file.txt"}))
        .await
        .unwrap();
    let run = invoke(&mut dispatcher, "delete", json!({"path":"file.txt"}));
    let approve = async {
        let pending = requests.changed().await.unwrap();
        assert!(
            matches!(&pending[0].operation, PermissionOperation::DeleteFile { path, .. } if path.ends_with("file.txt"))
        );
        fs::write(&path, "replacement").unwrap();
        permissions
            .resolve(pending[0].id, PermissionResponse::Approve)
            .unwrap();
    };
    let (result, ()) = tokio::join!(run, approve);
    assert!(result.unwrap_err().to_string().contains("stale_read"));
    assert_eq!(fs::read_to_string(path).unwrap(), "replacement");
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn model_exec_from_writable_session_requires_one_exact_approval() {
    use agentor_protocol::{PermissionOperation, PermissionResponse};

    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::ReadWrite));
    let permissions = PermissionRequests::default();
    dispatcher.attach_permissions(permissions.clone());
    let mut requests = permissions.subscribe();
    #[cfg(windows)]
    let (program, args) = (
        std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32/WindowsPowerShell/v1.0/powershell.exe"),
        vec![
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Write-Output 'approved'",
        ],
    );
    #[cfg(unix)]
    let (program, args) = (std::path::PathBuf::from("/bin/echo"), vec!["approved"]);
    let invocation = invoke(
        &mut dispatcher,
        "exec",
        json!({"program":program,"args":args}),
    );
    let approval = async {
        let pending = requests.changed().await.unwrap();
        assert!(
            matches!(&pending[0].operation, PermissionOperation::LocalCommand { program: exact_program, args: exact_args, .. }
            if exact_program == &program && exact_args.iter().map(|arg| arg.to_str().unwrap()).eq(args.iter().copied()))
        );
        permissions
            .resolve(pending[0].id, PermissionResponse::Approve)
            .unwrap();
    };
    let (result, ()) = tokio::join!(invocation, approval);
    let result = result.unwrap();
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(
        result["stdout"]["text"].as_str().unwrap().trim(),
        "approved"
    );
    assert!(requests.snapshot().is_empty());
}

#[cfg(any(
    windows,
    all(target_os = "linux", not(target_env = "musl")),
    target_os = "macos"
))]
#[tokio::test]
async fn model_can_write_to_a_terminal_and_get_its_output() {
    let _serial = super::TERMINAL_TESTS.lock().await;
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    dispatcher.attach_permissions(PermissionRequests::default());
    #[cfg(unix)]
    let script = "IFS= read -r line; printf 'RECEIVED:%s\\n' \"$line\"";
    #[cfg(windows)]
    let script = "$line = Read-Host 'Input'; Write-Output ('RECEIVED:' + $line)";
    let start = invoke(
        &mut dispatcher,
        "shell",
        json!({"script":script,"pty":true}),
    )
    .await
    .unwrap();
    let id = &start["id"];
    invoke(
        &mut dispatcher,
        "process_resize",
        json!({"id":id,"rows":30,"columns":90}),
    )
    .await
    .unwrap();
    invoke(
        &mut dispatcher,
        "process_input",
        json!({"id":id,"text":"fixture\r"}),
    )
    .await
    .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        invoke(&mut dispatcher, "process_wait", json!({"id":id})),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result["success"], true, "{result}");
    assert!(
        result["terminal"]["text"]
            .as_str()
            .unwrap()
            .contains("RECEIVED:fixture"),
        "{result}"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn cmd_terminal_starts_in_the_workspace() {
    let _serial = super::TERMINAL_TESTS.lock().await;
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    fs::write(
        directory.path().join("cwd-fixture.txt"),
        "CWD_FIXTURE_PRESENT",
    )
    .unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    dispatcher.attach_permissions(PermissionRequests::default());
    let program =
        std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/cmd.exe");
    let start = invoke(
        &mut dispatcher,
        "exec",
        json!({"program":program,"args":["/d"],"pty":true}),
    )
    .await
    .unwrap();
    invoke(
        &mut dispatcher,
        "process_input",
        json!({"id":start["id"],"text":"type cwd-fixture.txt\rexit\r"}),
    )
    .await
    .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        invoke(&mut dispatcher, "process_wait", json!({"id":start["id"]})),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result["success"], true, "{result}");
    assert!(
        result["terminal"]["text"]
            .as_str()
            .unwrap()
            .contains("CWD_FIXTURE_PRESENT"),
        "{result}"
    );
}

#[test]
fn related_tools_require_an_actual_handle() {
    assert_eq!(
        super::followup_tools("shell", &json!({"id":0})),
        &["process_output", "process_wait"]
    );
    assert_eq!(
        super::followup_tools("mcp_call", &json!({"mcp_result":"id"})),
        &["mcp_result"]
    );
    assert!(super::followup_tools("exec", &json!({"exit_code":0})).is_empty());
}

#[test]
fn related_schemas_follow_process_and_worker_results() {
    use super::followup_tools;

    assert_eq!(
        followup_tools("shell", &json!({"id":0,"pty":true})),
        ["process_input", "process_output", "process_wait"]
    );
    assert_eq!(
        followup_tools(
            "process_wait",
            &json!({"id":0,"exit_code":7,"diagnostics":{"attempt_id":42}})
        ),
        ["process_log"]
    );
    assert_eq!(
        followup_tools("agent_start", &json!({"id":"worker","status":"started"})),
        ["agent_status", "agent_wait"]
    );
    assert_eq!(
        followup_tools(
            "agent_wait",
            &json!({"id":"worker","work":{"review":"submitted","partial":false,"ready":true},"reply_diagnostics":{"attempt_id":43}})
        ),
        ["agent_diff", "agent_publish", "agent_reply"]
    );
    let published = json!({"work":{"review":"submitted","partial":false,"published":true}});
    assert_eq!(
        followup_tools("agent_publish", &published),
        ["agent_diff", "agent_accept"]
    );
    assert!(
        followup_tools(
            "agent_publish",
            &json!({"status":"partial_publication","retry_safe":false})
        )
        .is_empty()
    );
    assert!(
        followup_tools(
            "agent_status",
            &json!({"id":"worker","stale":true,"work":published["work"]})
        )
        .is_empty()
    );
    assert!(followup_tools("read", &json!({"diagnostics":{"attempt_id":42}})).is_empty());
}

#[test]
fn catalog_excludes_unauthorized_coding_followups() {
    let extensions = super::catalog::Extensions {
        delegation: true,
        ..Default::default()
    };
    for (mode, trust, allowed) in [
        (PermissionMode::ReadOnly, WorkspaceTrust::Trusted, false),
        (PermissionMode::Bypass, WorkspaceTrust::Undecided, false),
        (PermissionMode::ReadWrite, WorkspaceTrust::Trusted, true),
    ] {
        let policy = PermissionPolicy::new(mode, DeletionPolicy::Deny, trust);
        let tools =
            super::catalog::session_definitions(policy, EditFormat::Exact, &extensions, None)
                .unwrap();
        assert!(tools.iter().any(|tool| tool.name == "agent_status"));
        for name in [
            "agent_diff",
            "agent_publish",
            "agent_accept",
            "agent_cleanup",
        ] {
            assert_eq!(
                tools.iter().any(|tool| tool.name == name),
                allowed,
                "{name}"
            );
        }
    }
}

#[tokio::test]
async fn tool_list_pages_do_not_select_schemas() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    let first = invoke(&mut dispatcher, "tool_list", json!({}))
        .await
        .unwrap();
    let total = first["total"].as_u64().unwrap();
    let mut page = first;
    let mut names = Vec::new();
    loop {
        let tools = page["tools"].as_array().unwrap();
        assert!(!tools.is_empty());
        names.extend(
            tools
                .iter()
                .map(|tool| tool["name"].as_str().unwrap().to_owned()),
        );
        assert!(names.len() as u64 <= total);
        if page["next_after"].is_null() {
            break;
        }
        page = invoke(
            &mut dispatcher,
            "tool_list",
            json!({"after":page["next_after"]}),
        )
        .await
        .unwrap();
    }
    assert_eq!(names.len() as u64, total);
    assert!(names.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(dispatcher.take_selected_tools().is_none());
}

#[tokio::test]
async fn patch_checks_all_members_before_writing() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::write(root.join("a.txt"), "alpha\nbeta\n").unwrap();
    fs::write(root.join("b.txt"), "gamma\n").unwrap();
    let workspace = Workspace::new(root).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::ReadWrite));
    let patch = |old| {
        json!({"files":[
            {"path":"a.txt","changes":[{"old":"alpha","new":"ALPHA"}]},
            {"path":"b.txt","changes":[{"old":old,"new":"GAMMA"}]}
        ]})
    };
    assert!(
        invoke(&mut dispatcher, "apply_patch", patch("missing"))
            .await
            .is_err()
    );
    assert_eq!(
        fs::read_to_string(root.join("a.txt")).unwrap(),
        "alpha\nbeta\n"
    );
    let result = invoke(&mut dispatcher, "apply_patch", patch("gamma"))
        .await
        .unwrap();
    assert_eq!(result["written"], json!(["a.txt", "b.txt"]));
    // A version the session wrote itself is known, so write may replace it.
    invoke(
        &mut dispatcher,
        "write",
        json!({"path":"a.txt","text":"new"}),
    )
    .await
    .unwrap();
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "new");
}

#[tokio::test]
async fn read_only_hides_and_rejects_file_mutations() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let target = directory.path().join("existing.txt");
    fs::write(&target, "old").unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, read_only_policy());
    let result = invoke(&mut dispatcher, "read", json!({"path":"existing.txt"}))
        .await
        .unwrap();
    assert_eq!(result["lines"][0]["text"], "old");

    let catalog = definitions().unwrap();
    let names = catalog
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "read",
            "read_batch",
            "glob",
            "grep",
            "view_image",
            "symbols",
            "project_map",
            "tool_search",
            "tool_list",
            "skills_list",
            "skill_read",
            "artifact_write",
            "artifact_read",
            "artifact_list",
            "web_search",
            "web_fetch",
            "github_search_repos",
            "web_download",
            "question",
            "process_log",
            "agent_reply",
        ]
    );
    // `session_goal` belongs to the runtime host and is not part of the
    // standalone catalog.
    assert!(catalog.iter().all(|tool| tool.name != "session_goal"));
    assert!(
        catalog[0].parameters["properties"]
            .get("for_edit")
            .is_none()
    );
    for (name, args) in [
        ("write", json!({"path":"new.txt", "text":"new"})),
        (
            "edit",
            json!({"path":"existing.txt", "changes":[{"old":"old", "new":"new"}]}),
        ),
    ] {
        let error = invoke(&mut dispatcher, name, args).await.unwrap_err();
        assert_eq!(
            error.downcast::<io::Error>().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
    assert!(!directory.path().join("new.txt").exists());
    assert_eq!(fs::read_to_string(target).unwrap(), "old");
}

#[tokio::test]
async fn command_discovery_respects_worker_role_and_permissions() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let writable = policy(PermissionMode::ReadWrite);
    let mut worker = Dispatcher::new(&workspace, writable)
        .for_coding_worker(directory.path())
        .local_only();
    for dispatcher in [&mut worker, &mut Dispatcher::new(&workspace, writable)] {
        let coding = dispatcher.coding_project.is_some();
        let mut extensions = dispatcher.extensions();
        extensions.mailbox = true;
        let tools = session_definitions(writable, EditFormat::Exact, &extensions, None).unwrap();
        assert_eq!(tools.iter().any(|tool| tool.name == "team_claim"), !coding);
        for name in ["shell", "exec"] {
            let tool = tools.iter().find(|tool| tool.name == name).unwrap();
            for option in ["background", "pty"] {
                assert_eq!(tool.parameters["properties"].get(option).is_none(), coding);
            }
            assert_eq!(
                tool.description.as_ref().unwrap().contains("Foreground"),
                coding
            );
        }
        assert_eq!(
            tools.iter().any(|tool| tool.name == "process_wait"),
            !coding
        );
    }
    let data = invoke(
        &mut worker,
        "tool_search",
        json!({"names":["process_wait", "exec", "web_search", "typo"]}),
    )
    .await
    .unwrap();
    assert_eq!(
        data["unavailable"],
        json!(["process_wait", "web_search", "typo"])
    );
    let details = &data["unavailable_details"];
    assert_eq!(details[0]["code"], "role_restricted");
    assert_eq!(details[1]["code"], "role_restricted");
    assert_eq!(details[2]["code"], "unknown_tool");
    assert_eq!(worker.take_selected_tools().unwrap(), ["exec"]);

    let mut reader = Dispatcher::new(&workspace, read_only_policy());
    let data = invoke(
        &mut reader,
        "tool_search",
        json!({"names":["shell", "edit", "memory_search"]}),
    )
    .await
    .unwrap();
    let details = &data["unavailable_details"];
    assert_eq!(details[0]["code"], "read_only");
    assert_eq!(details[1]["code"], "read_only");
    assert_eq!(details[2]["code"], "not_enabled");
    assert!(reader.take_selected_tools().unwrap().is_empty());
}

#[tokio::test]
async fn local_only_hides_and_rejects_all_external_web_tools() {
    let web_tools = [
        "web_search",
        "web_fetch",
        "web_download",
        "github_search_repos",
    ];
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut ordinary = Dispatcher::new(&workspace, read_only_policy());
    let mut local = Dispatcher::new(&workspace, read_only_policy()).local_only();

    let all_tools = session_definitions(
        read_only_policy(),
        EditFormat::Exact,
        &ordinary.extensions(),
        None,
    )
    .unwrap();
    let local_tools = session_definitions(
        read_only_policy(),
        EditFormat::Exact,
        &local.extensions(),
        None,
    )
    .unwrap();
    assert_eq!(
        local_tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        all_tools
            .iter()
            .map(|tool| tool.name.as_str())
            .filter(|name| !web_tools.contains(name))
            .collect::<Vec<_>>()
    );

    let discovery = json!({"names":web_tools});
    let result = invoke(&mut local, "tool_search", discovery.clone())
        .await
        .unwrap();
    assert_eq!(result["unavailable"], json!(web_tools));
    assert_eq!(result["loaded"], json!([]));
    assert_eq!(local.take_selected_tools(), Some(Vec::new()));
    let result = invoke(&mut ordinary, "tool_search", discovery)
        .await
        .unwrap();
    assert_eq!(result["unavailable"], json!([]));
    assert_eq!(ordinary.take_selected_tools().unwrap(), web_tools);

    // Missing arguments keep ordinary calls offline and distinguish policy from validation.
    for name in web_tools {
        let denied = invoke(&mut local, name, json!({})).await.unwrap_err();
        assert_eq!(
            denied.downcast::<io::Error>().unwrap().kind(),
            io::ErrorKind::PermissionDenied,
            "{name}"
        );
        let invalid = invoke(&mut ordinary, name, json!({})).await.unwrap_err();
        assert_eq!(
            invalid.downcast::<io::Error>().unwrap().kind(),
            io::ErrorKind::InvalidInput,
            "{name}"
        );
    }
}

#[tokio::test]
async fn writable_modes_can_create_and_replace_versions_the_session_knows() {
    for mode in [PermissionMode::ReadWrite, PermissionMode::Bypass] {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let policy = policy(mode);
        let catalog = definitions_for(policy, EditFormat::Exact).unwrap();
        let names = catalog
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>();
        let mut expected = vec![
            "read",
            "read_batch",
            "glob",
            "grep",
            "view_image",
            "symbols",
            "project_map",
            "tool_search",
            "tool_list",
            "skills_list",
            "skill_read",
            "artifact_write",
            "artifact_read",
            "artifact_list",
            "web_search",
            "web_fetch",
            "github_search_repos",
            "web_download",
            "question",
            "write",
            "edit",
            "apply_patch",
            "mkdir",
            "move",
        ];
        if mode == PermissionMode::Bypass {
            expected.push("delete");
        }
        expected.extend([
            "exec",
            "shell",
            "process_status",
            "process_output",
            "process_wait",
            "process_stop",
            "process_input",
            "process_resize",
            "process_log",
            "agent_reply",
        ]);
        // `session_goal` is supplied by the runtime host, not by this crate.
        assert!(names.iter().all(|name| *name != "session_goal"));
        assert_eq!(names, expected);
        assert!(
            catalog[0].parameters["properties"]
                .get("for_edit")
                .is_none()
        );

        let mut dispatcher = Dispatcher::new(&workspace, policy);
        invoke(
            &mut dispatcher,
            "write",
            json!({"path":"new.txt", "text":"created"}),
        )
        .await
        .unwrap();
        // The session wrote this version, so it may replace it without a read.
        invoke(
            &mut dispatcher,
            "write",
            json!({"path":"new.txt", "text":"rewritten"}),
        )
        .await
        .unwrap();
        assert_eq!(
            fs::read_to_string(directory.path().join("new.txt")).unwrap(),
            "rewritten"
        );
        // A file created elsewhere is not known and cannot be overwritten blind.
        fs::write(directory.path().join("external.txt"), "user text").unwrap();
        let error = invoke(
            &mut dispatcher,
            "write",
            json!({"path":"external.txt", "text":"overwrite"}),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("read"));
        assert_eq!(
            fs::read_to_string(directory.path().join("external.txt")).unwrap(),
            "user text"
        );
    }
}

#[tokio::test]
async fn edits_apply_to_the_live_file_without_a_prior_read() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let path = directory.path().join("build.rs");
    fs::write(&path, "before\r\nfooter\r\n").unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::ReadWrite));
    let edit = |old, new| json!({"path":"build.rs","changes":[{"old":old,"new":new}]});
    // An edit needs no read and matches the current file.
    invoke(&mut dispatcher, "edit", edit("before", "after"))
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "after\r\nfooter\r\n");
    // A snapshot argument is no longer accepted.
    let mut stale = edit("footer", "changed");
    stale["snapshot_id"] = json!("0".repeat(32));
    assert!(invoke(&mut dispatcher, "edit", stale).await.is_err());
    // An external change is kept: the edit applies to the live file.
    fs::write(&path, "after\r\nexternal\r\n").unwrap();
    invoke(&mut dispatcher, "edit", edit("after", "again"))
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "again\r\nexternal\r\n");
    // A no-longer-matching old is rejected and nothing is written.
    assert!(
        invoke(&mut dispatcher, "edit", edit("after", "x"))
            .await
            .is_err()
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "again\r\nexternal\r\n");
}

#[tokio::test]
async fn hashline_edits_use_labels_from_the_latest_read() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let path = directory.path().join("notes.txt");
    fs::write(&path, "same\r\nsame\r\ntail").unwrap();
    let permissions = policy(PermissionMode::ReadWrite);
    let mut dispatcher = Dispatcher::new(&workspace, permissions).with_editing(Editing {
        format: EditFormat::Hashline,
    });
    let page = invoke(&mut dispatcher, "read", json!({"path":"notes.txt"}))
        .await
        .unwrap();
    let lines = &page["lines"];
    assert_eq!(lines[1]["text"], "same\r\n");
    assert_ne!(lines[0]["label"], lines[1]["label"]);
    let label = &lines[1]["label"];
    let mut args = json!({"path":"notes.txt",
        "changes":[{"first":label, "last":"0#invalid", "new":"new\r\n"}]});
    assert!(
        invoke(&mut dispatcher, "edit", args.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("label")
    );
    assert_eq!(fs::read(&path).unwrap(), b"same\r\nsame\r\ntail");
    args["changes"][0]["last"] = label.clone();
    assert_eq!(
        invoke(&mut dispatcher, "edit", args.clone()).await.unwrap()["status"],
        "edited"
    );
    assert_eq!(fs::read(path).unwrap(), b"same\r\nnew\r\ntail");
    // The label was bound to the version it was issued from.
    assert!(invoke(&mut dispatcher, "edit", args).await.is_err());
}

#[tokio::test]
async fn edit_reads_a_large_file_without_paging_the_whole_text() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    fs::write(
        directory.path().join("large.txt"),
        format!("x{}target", "я".repeat(128 * 1024)),
    )
    .unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    invoke(
        &mut dispatcher,
        "edit",
        json!({"path":"large.txt", "changes":[{"old":"target", "new":"updated"}]}),
    )
    .await
    .unwrap();
    assert!(
        fs::read_to_string(directory.path().join("large.txt"))
            .unwrap()
            .ends_with("updated")
    );
    let page = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"large.txt", "start_line":1}),
    )
    .await
    .unwrap();
    assert!(page.get("snapshot_id").is_none());
}

#[tokio::test]
async fn ranged_edits_record_the_full_versions_in_history() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("large.txt");
    let workspace = Workspace::new(directory.path()).unwrap();
    let prefix = "line\r\n".repeat(200);
    let tail = format!("{}\r\nfooter", "я".repeat(512 * 1024));
    let text = format!("{prefix}target\r\n{tail}");

    for format in [EditFormat::Exact, EditFormat::Hashline] {
        fs::write(&path, &text).unwrap();
        let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::ReadWrite))
            .with_editing(Editing { format });
        let request = json!({"path":"large.txt", "start_line":201});
        let page = invoke(&mut dispatcher, "read", request.clone())
            .await
            .unwrap();
        // The page starts at line 201 and shows the target line. How far it
        // reaches and how it renders line endings is the reader's business,
        // covered in `agentor-tools`; here only the label matters.
        assert!(
            page["lines"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("target")
        );
        let change = match format {
            EditFormat::Exact => json!({"old":"target\r\n", "new":"updated\r\n"}),
            EditFormat::Hashline => {
                let label = page["lines"][0]["label"].as_str().unwrap();
                assert!(label.starts_with("201#"));
                json!({"first":label, "last":label, "new":"updated\r\n"})
            }
        };
        let edit = json!({"path":"large.txt", "changes":[change]});

        // History records the exact before and after bytes of the whole file,
        // not the page the model saw. An exact edit applies to the live file
        // even after an external change elsewhere; a hashline label is bound
        // to the version it was read from, so that format edits the same bytes.
        let external = match format {
            EditFormat::Exact => tail.replace("footer", "external change"),
            EditFormat::Hashline => tail.clone(),
        };
        fs::write(&path, format!("{prefix}target\r\n{external}")).unwrap();
        let mut stores = HistoryTestStores::new();
        stores
            .invoke(&mut dispatcher, "large-edit", "edit", edit)
            .await
            .unwrap();
        let entries = stores.entries("large.txt");
        let [entry] = entries.as_slice() else {
            panic!("expected one history entry")
        };
        let before = entry.change.before().unwrap();
        let after = entry.change.after().unwrap();
        let expected = format!("{prefix}updated\r\n{external}");
        assert_eq!(
            stores.versions.load(&before.version).unwrap().as_deref(),
            Some(format!("{prefix}target\r\n{external}").as_bytes())
        );
        assert_eq!(
            stores.versions.load(&after.version).unwrap().as_deref(),
            Some(expected.as_bytes())
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    }
}

#[tokio::test]
async fn batch_uses_read_limits_for_each_path() {
    let directory = tempfile::tempdir().unwrap();
    let path = "notes.txt";
    fs::write(directory.path().join(path), "line\n".repeat(1005)).unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::ReadWrite));

    let options = json!({"path":path, "start_line":2, "end_line":1004});
    let mut reader = Dispatcher::new(&workspace, policy(PermissionMode::ReadOnly));
    let single = invoke(&mut reader, "read", options).await.unwrap();
    assert_eq!(single["next_line"], 1002);
    let batch = invoke(
        &mut dispatcher,
        "read_batch",
        json!({"paths":[path, path], "start_line":2, "end_line":1004}),
    )
    .await
    .unwrap();
    // Each file of a batch gets a smaller share than a single read.
    let row = batch["results"][0].clone();
    assert_eq!(row["result"]["next_line"], 202);
    assert_eq!(row["result"]["next_args"]["end_line"], 1004);
    assert_eq!(batch["partial"], false);
    assert_eq!(batch["failed"], 0);
    assert_eq!(batch["results"], json!([row, row]));

    for args in [
        json!({"paths":[]}),
        json!({"paths":[path], "for_edit":true}),
        json!({"paths":vec![path; Workspace::MAX_READ_BATCH_SIZE + 1]}),
    ] {
        let error = invoke(&mut dispatcher, "read_batch", args)
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast::<io::Error>().unwrap().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}

struct HistoryTestStores {
    workspace: HistoryWorkspaceId,
    history: FileHistoryStore,
    versions: FileVersionStore,
    _directory: tempfile::TempDir,
}

impl HistoryTestStores {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let history = FileHistoryStore::open(directory.path().join("history.sqlite")).unwrap();
        let versions = FileVersionStore::open(directory.path().join("versions.sqlite")).unwrap();
        Self {
            workspace: HistoryWorkspaceId::new("test-worktree").unwrap(),
            history,
            versions,
            _directory: directory,
        }
    }

    async fn invoke(
        &mut self,
        dispatcher: &mut Dispatcher,
        id: &str,
        name: &str,
        args: Value,
    ) -> Result<Value, HistoryDispatchError> {
        dispatcher
            .invoke_with_history(
                &call(name, args),
                HistoryRecording {
                    history: &mut self.history,
                    versions: &mut self.versions,
                    workspace: &self.workspace,
                    change_set: &ChangeSetId::new(id).unwrap(),
                },
            )
            .await
            .map(output_data)
    }

    fn entries(&self, path: &str) -> Vec<RecordedFileChange> {
        self.history
            .history(&self.workspace, &HistoryPath::new(path).unwrap())
            .unwrap()
    }
}

#[tokio::test]
async fn history_records_create_then_edit_with_exact_versions() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("nested")).unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::ReadWrite));
    let mut stores = HistoryTestStores::new();
    let before = "\u{feff}old\r\nfooter\r\n";
    let after = "\u{feff}new\r\nfooter\r\n";
    let path = directory.path().join("nested").join("notes.txt");

    stores
        .invoke(
            &mut dispatcher,
            "create",
            "write",
            json!({"path":path, "text":before}),
        )
        .await
        .unwrap();
    stores
        .invoke(
            &mut dispatcher,
            "edit",
            "edit",
            json!({"path":"./nested/notes.txt",
                   "changes":[{"old":"old", "new":"new"}]}),
        )
        .await
        .unwrap();

    let entries = stores.entries("nested/notes.txt");
    let [created, edited] = entries.as_slice() else {
        panic!("expected create and edit history entries");
    };
    assert_eq!(created.change_set_id.as_str(), "create");
    assert_eq!(edited.change_set_id.as_str(), "edit");
    assert_eq!(created.change.before(), None);
    assert_eq!(created.change.after(), edited.change.before());
    for (revision, bytes) in [
        (edited.change.before().unwrap(), before.as_bytes()),
        (edited.change.after().unwrap(), after.as_bytes()),
    ] {
        assert_eq!(
            stores.versions.load(&revision.version).unwrap().as_deref(),
            Some(bytes)
        );
    }
    assert_eq!(fs::read(path).unwrap(), after.as_bytes());
}

#[tokio::test]
async fn history_skips_refused_and_no_op_mutations() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::ReadWrite));
    let mut stores = HistoryTestStores::new();
    let target = directory.path().join("notes.txt");
    fs::write(&target, "old").unwrap();

    // An unread existing file cannot be replaced, so nothing reaches history.
    let refused = stores
        .invoke(
            &mut dispatcher,
            "create",
            "write",
            json!({"path":"notes.txt", "text":"replacement"}),
        )
        .await;
    assert!(refused.is_err());

    // A no-op edit reports success, leaves the file as it was and records
    // nothing: there is no version change to keep.
    let result = stores
        .invoke(
            &mut dispatcher,
            "no-op",
            "edit",
            json!({"path":"notes.txt",
                   "changes":[{"old":"old", "new":"old"}]}),
        )
        .await
        .unwrap();
    assert_eq!(result["status"], "edited");
    assert_eq!(fs::read_to_string(&target).unwrap(), "old");
    assert!(stores.entries("notes.txt").is_empty());
}

#[tokio::test]
async fn history_failure_reports_published_edit() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::ReadWrite));
    let mut stores = HistoryTestStores::new();
    stores
        .invoke(
            &mut dispatcher,
            "duplicate",
            "write",
            json!({"path":"notes.txt", "text":"old"}),
        )
        .await
        .unwrap();
    let edit = json!({"path":"notes.txt",
                      "changes":[{"old":"old", "new":"new"}]});
    let error = stores
        .invoke(&mut dispatcher, "duplicate", "edit", edit)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        HistoryDispatchError::AfterPublication { path, change_set, source }
            if path == std::path::Path::new("notes.txt") && change_set.as_str() == "duplicate"
                && matches!(source.downcast_ref(), Some(FileHistoryError::DuplicateChangeSet))
    ));
    assert_eq!(
        fs::read(directory.path().join("notes.txt")).unwrap(),
        b"new"
    );
    assert_eq!(stores.entries("notes.txt").len(), 1);
}

#[tokio::test]
async fn history_opt_in_does_not_grant_write_permission() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, read_only_policy());
    let mut stores = HistoryTestStores::new();
    for (name, args) in [
        ("write", json!({"path":"notes.txt", "text":"new"})),
        (
            "edit",
            json!({"path":"notes.txt",
                   "changes":[{"old":"old", "new":"new"}]}),
        ),
    ] {
        assert!(matches!(
            stores.invoke(&mut dispatcher, name, name, args).await,
            Err(HistoryDispatchError::BeforePublication(error))
                if error.downcast_ref::<io::Error>().is_some_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
        ));
    }
    assert!(!directory.path().join("notes.txt").exists());
    assert!(stores.entries("notes.txt").is_empty());
}
