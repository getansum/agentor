use std::fs;

use agentor_config::{EditConflictStrategy, EditFormat};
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
        session_definitions(d.policy, EditFormat::Exact, &d.extensions())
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
async fn ordinary_reads_normalize_reversed_line_bounds_but_edits_do_not() {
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

    for args in [
        json!({"path":"source.txt", "for_edit":true, "start_line":220, "end_line":100}),
        json!({"path":"source.txt", "start_line":1, "end_line":0}),
    ] {
        assert!(invoke(&mut dispatcher, "read", args).await.is_err());
    }
}

#[tokio::test]
async fn ordinary_read_ignores_only_unissued_zero_placeholders() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("source.txt"), "first\nsecond\n").unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    for policy in [read_only_policy(), policy(PermissionMode::Bypass)] {
        let mut dispatcher = Dispatcher::new(&workspace, policy);
        let page = invoke(
            &mut dispatcher,
            "read",
            json!({"path":"source.txt", "for_edit":false, "start_line":2, "end_line":2,
                "after":"", "start_byte":0, "snapshot_id":"0".repeat(32),
                "if_unchanged":"0".repeat(32)}),
        )
        .await
        .unwrap();
        assert_eq!(page["lines"][0]["text"], "second");
        assert!(page["snapshot_id"].is_null());
        assert_eq!(page["argument_adjustments"].as_array().unwrap().len(), 3);
        for args in [
            json!({"path":"source.txt", "start_byte":1}),
            json!({"path":"source.txt", "snapshot_id":"a".repeat(32)}),
            json!({"path":"source.txt", "if_unchanged":"a".repeat(32)}),
            json!({"path":"source.txt", "snapshot_id":"0".repeat(32), "if_unchanged":"a".repeat(32)}),
        ] {
            assert!(invoke(&mut dispatcher, "read", args).await.is_err());
        }
    }
}

#[tokio::test]
async fn first_edit_read_recovers_from_redundant_placeholder_arguments() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("source.txt"), "first\nsecond\n").unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    let page = invoke(
        &mut dispatcher,
        "read",
        json!({
            "path":"source.txt", "for_edit":true, "start_line":1, "end_line":2,
            "after":"", "start_byte":0, "snapshot_id":"0".repeat(32),
            "if_unchanged":"0".repeat(32)
        }),
    )
    .await
    .unwrap();
    assert_eq!(page["text"], "first\nsecond\n");
    assert!(page["snapshot_id"].is_string());
    assert_ne!(page["snapshot_id"], "0".repeat(32));
    assert_eq!(page["argument_adjustments"].as_array().unwrap().len(), 2);
    invoke(
        &mut dispatcher,
        "edit",
        json!({"path":"source.txt", "snapshot_id":page["snapshot_id"],
               "changes":[{"old":"first", "new":"updated"}]}),
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read_to_string(directory.path().join("source.txt")).unwrap(),
        "updated\nsecond\n"
    );
}

#[tokio::test]
async fn edit_read_of_later_lines_ignores_zero_snapshot_placeholders() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("source.txt");
    fs::write(&path, "first\nsecond\nthird\n").unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    let zero = "0".repeat(32);
    let args = json!({"path":"source.txt", "for_edit":true, "start_line":2, "end_line":2,
        "after":"", "start_byte":0, "snapshot_id":zero, "if_unchanged":zero});
    let page = invoke(&mut dispatcher, "read", args.clone()).await.unwrap();
    assert_eq!(page["text"], "second\n");
    assert_ne!(page["snapshot_id"], zero);
    assert_eq!(page["argument_adjustments"].as_array().unwrap().len(), 2);
    let mut recheck = args.clone();
    recheck["if_unchanged"] = page["snapshot_id"].clone();
    let unchanged = invoke(&mut dispatcher, "read", recheck.clone())
        .await
        .unwrap();
    assert_eq!(unchanged["unchanged"], true);
    fs::write(path, "first\nchanged\nthird\n").unwrap();
    let changed = invoke(&mut dispatcher, "read", recheck).await.unwrap();
    assert_eq!(changed["text"], "changed\n");
    assert_ne!(changed["snapshot_id"], page["snapshot_id"]);
    let mut read_only = Dispatcher::new(&workspace, read_only_policy());
    assert!(invoke(&mut read_only, "read", args).await.is_err());
}

#[tokio::test]
async fn read_rejects_ambiguous_cursors_and_still_guards_edits() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("source.txt"), "first\nsecond\n").unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    for args in [
        json!({"path":"source.txt", "for_edit":true, "after":"nonempty"}),
        json!({"path":"source.txt", "for_edit":true, "snapshot_id":"a".repeat(32), "if_unchanged":"b".repeat(32)}),
        json!({"path":"source.txt", "for_edit":true, "start_line":2, "snapshot_id":"a".repeat(32), "if_unchanged":"a".repeat(32)}),
        json!({"path":"source.txt", "for_edit":true, "start_byte":1, "snapshot_id":"a".repeat(32), "if_unchanged":"a".repeat(32)}),
    ] {
        assert!(invoke(&mut dispatcher, "read", args).await.is_err());
    }
    let page = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"source.txt", "for_edit":true, "after":""}),
    )
    .await
    .unwrap();
    fs::write(directory.path().join("source.txt"), "changed\n").unwrap();
    assert!(
        invoke(
            &mut dispatcher,
            "edit",
            json!({"path":"source.txt", "snapshot_id":page["snapshot_id"],
                   "changes":[{"old":"first", "new":"updated"}]}),
        )
        .await
        .is_err()
    );
    assert_eq!(
        fs::read_to_string(directory.path().join("source.txt")).unwrap(),
        "changed\n"
    );
    let page = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"source.txt", "after":""}),
    )
    .await
    .unwrap();
    assert_eq!(page["lines"][0]["text"], "changed");
    assert!(page["argument_adjustments"].is_array());
}

#[tokio::test]
async fn patch_combines_repeated_file_entries_without_weakening_validation() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::write(root.join("file.txt"), "alpha\nbeta\n").unwrap();
    let workspace = Workspace::new(root).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    let page = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"file.txt", "for_edit":true}),
    )
    .await
    .unwrap();
    let snapshot = &page["snapshot_id"];
    let conflicting_snapshots = json!({"files":[
        {"path":"file.txt", "snapshot_id":snapshot, "changes":[{"old":"alpha", "new":"one"}]},
        {"path":"file.txt", "snapshot_id":"0".repeat(32), "changes":[{"old":"beta", "new":"two"}]}
    ]});
    assert!(
        invoke(&mut dispatcher, "apply_patch", conflicting_snapshots)
            .await
            .is_err()
    );
    let conflict = json!({"files":[
        {"path":"file.txt", "snapshot_id":snapshot, "changes":[{"old":"alpha", "new":"one"}]},
        {"path":"file.txt", "snapshot_id":snapshot, "changes":[{"old":"alpha", "new":"two"}]}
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
        {"path":"file.txt", "snapshot_id":snapshot, "changes":[{"old":"alpha", "new":"one"}]},
        {"path":"file.txt", "snapshot_id":snapshot, "changes":[{"old":"beta", "new":"two"}]}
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

#[tokio::test]
async fn path_mutations_use_checked_snapshots_and_never_clobber() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::write(root.join("source.txt"), "original").unwrap();
    fs::write(root.join("occupied.txt"), "unrelated").unwrap();
    let workspace = Workspace::new(root).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    invoke(&mut dispatcher, "mkdir", json!({"path":"nested"}))
        .await
        .unwrap();
    let base = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"source.txt","for_edit":true}),
    )
    .await
    .unwrap();
    let snapshot_id = &base["snapshot_id"];
    assert!(
        invoke(
            &mut dispatcher,
            "move",
            json!({"path":"source.txt","snapshot_id":snapshot_id,"destination":"occupied.txt"})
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
        json!({"path":"source.txt","snapshot_id":snapshot_id,"destination":"nested/moved.txt"}),
    )
    .await
    .unwrap();
    assert!(!root.join("source.txt").exists());
    let moved = root.join("nested/moved.txt");
    assert_eq!(fs::read_to_string(&moved).unwrap(), "original");
    let base = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"nested/moved.txt","for_edit":true}),
    )
    .await
    .unwrap();
    fs::write(&moved, "newer").unwrap();
    let error = invoke(
        &mut dispatcher,
        "delete",
        json!({"path":"nested/moved.txt","snapshot_id":base["snapshot_id"]}),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("stale_read"));
    let base = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"nested/moved.txt","for_edit":true}),
    )
    .await
    .unwrap();
    invoke(
        &mut dispatcher,
        "delete",
        json!({"path":"nested/moved.txt","snapshot_id":base["snapshot_id"]}),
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
    let base = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"file.txt","for_edit":true}),
    )
    .await
    .unwrap();
    let run = invoke(
        &mut dispatcher,
        "delete",
        json!({"path":"file.txt","snapshot_id":base["snapshot_id"]}),
    );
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
            super::catalog::session_definitions(policy, EditFormat::Exact, &extensions).unwrap();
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
async fn conditional_read_requires_a_live_identical_page_and_whole_file() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::write(root.join("file"), "one\ntwo\n").unwrap();
    let workspace = Workspace::new(root).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::ReadWrite));
    let mut args = json!({"path":"file","for_edit":true,"end_line":1});
    let first = invoke(&mut dispatcher, "read", args.clone()).await.unwrap();
    args["if_unchanged"] = first["snapshot_id"].clone();
    let same = invoke(&mut dispatcher, "read", args.clone()).await.unwrap();
    assert_eq!(same["unchanged"], true);
    assert!(same.get("text").is_none());
    assert_eq!(same["snapshot_id"], first["snapshot_id"]);
    args["snapshot_id"] = first["snapshot_id"].clone();
    let same = invoke(&mut dispatcher, "read", args.clone()).await.unwrap();
    assert_eq!(same["unchanged"], true);
    assert!(same["argument_adjustments"].is_array());
    fs::write(root.join("file"), "one\nchanged\n").unwrap();
    let fresh = invoke(&mut dispatcher, "read", args).await.unwrap();
    assert_eq!(fresh["text"], "one\n");
    assert_ne!(fresh["snapshot_id"], first["snapshot_id"]);
}

#[tokio::test]
async fn patch_checks_all_members_and_write_requires_all_pages() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::write(root.join("a.txt"), "alpha\nbeta\n").unwrap();
    fs::write(root.join("b.txt"), "gamma\n").unwrap();
    let workspace = Workspace::new(root).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::ReadWrite));
    let first = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"a.txt","for_edit":true,"end_line":1}),
    )
    .await
    .unwrap();
    let second = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"b.txt","for_edit":true}),
    )
    .await
    .unwrap();
    let a_id = &first["snapshot_id"];
    let b_id = &second["snapshot_id"];
    assert!(
        invoke(
            &mut dispatcher,
            "write",
            json!({"path":"a.txt","snapshot_id":a_id,"text":"new"})
        )
        .await
        .is_err()
    );
    assert!(
        invoke(
            &mut dispatcher,
            "edit",
            json!({"path":"a.txt","snapshot_id":a_id,"changes":[{"old":"beta","new":"new"}]})
        )
        .await
        .is_err()
    );
    let patch = |old| {
        json!({"files":[
            {"path":"a.txt","snapshot_id":a_id,"changes":[{"old":"alpha","new":"ALPHA"}]},
            {"path":"b.txt","snapshot_id":b_id,"changes":[{"old":old,"new":"GAMMA"}]}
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
    let first = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"a.txt","for_edit":true,"end_line":1}),
    )
    .await
    .unwrap();
    invoke(&mut dispatcher, "read", json!({"path":"a.txt","for_edit":true,"snapshot_id":first["snapshot_id"],"start_line":first["next_line"]})).await.unwrap();
    invoke(
        &mut dispatcher,
        "write",
        json!({"path":"a.txt","snapshot_id":first["snapshot_id"],"text":"new"}),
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
    let result = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"existing.txt", "for_edit":false, "snapshot_id":null}),
    )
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
            "session_goal",
            "process_log",
            "agent_reply",
        ]
    );
    assert!(
        catalog[0].parameters["properties"]
            .get("for_edit")
            .is_none()
    );
    for (name, args) in [
        ("read", json!({"path":"existing.txt", "for_edit":true})),
        ("write", json!({"path":"new.txt", "text":"new"})),
        (
            "edit",
            json!({"path":"existing.txt", "snapshot_id":"0".repeat(32), "changes":[{"old":"old", "new":"new"}]}),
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
        let tools = session_definitions(writable, EditFormat::Exact, &extensions).unwrap();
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
    )
    .unwrap();
    let local_tools =
        session_definitions(read_only_policy(), EditFormat::Exact, &local.extensions()).unwrap();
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
    assert_eq!(result["tools"], json!([]));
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
async fn writable_modes_can_create_but_never_overwrite_with_write() {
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
            "session_goal",
            "process_log",
            "agent_reply",
        ]);
        assert_eq!(names, expected);
        assert_eq!(
            catalog[0].parameters["properties"]["for_edit"]["type"],
            "boolean"
        );

        let mut dispatcher = Dispatcher::new(&workspace, policy);
        invoke(
            &mut dispatcher,
            "write",
            json!({"path":"new.txt", "text":"created"}),
        )
        .await
        .unwrap();
        assert!(
            invoke(
                &mut dispatcher,
                "write",
                json!({"path":"new.txt", "text":"overwrite"})
            )
            .await
            .is_err()
        );
        assert_eq!(
            fs::read_to_string(directory.path().join("new.txt")).unwrap(),
            "created"
        );
    }
}

#[tokio::test]
async fn ordinary_read_prepares_only_the_shown_range_for_a_later_edit() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let path = directory.path().join("build.rs");
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::ReadWrite));
    let read = json!({"path":"build.rs", "end_line":1});
    let edit = |old, new| json!({"path":"build.rs","changes":[{"old":old,"new":new}]});
    fs::write(&path, "before\r\nfooter\r\n").unwrap();
    let page = invoke(&mut dispatcher, "read", read.clone()).await.unwrap();
    assert_eq!(page["edit_ready"], true);
    assert!(page.get("snapshot_id").is_none());
    assert_eq!(page["lines"][0]["ending"], "\r\n");
    assert!(
        invoke(&mut dispatcher, "edit", edit("before", "after"))
            .await
            .is_err()
    );
    dispatcher.expose_reads();
    assert!(
        invoke(&mut dispatcher, "edit", edit("footer", "changed"))
            .await
            .is_err()
    );
    let mut wrong_id = edit("before", "after");
    wrong_id["snapshot_id"] = json!("0".repeat(32));
    assert!(invoke(&mut dispatcher, "edit", wrong_id).await.is_err());
    fs::write(&path, "before\r\nexternal\r\n").unwrap();
    let error = invoke(&mut dispatcher, "edit", edit("before", "after"))
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<agentor_tools::MutationError>(),
        Some(agentor_tools::MutationError::StaleRead)
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), "before\r\nexternal\r\n");
    invoke(&mut dispatcher, "read", read.clone()).await.unwrap();
    dispatcher.expose_reads();
    assert!(
        invoke(
            &mut dispatcher,
            "write",
            json!({"path":"build.rs","text":"overwrite"})
        )
        .await
        .is_err()
    );
    invoke(&mut dispatcher, "edit", edit("before", "after"))
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "after\r\nexternal\r\n");
    assert!(
        invoke(&mut dispatcher, "edit", edit("after", "again"))
            .await
            .is_err()
    );
    invoke(&mut dispatcher, "read", read).await.unwrap();
    dispatcher.expose_reads();
    dispatcher.reset_turn();
    assert!(
        invoke(&mut dispatcher, "edit", edit("after", "again"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn ordinary_hashline_read_prepares_an_edit_without_a_snapshot_id() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let path = directory.path().join("notes.txt");
    fs::write(&path, "before\n").unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::ReadWrite))
        .with_editing(Editing {
            format: EditFormat::Hashline,
            ..Editing::default()
        });
    let page = invoke(&mut dispatcher, "read", json!({"path":"notes.txt"}))
        .await
        .unwrap();
    assert_eq!(page["edit_ready"], true);
    let label = &page["lines"][0]["label"];
    dispatcher.expose_reads();
    invoke(
        &mut dispatcher,
        "edit",
        json!({"path":"notes.txt","changes":[
            {"first":label,"last":label,"new":"after\n"}
        ]}),
    )
    .await
    .unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), "after\n");
}

#[tokio::test]
async fn edit_requires_a_current_snapshot_from_this_dispatcher() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let path = directory.path().join("notes.txt");
    fs::write(&path, "\u{feff}old\r\nfooter\r\n").unwrap();
    fs::write(directory.path().join("other.txt"), "old").unwrap();
    let policy = policy(PermissionMode::ReadWrite);
    let mut dispatcher = Dispatcher::new(&workspace, policy);
    let request = json!({"path":"notes.txt", "for_edit":true});
    let capture = invoke(&mut dispatcher, "read", request.clone())
        .await
        .unwrap();
    assert_eq!(capture["text"], "\u{feff}old\r\nfooter\r\n");
    let mut edit = json!({"path":"notes.txt", "snapshot_id": capture["snapshot_id"], "changes":[{"old":"old", "new":"new"}]});
    let mut another_turn = Dispatcher::new(&workspace, policy);
    assert!(
        invoke(&mut another_turn, "edit", edit.clone())
            .await
            .is_err()
    );
    let mut wrong_path = edit.clone();
    wrong_path["path"] = json!("other.txt");
    assert!(invoke(&mut dispatcher, "edit", wrong_path).await.is_err());

    fs::write(&path, "\u{feff}old\r\nchanged externally\r\n").unwrap();
    let error = invoke(&mut dispatcher, "edit", edit.clone())
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<agentor_tools::MutationError>(),
        Some(agentor_tools::MutationError::StaleRead)
    ));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "\u{feff}old\r\nchanged externally\r\n"
    );

    edit["snapshot_id"] =
        invoke(&mut dispatcher, "read", request).await.unwrap()["snapshot_id"].clone();
    invoke(&mut dispatcher, "edit", edit.clone()).await.unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "\u{feff}new\r\nchanged externally\r\n"
    );
    assert!(invoke(&mut dispatcher, "edit", edit).await.is_err());
}

#[tokio::test]
async fn edit_read_bounds_a_single_long_line_without_losing_its_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    fs::write(
        directory.path().join("large.txt"),
        format!("x{}target", "я".repeat(128 * 1024)),
    )
    .unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::Bypass));
    let edit_page = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"large.txt", "for_edit":true}),
    )
    .await
    .unwrap();
    assert!(edit_page["snapshot_id"].is_string());
    assert_eq!(edit_page["truncated"], true);
    assert_eq!(edit_page["next_byte"], 16 * 1024 - 1);
    assert_eq!(edit_page["text"].as_str().unwrap().len(), 16 * 1024 - 1);
    let tail_page = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"large.txt", "for_edit":true, "start_byte":256 * 1024 + 1}),
    )
    .await
    .unwrap();
    assert_eq!(tail_page["text"], "target");
    invoke(&mut dispatcher, "edit", json!({"path":"large.txt", "snapshot_id":tail_page["snapshot_id"], "changes":[{"old":"target", "new":"updated"}]})).await.unwrap();
    assert!(
        fs::read_to_string(directory.path().join("large.txt"))
            .unwrap()
            .ends_with("updated")
    );
    let output = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"large.txt", "start_line":1}),
    )
    .await
    .unwrap();
    assert!(output.get("snapshot_id").is_none());
}

#[tokio::test]
async fn ranged_edit_reads_page_large_files_but_verify_the_full_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("large.txt");
    let workspace = Workspace::new(directory.path()).unwrap();
    let prefix = "line\r\n".repeat(200);
    let tail = format!("{}\r\nfooter", "я".repeat(512 * 1024));
    let text = format!("{prefix}target\r\n{tail}");

    for format in [EditFormat::Exact, EditFormat::Hashline] {
        fs::write(&path, &text).unwrap();
        let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::ReadWrite))
            .with_editing(Editing {
                format,
                ..Editing::default()
            });
        let first = invoke(
            &mut dispatcher,
            "read",
            json!({"path":"large.txt", "for_edit":true}),
        )
        .await
        .unwrap();
        assert_eq!(first["next_line"], 201);
        let request = json!({"path":"large.txt", "for_edit":true, "start_line":201});
        let page = invoke(&mut dispatcher, "read", request.clone())
            .await
            .unwrap();
        assert_eq!(page["next_line"], 202);
        let change = match format {
            EditFormat::Exact => {
                assert_eq!(page["text"], "target\r\n");
                json!({"old":"target\r\n", "new":"updated\r\n"})
            }
            EditFormat::Hashline => {
                assert_eq!(page["lines"][0]["text"], "target\r\n");
                let label = page["lines"][0]["label"].as_str().unwrap();
                assert!(label.starts_with("201#"));
                json!({"first":label, "last":label, "new":"updated\r\n"})
            }
        };
        let mut edit =
            json!({"path":"large.txt", "snapshot_id":page["snapshot_id"], "changes":[change]});

        let external = tail.replace("footer", "external change");
        fs::write(&path, format!("{prefix}target\r\n{external}")).unwrap();
        assert!(invoke(&mut dispatcher, "edit", edit.clone()).await.is_err());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{prefix}target\r\n{external}")
        );

        fs::write(&path, &text).unwrap();
        edit["snapshot_id"] =
            invoke(&mut dispatcher, "read", request).await.unwrap()["snapshot_id"].clone();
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
        let expected = format!("{prefix}updated\r\n{tail}");
        assert_eq!(
            stores.versions.load(&before.version).unwrap().as_deref(),
            Some(text.as_bytes())
        );
        assert_eq!(
            stores.versions.load(&after.version).unwrap().as_deref(),
            Some(expected.as_bytes())
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    }
}

#[tokio::test]
async fn batch_uses_read_limits_for_each_path_and_rejects_edit_options() {
    let directory = tempfile::tempdir().unwrap();
    let path = "notes.txt";
    fs::write(directory.path().join(path), "line\n".repeat(205)).unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::ReadWrite));

    let options = json!({"path":path, "start_line":2, "end_line":204});
    let mut reader = Dispatcher::new(&workspace, policy(PermissionMode::ReadOnly));
    let single = invoke(&mut reader, "read", options).await.unwrap();
    assert_eq!(single["next_line"], 202);
    let batch = invoke(
        &mut dispatcher,
        "read_batch",
        json!({"paths":[path, path], "start_line":2, "end_line":204}),
    )
    .await
    .unwrap();
    let row = json!({"path":path, "result":single});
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
    let snapshot = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"./nested/notes.txt", "for_edit":true}),
    )
    .await
    .unwrap();
    stores
        .invoke(
            &mut dispatcher,
            "edit",
            "edit",
            json!({"path":snapshot["path"], "snapshot_id":snapshot["snapshot_id"],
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
async fn hashline_catalog_and_dispatch_use_labels_from_the_selected_snapshot() {
    let permissions = policy(PermissionMode::ReadWrite);
    let catalog = definitions_for(permissions, EditFormat::Hashline).unwrap();
    let edit = catalog.iter().find(|tool| tool.name == "edit").unwrap();
    assert_eq!(
        edit.parameters["properties"]["changes"]["items"]["required"],
        json!(["first", "last", "new"])
    );
    assert!(
        !definitions_for(read_only_policy(), EditFormat::Hashline)
            .unwrap()
            .iter()
            .any(|tool| tool.name == "edit")
    );

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("notes.txt");
    fs::write(&path, "same\r\nsame\r\ntail").unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, permissions).with_editing(Editing {
        format: EditFormat::Hashline,
        ..Editing::default()
    });
    let snapshot = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"notes.txt", "for_edit":true}),
    )
    .await
    .unwrap();
    let lines = &snapshot["lines"];
    assert_eq!(lines[1]["text"], "same\r\n");
    assert_ne!(lines[0]["label"], lines[1]["label"]);
    let label = &lines[1]["label"];
    let mut args = json!({"path":"notes.txt", "snapshot_id":snapshot["snapshot_id"],
        "changes":[{"first":label, "last":"0#invalid", "new":"new\r\n"}]});
    assert!(
        invoke(&mut dispatcher, "edit", args.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("invalid last label")
    );
    assert_eq!(fs::read(&path).unwrap(), b"same\r\nsame\r\ntail");
    args["changes"][0]["last"] = label.clone();
    assert_eq!(
        invoke(&mut dispatcher, "edit", args.clone()).await.unwrap()["status"],
        "edited"
    );
    assert_eq!(fs::read(path).unwrap(), b"same\r\nnew\r\ntail");
    assert!(invoke(&mut dispatcher, "edit", args).await.is_err());
}

#[tokio::test]
async fn auto_merge_history_records_the_concurrent_version_as_before() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::ReadWrite))
        .with_editing(Editing {
            conflicts: EditConflictStrategy::AutoMerge,
            ..Editing::default()
        });
    let mut stores = HistoryTestStores::new();
    let path = directory.path().join("notes.txt");
    fs::write(&path, "first\r\nanchor\r\nlast").unwrap();
    let snapshot = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"notes.txt", "for_edit":true}),
    )
    .await
    .unwrap();
    let before = b"first\r\nanchor\r\nuser change";
    let after = b"agent change\r\nanchor\r\nuser change";
    fs::write(&path, before).unwrap();
    let args = json!({"path":snapshot["path"], "snapshot_id":snapshot["snapshot_id"],
        "changes":[{"old":"first", "new":"agent change"}]});
    stores
        .invoke(&mut dispatcher, "merge", "edit", args.clone())
        .await
        .unwrap();
    let entries = stores.entries("notes.txt");
    let [entry] = entries.as_slice() else {
        panic!("expected one published merge")
    };
    for (revision, bytes) in [
        (entry.change.before(), before.as_slice()),
        (entry.change.after(), after.as_slice()),
    ] {
        let revision = revision.unwrap();
        assert_eq!(
            stores.versions.load(&revision.version).unwrap().as_deref(),
            Some(bytes)
        );
    }
    assert_eq!(fs::read(&path).unwrap(), after);
    assert!(
        stores
            .invoke(&mut dispatcher, "repeat", "edit", args)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn history_skips_refused_and_no_op_mutations() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, policy(PermissionMode::ReadWrite));
    let mut stores = HistoryTestStores::new();
    let target = directory.path().join("notes.txt");
    fs::write(&target, "old").unwrap();

    let refused = stores
        .invoke(
            &mut dispatcher,
            "create",
            "write",
            json!({"path":"notes.txt", "text":"replacement"}),
        )
        .await;
    assert!(matches!(
        refused,
        Err(HistoryDispatchError::BeforePublication(error))
            if matches!(error.downcast_ref(), Some(agentor_tools::MutationError::AlreadyExists))
    ));

    for (id, current) in [("no-op", "old"), ("stale", "other")] {
        fs::write(&target, "old").unwrap();
        let snapshot = invoke(
            &mut dispatcher,
            "read",
            json!({"path":"notes.txt", "for_edit":true}),
        )
        .await
        .unwrap();
        if current != "old" {
            fs::write(&target, current).unwrap();
        }
        let result = stores
            .invoke(
                &mut dispatcher,
                id,
                "edit",
                json!({"path":"notes.txt", "snapshot_id":snapshot["snapshot_id"],
                   "changes":[{"old":"old", "new":"old"}]}),
            )
            .await;
        if current == "old" {
            assert_eq!(result.unwrap()["status"], "edited");
        } else {
            assert!(matches!(
                result,
                Err(HistoryDispatchError::BeforePublication(error))
                    if matches!(error.downcast_ref(), Some(agentor_tools::MutationError::StaleRead))
            ));
        }
        assert_eq!(fs::read_to_string(&target).unwrap(), current);
        assert!(stores.entries("notes.txt").is_empty());
    }
}

#[tokio::test]
async fn history_failure_reports_published_edit_and_consumes_snapshot() {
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
    let snapshot = invoke(
        &mut dispatcher,
        "read",
        json!({"path":"notes.txt", "for_edit":true}),
    )
    .await
    .unwrap();
    let edit = json!({"path":"notes.txt", "snapshot_id":snapshot["snapshot_id"],
                      "changes":[{"old":"old", "new":"new"}]});
    let error = stores
        .invoke(&mut dispatcher, "duplicate", "edit", edit.clone())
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
    // The failed journal append must not leave an edit snapshot that works on retry.
    assert!(matches!(
        stores.invoke(&mut dispatcher, "retry", "edit", edit).await,
        Err(HistoryDispatchError::BeforePublication(error))
            if error.downcast_ref::<io::Error>().is_some_and(|error| error.kind() == io::ErrorKind::InvalidInput)
    ));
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
            json!({"path":"notes.txt", "snapshot_id":"0".repeat(32),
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
