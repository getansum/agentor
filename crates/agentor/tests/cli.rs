use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::Path,
    process::{Command, Output, Stdio},
    time::Duration,
};

use serde_json::{Value, json};
mod support;
use support::{FixtureChild as Child, FixtureCommand, accept_request, wait_without_model_request};

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
#[path = "cli/combined_replay.rs"]
mod combined_replay;

#[test]
fn headless_run_resumes_the_named_session_across_processes() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let listener = session_model_fixture(directory.path())?;
    let run = |prompt: &str| -> io::Result<Value> {
        let mut child = headless_session_command(directory.path(), prompt).spawn_fixture()?;
        let (_, request) = serve_model_fixture(&listener, &mut child)?;
        let output = wait_without_model_request(&listener, child)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let outcome: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(outcome["session_id"], "named");
        assert_eq!(outcome["status"], "completed");
        Ok(request)
    };
    let first = run("First prompt")?;
    assert_eq!(first["messages"][1]["content"], "First prompt");
    let second = run("--second prompt")?;
    assert_eq!(second["messages"][1]["content"], "First prompt");
    assert_eq!(second["messages"][2]["content"], "Fixture response");
    assert_eq!(second["messages"][3]["content"], "--second prompt");
    Ok(())
}

#[test]
fn headless_question_resumes_interactively_across_processes() -> io::Result<()> {
    saved_question_resumes_across_processes(false)
}

#[test]
fn headless_question_resumes_in_headless_mode_across_processes() -> io::Result<()> {
    saved_question_resumes_across_processes(true)
}

#[test]
fn bare_interactive_loads_global_config_and_explicit_config_bypasses_discovery() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let listener = session_model_fixture(directory.path())?;
    let home = fixture_home(directory.path())?;
    let interactive = || {
        let mut command = session_fixture_command(directory.path());
        set_fixture_home(&mut command, &home);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    };
    let output = wait_without_model_request(&listener, interactive().spawn_fixture()?)?;
    assert!(output.status.success(), "{output:?}");

    let project = directory.path().join(".agentor");
    for name in ["history", "versions", "memory"] {
        assert!(project.join(format!("local/{name}.sqlite3")).is_file());
    }
    assert!(!home.join(".config/agentor/sessions").exists());
    std::fs::write(project.join("config.local.toml"), "[invalid TOML")?;
    let output = wait_without_model_request(&listener, interactive().spawn_fixture()?)?;
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("config.local.toml"));
    let output = wait_without_model_request(
        &listener,
        interactive()
            .args(["--config", "config.toml"])
            .spawn_fixture()?,
    )?;
    assert!(output.status.success(), "{output:?}");
    Ok(())
}

#[test]
#[ignore = "opt-in CLI integration fixture; opens a loopback HTTP listener"]
fn interactive_model_delegates_read_only_without_manually_creating_a_team() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let listener = session_model_fixture(root)?;
    let home = fixture_home(root)?;
    std::fs::write(root.join("fact.txt"), "the fixture fact is copper")?;
    std::fs::OpenOptions::new()
        .append(true)
        .open(home.join(".config/agentor/config.toml"))?
        .write_all(b"\n[providers.fixture.models.selected]\nid = 'selected-model'\n")?;
    let launch = |args: &[&str], input: &str| -> io::Result<Child> {
        let mut command = session_fixture_command(root);
        set_fixture_home(&mut command, &home);
        let mut child = command.args(args).stdin(Stdio::piped()).spawn_fixture()?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("missing piped stdin"))?;
        writeln!(stdin, "{input}\n/exit")?;
        Ok(child)
    };
    let has_tool = |request: &Value, name: &str| {
        request["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|t| t["function"]["name"] == name)
    };
    let reply = |text: &str| {
        let chunk = json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}],"usage":{"prompt_tokens":100,"completion_tokens":5,"prompt_tokens_details":{"cached_tokens":25}}});
        format!("data: {chunk}\n\ndata: [DONE]\n\n")
    };

    let mut child = launch(
        &["--mode", "bypass"],
        "/model fixture/selected\nFind the fact in a background agent\n/context",
    )?;
    let start = fixture_tool_call(
        "agent_start",
        "start",
        json!({"id":"research", "prompt":"Read fact.txt"}),
    );
    let (_, first) = serve_model_fixture_response(&listener, &mut child, &start)?;
    assert!(has_tool(&first, "agent_start"));
    assert!(has_tool(&first, "agent_wait"));
    assert!(has_tool(&first, "write"));
    assert_eq!(first["model"], "selected-model");

    let read = fixture_tool_call("read", "fact", json!({"path":"fact.txt"}));
    let discover = fixture_tool_call(
        "tool_search",
        "discover",
        json!({"names":["web_search", "github_search_repos", "agent_start", "exec", "write"]}),
    );
    let wait = fixture_tool_call("agent_wait", "wait-research", json!({"id":"research"}));
    for _ in 0..4 {
        serve_model_fixture_with(&listener, &mut child, |request| {
            if request["messages"][1]["content"] == "Read fact.txt" {
                let messages = request["messages"]
                    .as_array()
                    .ok_or_else(|| io::Error::other("missing messages"))?;
                if messages.iter().any(|m| m["tool_call_id"] == "fact") {
                    assert!(
                        result(request, "fact")?
                            .to_string()
                            .contains("the fixture fact is copper")
                    );
                    return Ok(reply("The fact is copper"));
                }
                assert_read_only_tools(request)?;
                assert!(!has_tool(request, "agent_start"));
                assert!(!has_tool(request, "web_search"));
                assert!(!has_tool(request, "shell"));
                assert!(!has_tool(request, "exec"));
                assert_eq!(request["model"], first["model"]);
                if messages.len() > 2 {
                    assert_eq!(result(request, "discover")?["loaded"], json!([]));
                    Ok(read.clone())
                } else {
                    Ok(discover.clone())
                }
            } else {
                assert_eq!(
                    result(request, "start")?,
                    json!({"id":"research","status":"started","work":null})
                );
                Ok(wait.clone())
            }
        })?;
    }
    let report = collect_worker(
        &listener,
        &mut child,
        "research",
        &reply("The worker found copper"),
    )?;
    assert_eq!(report["reply"], "The fact is copper");
    let output = wait_without_model_request(&listener, child)?;
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("The worker found copper"));
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains("200 input, 50 cached (25.00%), 10 output"),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let sessions = session_fixture_command(root)
        .args(["session", "list"])
        .output()?;
    assert!(sessions.status.success(), "{sessions:?}");
    let ids: Vec<String> = serde_json::from_slice(&sessions.stdout)?;
    assert_eq!(ids.len(), 1);
    let quality = session_fixture_command(root)
        .args(["session", "quality", "--session", &ids[0]])
        .output()?;
    assert!(quality.status.success(), "{quality:?}");
    let report: Value = serde_json::from_slice(&quality.stdout)?;
    assert!(report["calls"].as_u64().unwrap() > 0);
    let actions = session_fixture_command(root)
        .args(["session", "actions", "--session", &ids[0]])
        .output()?;
    assert!(actions.status.success(), "{actions:?}");
    let actions: Vec<Value> = serde_json::from_slice(&actions.stdout)?;
    let [turn, agent] = actions.as_slice() else {
        panic!("expected coordinator and agent turns: {actions:?}");
    };
    assert_eq!(agent["kind"], "agent_turn");
    assert_eq!(agent["status"], "completed");
    assert_eq!(agent["executor"], "research");
    assert_eq!(agent["parent_id"], turn["id"]);

    let mut child = launch(&["--no-delegate"], "Continue without delegation")?;
    let (_, without) = serve_model_fixture(&listener, &mut child)?;
    assert!(!has_tool(&without, "agent_start"));
    assert!(!has_tool(&without, "agent_wait"));
    assert!(
        wait_without_model_request(&listener, child)?
            .status
            .success()
    );
    let mut enabled = launch(&[], "Review the change")?;
    let (_, request) = serve_model_fixture(&listener, &mut enabled)?;
    assert!(has_tool(&request, "agent_start") && has_tool(&request, "agent_wait"));
    assert!(
        wait_without_model_request(&listener, enabled)?
            .status
            .success()
    );
    let output = session_fixture_command(root)
        .args([
            "workspace",
            "trust-set",
            "--trust-db",
            "trust.sqlite",
            "--confirm",
            "untrusted",
        ])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    let output = wait_without_model_request(
        &listener,
        launch(
            &["--trust-db", "trust.sqlite", "--delegate"],
            "No delegation",
        )?,
    )?;
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("explicitly marked untrusted"));
    Ok(())
}

#[test]
fn managed_agent_question_resumes_after_process_restart() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let listener = session_model_fixture(root)?;
    let home = fixture_home(root)?;
    worker_question(root, &home, &listener)
}

fn collect_worker(
    listener: &TcpListener,
    child: &mut Child,
    worker: &str,
    reply: &str,
) -> io::Result<Value> {
    let mut id = format!("wait-{worker}");
    for index in 1..=6 {
        let mut report = None;
        serve_model_fixture_with(listener, child, |request| {
            let value = result(request, &id)?;
            if value["status"] == "wait_yielded" {
                assert_eq!(value["cancelled"], false);
                id = format!("wait-{worker}-{index}");
                return Ok(fixture_tool_call("agent_wait", &id, json!({"id":worker})));
            }
            report = Some(value);
            Ok(reply.to_owned())
        })?;
        if let Some(report) = report {
            return Ok(report);
        }
    }
    Err(io::Error::other(
        "worker wait kept yielding without a report",
    ))
}

fn worker_question(root: &Path, home: &Path, listener: &TcpListener) -> io::Result<()> {
    let configured = || {
        let mut command = session_fixture_command(root);
        set_fixture_home(&mut command, home);
        command
    };
    let launch = |args: &[&str], input: &str| -> io::Result<Child> {
        let mut child = configured()
            .args(args)
            .stdin(Stdio::piped())
            .spawn_fixture()?;
        writeln!(
            child
                .stdin
                .take()
                .ok_or_else(|| io::Error::other("missing stdin"))?,
            "{input}"
        )?;
        Ok(child)
    };
    let mut child = launch(&["--delegate"], "Coordinate the review")?;
    let start = fixture_tool_call(
        "agent_start",
        "start",
        json!({"id":"reader", "prompt":"Review the change"}),
    );
    serve_model_fixture_response(listener, &mut child, &start)?;
    let question = fixture_tool_call(
        "question",
        "scope",
        json!({"question":"Which module?", "options":[{"id":"core", "label":"Core"}]}),
    );
    let wait = fixture_tool_call("agent_wait", "wait-reader", json!({"id":"reader"}));
    let is_worker = |request: &Value| {
        request["messages"].as_array().is_some_and(|messages| {
            messages.iter().any(|m| {
                m["role"] == "user"
                    && m["content"]
                        .as_str()
                        .is_some_and(|text| text.ends_with("Review the change"))
            })
        })
    };
    for _ in 0..2 {
        serve_model_fixture_with(listener, &mut child, |request| {
            Ok(if is_worker(request) {
                question.clone()
            } else {
                let started = result(request, "start")?;
                assert_eq!(started["status"], "started", "{started}");
                wait.clone()
            })
        })?;
    }
    let start_tests = fixture_tool_call(
        "agent_start",
        "start-tests",
        json!({"id":"tests", "prompt":"Specify the copper format test"}),
    );
    let report = collect_worker(listener, &mut child, "reader", &start_tests)?;
    assert!(report.to_string().contains("Which module?"), "{report}");
    // The coordinator and test worker can request their next turns in either order.
    for _ in 0..2 {
        serve_model_fixture_with(listener, &mut child, |request| {
            if request["messages"][1]["content"] == "Specify the copper format test" {
                Ok(FIXTURE_RESPONSE.replace("Fixture response", "Expect confirmed copper"))
            } else {
                assert_eq!(result(request, "start-tests")?["status"], "started");
                Ok(fixture_tool_call(
                    "agent_wait",
                    "wait-tests",
                    json!({"id":"tests"}),
                ))
            }
        })?;
    }
    let tests = collect_worker(listener, &mut child, "tests", FIXTURE_RESPONSE)?;
    assert_eq!(tests["reply"], "Expect confirmed copper");
    let output = wait_without_model_request(listener, child)?;
    assert!(output.status.success(), "{output:?}");

    let child = launch(
        &[],
        "/queue list\n/agent open reader\n/agent status reader\n/exit",
    )?;
    let output = wait_without_model_request(listener, child)?;
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Queue: 0"),
        "{output:?}"
    );
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Which module?"),
        "{output:?}"
    );

    let mut child = configured().stdin(Stdio::piped()).spawn_fixture()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing stdin"))?;
    writeln!(stdin, "/agent open reader\n/agent answer reader 1 1")?;
    let (_, request) = serve_model_fixture(listener, &mut child)?;
    let messages = request["messages"]
        .as_array()
        .ok_or_else(|| io::Error::other("missing messages"))?;
    assert!(is_worker(&request));
    let answer = messages
        .iter()
        .find(|message| message["tool_call_id"] == "scope")
        .ok_or_else(|| io::Error::other("missing answer tool result"))?;
    assert!(answer.to_string().contains("core"), "{answer:?}");
    drop(stdin);
    let output = wait_without_model_request(listener, child)?;
    assert!(output.status.success(), "{output:?}");
    Ok(())
}

#[test]
fn cli_pauses_unchanged_goal_without_starting_another_request() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let listener = session_model_fixture(root)?;
    let home = fixture_home(root)?;
    std::fs::write(root.join("result.txt"), "unchanged evidence\n")?;
    let mut command = session_fixture_command(root);
    set_fixture_home(&mut command, &home);
    let mut child = command.stdin(Stdio::piped()).spawn_fixture()?;
    writeln!(
        child.stdin.take().expect("piped input"),
        "Inspect result.txt and verify the result"
    )?;
    serve_model_fixture_response(
        &listener,
        &mut child,
        &fixture_tool_call(
            "session_goal",
            "goal-start",
            json!({"action":"start","outcome":"Verify result.txt","title":"Проверка result.txt"}),
        ),
    )?;
    // One new page followed by the existing stall streak. Call IDs are
    // intentionally distinct, but the workspace information is unchanged.
    for index in 0..=STALL_REPEATS {
        serve_model_fixture_response(
            &listener,
            &mut child,
            &fixture_tool_call(
                "read",
                &format!("read-{index}"),
                json!({"path":"result.txt"}),
            ),
        )?;
        if index == 0 {
            let mut list = session_fixture_command(root);
            set_fixture_home(&mut list, &home);
            let output = list.args(["sessions", "--json"]).output()?;
            let rows: Vec<Value> = serde_json::from_slice(&output.stdout)?;
            assert_eq!(rows[0]["name"], "Проверка result.txt");
        }
    }
    let output = wait_without_model_request(&listener, child)?;
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        text.contains("source inspection yielded no new findings"),
        "{text}"
    );
    Ok(())
}

#[test]
fn project_session_commands_keep_concurrent_new_sessions_separate() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let listener = session_model_fixture(root)?;
    let home = fixture_home(root)?;
    let command = |args: &[&str]| {
        let mut command = session_fixture_command(root);
        set_fixture_home(&mut command, &home);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    };

    let empty = command(&["sessions", "--json"]).output()?;
    assert!(empty.status.success(), "{empty:?}");
    assert_eq!(serde_json::from_slice::<Value>(&empty.stdout)?, json!([]));
    assert!(!root.join(".agentor").exists());
    let missing = command(&["resume", "--last"]).output()?;
    assert!(!missing.status.success(), "{missing:?}");
    assert!(String::from_utf8_lossy(&missing.stderr).contains("Run 'agentor new'"));

    let first = command(&["new", "--name", "First window"]).spawn_fixture()?;
    let second = command(&["new", "--name", "Second window"]).spawn_fixture()?;
    for child in [first, second] {
        let output = wait_without_model_request(&listener, child)?;
        assert!(output.status.success(), "{output:?}");
    }
    let catalog = || -> io::Result<Vec<Value>> {
        let output = command(&["sessions", "--json"]).output()?;
        assert!(output.status.success(), "{output:?}");
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let rows = catalog()?;
    assert_eq!(rows.len(), 2);
    assert_ne!(rows[0]["id"], rows[1]["id"]);
    assert_eq!(rows.iter().filter(|row| row["selected"] == true).count(), 1);
    let id = rows[1]["id"].to_string();
    let resumed = command(&["resume", "--mode", "read-only", &id]).output()?;
    assert!(resumed.status.success(), "{resumed:?}");
    assert_eq!(catalog()?[0]["id"], rows[1]["id"]);
    let last = command(&["resume", "--last"]).output()?;
    assert!(last.status.success(), "{last:?}");
    assert_eq!(catalog()?[0]["id"], rows[1]["id"]);
    assert!(
        !command(&["resume", &id, "--last"])
            .output()?
            .status
            .success()
    );
    let fork = command(&["fork", &id, "--name", "Alternative"]).output()?;
    assert!(fork.status.success(), "{fork:?}");
    let rows = catalog()?;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["name"], "Alternative");
    assert!(rows[0]["last_active"].is_i64());
    Ok(())
}

#[test]
fn a_manual_workflow_run_continues_after_the_client_exits() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let listener = session_model_fixture(root)?;
    let home = fixture_home(root)?;
    std::fs::write(
        root.join("plan.toml"),
        "[workflow]\nname = 'release'\n[[steps]]\nid = 'build'\nagent = 'dev'\nprompt = ''\n",
    )?;
    let run = |args: &[&str], input: &str| -> io::Result<String> {
        let mut command = session_fixture_command(root);
        set_fixture_home(&mut command, &home);
        let mut child = command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn_fixture()?;
        writeln!(child.stdin.take().expect("piped stdin"), "{input}\n/exit")?;
        let output = wait_without_model_request(&listener, child)?;
        assert!(output.status.success(), "{output:?}");
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    };

    let first = run(
        &["new"],
        "/workflow-run open plan.toml\n/workflow-run start build",
    )?;
    assert!(first.contains("build: Running"), "{first}");
    // The saved run does not depend on the file it was opened from.
    std::fs::remove_file(root.join("plan.toml"))?;
    let second = run(
        &["resume", "--last"],
        "/workflow-run show\n/workflow-run success build done",
    )?;
    assert!(second.contains("build: Running"), "{second}");
    let third = run(
        &["resume", "--last"],
        "/workflow-run step build\n/workflow-run close",
    )?;
    assert!(third.contains("build: Succeeded: done"), "{third}");
    let last = run(&["resume", "--last"], "/workflow-run show")?;
    assert!(last.contains("No manual workflow run"), "{last}");
    Ok(())
}

#[test]
fn interactive_automatically_resumes_only_the_current_workspace_session() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let listener = session_model_fixture(directory.path())?;
    let home = fixture_home(directory.path())?;
    let first = directory.path().join("first");
    let second = directory.path().join("second");
    std::fs::create_dir(&first)?;
    std::fs::create_dir(&second)?;

    let run = |workspace: &Path, args: &[&str], prompt: &str| -> io::Result<Value> {
        let mut command =
            session_fixture_command_in(workspace, &fixture_environment(directory.path()));
        set_fixture_home(&mut command, &home);
        let mut child = command.args(args).stdin(Stdio::piped()).spawn_fixture()?;
        writeln!(child.stdin.take().expect("piped stdin"), "{prompt}\n/exit")?;
        let (_, request) = serve_model_fixture(&listener, &mut child)?;
        let output = wait_without_model_request(&listener, child)?;
        assert!(output.status.success(), "{output:?}");
        Ok(request)
    };

    for (workspace, args, prompt) in [
        (first.as_path(), &[][..], "First project prompt"),
        (second.as_path(), &[][..], "Second project prompt"),
        (
            first.as_path(),
            &FIXTURE_SESSION_ARGS,
            "Named session prompt",
        ),
    ] {
        let request = run(workspace, args, prompt)?;
        assert_eq!(request["messages"].as_array().unwrap().len(), 2);
        assert_eq!(request["messages"][1]["content"], prompt);
    }

    let request = run(&first, &[], "Follow-up")?;
    assert_eq!(request["messages"][1]["content"], "First project prompt");
    assert_eq!(request["messages"][2]["content"], "Fixture response");
    assert_eq!(request["messages"][3]["content"], "Follow-up");
    let nested = first.join("src");
    std::fs::create_dir(&nested)?;
    let request = run(&nested, &[], "/mode read-only\nNested")?;
    assert_eq!(request["messages"][1]["content"], "First project prompt");
    let offers_edit = |request: &Value| {
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["function"]["name"] == "edit")
    };
    assert!(!offers_edit(&request));
    assert!(!nested.join(".agentor").exists());
    let moved = directory.path().join("renamed");
    std::fs::rename(&first, &moved)?;
    // The environment knows a working root by its path: elsewhere the project
    // starts anew, without the modes granted to the old place, and its
    // sessions wait for it there.
    let request = run(&moved, &[], "Moved")?;
    assert_eq!(request["messages"].as_array().unwrap().len(), 2);
    assert!(
        offers_edit(&request),
        "new roots use the default Read/Write mode"
    );
    std::fs::rename(&moved, &first)?;
    let request = run(&first, &[], "Returned")?;
    assert_eq!(request["messages"][5]["content"], "Nested");
    assert!(!offers_edit(&request));
    Ok(())
}

fn saved_question_resumes_across_processes(headless: bool) -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let listener = session_model_fixture(directory.path())?;
    let home = fixture_home(directory.path())?;
    let auto_run = |prompt: &str| {
        let mut command = session_fixture_command(directory.path());
        set_fixture_home(&mut command, &home);
        command
            .args(["run", "--format", "json"])
            .args(FIXTURE_SESSION_ARGS)
            .arg(prompt);
        command
    };
    let list = |root: &Path| {
        session_fixture_command_in(root, &fixture_environment(directory.path()))
            .args(["session", "list"])
            .output()
    };
    let empty = list(directory.path())?;
    assert!(empty.status.success(), "{empty:?}");
    assert_eq!(serde_json::from_slice::<Value>(&empty.stdout)?, json!([]));
    let resume_headless = || {
        let mut command = session_fixture_command(directory.path());
        set_fixture_home(&mut command, &home);
        command
            .args(["run", "resume", "--format", "jsonl"])
            .args(FIXTURE_SESSION_ARGS)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    };
    let inspect = || {
        session_fixture_command(directory.path())
            .args(["session", "question"])
            .args(FIXTURE_SESSION_ARGS)
            .output()
    };
    let status = |id| {
        session_fixture_command(directory.path())
            .args(["session", "status", "--session", id])
            .output()
    };
    assert_eq!(inspect()?.stdout, b"null\n");
    assert_eq!(status("named")?.stdout, b"{\"status\":\"unknown\"}\n");
    if headless {
        let output = wait_without_model_request(&listener, resume_headless().spawn_fixture()?)?;
        assert_eq!(output.status.code(), Some(1), "{output:?}");
    }
    let options = json!([
        {"id":"fast", "label":"Fast path"},
        {"id":"careful", "label":"Careful path"}
    ]);
    let question = "Which paths should I check?";
    let arguments = json!({"question": question, "options": options, "multiple": true});
    let response = fixture_tool_call("question", "call_choice", arguments);

    let mut child = auto_run("Check the paths").spawn_fixture()?;
    let (headers, _) = serve_model_fixture_response(&listener, &mut child, &response)?;
    assert!(headers.iter().any(|header| header.eq_ignore_ascii_case("authorization: Bearer auto-fixture-key\r\n")));
    let output = wait_without_model_request(&listener, child)?;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let local = list(directory.path())?;
    assert!(local.status.success(), "{local:?}");
    assert_eq!(local.stdout, b"[\"named\"]\n");
    let other = tempfile::tempdir()?;
    let outside = list(other.path())?;
    assert!(outside.status.success(), "{outside:?}");
    assert_eq!(outside.stdout, b"[]\n");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout)?,
        json!({"type":"result", "session_id":"named", "artifacts":[], "status":"needs_input",
            "question":{"id":1, "text":question, "options":options, "multiple":true}})
    );

    let child =
        headless_session_command(directory.path(), "Do a different task").spawn_fixture()?;
    let output = wait_without_model_request(&listener, child)?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let result: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(result["session_id"], "named");
    assert_eq!(result["status"], "failed");
    assert_eq!(result["error"], "session");
    if headless {
        let output = wait_without_model_request(&listener, resume_headless().spawn_fixture()?)?;
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let result: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(result["error"], "session");
    }
    let saved = inspect()?;
    assert!(saved.status.success(), "{saved:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&saved.stdout)?,
        json!({"id":1, "text":question, "options":options, "multiple":true})
    );
    assert_eq!(
        status("named")?.stdout,
        b"{\"status\":\"question_pending\",\"question_id\":1}\n"
    );
    assert_eq!(status("missing")?.stdout, b"{\"status\":\"unknown\"}\n");

    let resume = || {
        let mut command = session_fixture_command(directory.path());
        command
            .args(["--config", "config.toml"])
            .args(FIXTURE_SESSION_ARGS)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    };
    let child = resume().stdin(Stdio::null()).spawn_fixture()?;
    let output = wait_without_model_request(&listener, child)?;
    assert!(output.status.success(), "{output:?}");
    let terminal = String::from_utf8_lossy(&output.stdout);
    assert!(terminal.contains(question), "{terminal}");
    assert!(terminal.contains("1. Fast path\n"), "{terminal}");
    assert!(terminal.contains("2. Careful path\n"), "{terminal}");
    assert!(
        terminal.contains("Answer #1 (comma-separated numbers"),
        "{terminal}"
    );

    let save_answer = |question_id, answer| {
        session_fixture_command(directory.path())
            .args(["session", "answer"])
            .args(FIXTURE_SESSION_ARGS)
            .args(["--question", question_id, "--", answer])
            .output()
    };
    for (id, answer) in [("2", "1,2"), ("1", "9"), ("1", " \t")] {
        assert!(!save_answer(id, answer)?.status.success());
        assert_eq!(inspect()?.stdout, saved.stdout);
    }
    let answered = save_answer("1", "1,2")?;
    assert!(answered.status.success(), "{answered:?}");
    assert!(answered.stdout.is_empty());
    assert_eq!(inspect()?.stdout, b"null\n");
    assert_eq!(
        status("named")?.stdout,
        b"{\"status\":\"answer_recorded\",\"question_id\":1}\n"
    );
    assert!(!save_answer("1", "2")?.status.success());

    let mut child = if headless {
        resume_headless().stdin(Stdio::null()).spawn_fixture()?
    } else {
        let mut child = resume().stdin(Stdio::piped()).spawn_fixture()?;
        let mut input = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("missing piped stdin"))?;
        writeln!(input, "/continue")?;
        child
    };
    let (headers, request) = serve_model_fixture(&listener, &mut child)?;
    assert_eq!(headers.iter().any(|header| header.eq_ignore_ascii_case("authorization: Bearer auto-fixture-key\r\n")), headless);
    let output = wait_without_model_request(&listener, child)?;
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("Fixture response"));
    assert_eq!(status("named")?.stdout, b"{\"status\":\"completed\"}\n");
    if headless {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let final_record = stdout
            .lines()
            .last()
            .ok_or_else(|| io::Error::other("missing final record"))?;
        let result: Value = serde_json::from_str(final_record)?;
        assert_eq!(result["status"], "completed");
        assert_eq!(result["session_id"], "named");
        let repeat = wait_without_model_request(&listener, resume_headless().spawn_fixture()?)?;
        assert_eq!(repeat.status.code(), Some(1), "{repeat:?}");
    }
    let messages = request["messages"]
        .as_array()
        .ok_or_else(|| io::Error::other("missing model messages"))?;
    assert_eq!(
        messages[1],
        json!({"role":"user", "content":"Check the paths"})
    );
    assert_eq!(messages.len(), 4);
    let answer = &messages[3];
    assert_eq!(answer["role"], "tool");
    assert_eq!(answer["tool_call_id"], "call_choice");
    let content = answer["content"]
        .as_str()
        .ok_or_else(|| io::Error::other("missing tool answer"))?;
    assert_eq!(
        serde_json::from_str::<Value>(content)?,
        json!({"status":"answered", "selected":["fast", "careful"]})
    );
    let resolved = inspect()?;
    assert!(resolved.status.success(), "{resolved:?}");
    assert_eq!(resolved.stdout, b"null\n");
    Ok(())
}

const FIXTURE_SESSION_ARGS: [&str; 2] = ["--session", "named"];

fn session_model_fixture(directory: &Path) -> io::Result<TcpListener> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    std::fs::write(
        directory.join("config.toml"),
        format!(
            r#"
[defaults]
model = "fixture/default"
[providers.fixture]
type = "openai-compatible"
base_url = "http://{address}/v1"
discovery = false
api_key_env = "AGENTOR_HEADLESS_FIXTURE_KEY"
[providers.fixture.models.default]
id = "fixture"
"#
        ),
    )?;
    Ok(listener)
}

fn fixture_environment(directory: &Path) -> std::path::PathBuf {
    directory.join("environment")
}

fn session_fixture_command(directory: &Path) -> Command {
    session_fixture_command_in(directory, &fixture_environment(directory))
}

fn session_fixture_command_in(directory: &Path, environment: &Path) -> Command {
    let mut command = support::binary::agentor_in(environment);
    command
        .current_dir(directory)
        .env_remove("AGENTOR_HEADLESS_FIXTURE_KEY")
        .env("NO_PROXY", "127.0.0.1");
    command
}

fn fixture_home(directory: &Path) -> io::Result<std::path::PathBuf> {
    let home = directory.join("home");
    let config_dir = home.join(".config/agentor");
    std::fs::create_dir_all(&config_dir)?;
    let config = std::fs::read_to_string(directory.join("config.toml"))?;
    let config = config.replace(
        "api_key_env = \"AGENTOR_HEADLESS_FIXTURE_KEY\"",
        "api_key = 'auto-fixture-key'",
    );
    std::fs::write(config_dir.join("config.toml"), config)?;
    Ok(home)
}

fn set_fixture_home(command: &mut Command, home: &Path) {
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("AGENTOR_DIAGNOSTICS");
}

fn headless_session_command(directory: &Path, prompt: &str) -> Command {
    let mut command = session_fixture_command(directory);
    command
        .args(["run", "--config", "config.toml", "--format", "json"])
        .args(FIXTURE_SESSION_ARGS)
        .arg(prompt);
    command
}

#[test]
fn initializes_a_workflow_snapshot_only_after_confirmation() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("workflow.toml"),
        "[workflow]\nname = 'check'\n\
         [[steps]]\nid = 'first'\nagent = 'Reader'\nprompt = 'private prompt'\n\
         [[steps]]\nid = 'second'\nagent = 'Reader'\nprompt = 'check'\ndepends_on = ['first']\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        support::binary::agentor()
            .current_dir(directory.path())
            .arg("workflow")
            .args(args)
            .output()
            .unwrap()
    };
    let path = directory.path().join("state file.json");
    let unconfirmed = run(&["snapshot-init", "workflow.toml", "state file.json"]);
    assert!(!unconfirmed.status.success());
    assert!(!path.exists());

    let args = [
        "snapshot-init",
        "--confirm",
        "workflow.toml",
        "state file.json",
    ];
    let created = run(&args);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let bytes = std::fs::read(&path).unwrap();
    let snapshot: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(snapshot["transitions"], serde_json::json!([]));

    let ready = run(&["snapshot-ready", "state file.json"]);
    assert!(ready.status.success());
    assert_eq!(ready.stdout, b"Ready steps: [\"first\"]\n");
    let existing = run(&args);
    assert!(!existing.status.success());
    assert!(String::from_utf8_lossy(&existing.stderr).contains("already exists"));
    assert_eq!(std::fs::read(path).unwrap(), bytes);
}

#[test]
fn workflow_order_prints_dependency_order_without_prompts() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("local workflow.toml"),
        "[workflow]\nname = 'check'\n\
         [[steps]]\nid = 'second'\nagent = 'Reader'\nprompt = 'private prompt'\ndepends_on = ['first']\n\
         [[steps]]\nid = 'first'\nagent = 'Reader'\nprompt = 'private prompt'\n",
    )
    .unwrap();
    let output = support::binary::agentor()
        .current_dir(directory.path())
        .args(["workflow", "order", "local workflow.toml"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(output.stdout, b"Step order: [\"first\", \"second\"]\n");
}

#[test]
fn workflow_profiles_reports_a_complete_mapping_or_no_output() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("config.toml"),
        r#"
[defaults]
model = "fixture/default"
[providers.fixture]
type = "openai-compatible"
base_url = "https://example.invalid/v1"
api_key_env = "AGENTOR_UNUSED_FIXTURE_KEY"
[providers.fixture.models.default]
id = "fixture-model"
[agents.Reader]
model = "fixture/default"
instructions = "private instructions"
"#,
    )
    .unwrap();
    let workflow = directory.path().join("local workflow.toml");
    let run = |profile| {
        std::fs::write(
            &workflow,
            format!(
                "[workflow]\nname = 'check'\n[[steps]]\nid = 'first'\nagent = 'Reader'\nprompt = 'private prompt'\n\
                 [[steps]]\nid = 'last'\nagent = '{profile}'\nprompt = 'private prompt'\n"
            ),
        )
        .unwrap();
        support::binary::agentor()
            .current_dir(directory.path())
            .args(["workflow", "profiles", "local workflow.toml", "config.toml"])
            .output()
            .unwrap()
    };
    let success = run("Reader");
    assert!(success.status.success());
    assert!(success.stderr.is_empty());
    assert_eq!(
        success.stdout,
        b"Step profiles: 2\n\"first\"\t\"Reader\"\t\"fixture-model\"\n\"last\"\t\"Reader\"\t\"fixture-model\"\n"
    );

    let failure = run("reader");
    assert!(!failure.status.success());
    assert!(failure.stdout.is_empty());
    let diagnostic = String::from_utf8(failure.stderr).unwrap();
    assert!(diagnostic.contains("step \"last\" needs profile \"reader\""));
    assert!(!diagnostic.contains("private"));
}

/// The configured system text of a request, without the request-only
/// `Session environment` status that the runtime appends for providers that
/// take no system message after the history. The status must be present.
fn configured_system(request: &Value) -> String {
    let content = request["messages"][0]["content"]
        .as_str()
        .unwrap_or_else(|| panic!("missing system message: {request}"));
    let (configured, status) = content
        .rsplit_once("\n\nSession environment: ")
        .unwrap_or_else(|| panic!("missing environment status: {content}"));
    assert!(status.starts_with("client="), "{status}");
    assert!(!status.contains("\n\n"), "{status}");
    configured.to_owned()
}

fn workspace_prompt(root: &Path, instructions: &str) -> String {
    format!(
        "{instructions}\n\nSession workspace: {:?}\nHost: {} {}",
        root.canonicalize()
            .unwrap_or_else(|error| panic!("fixture workspace: {error}")),
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

fn profile_model_fixture(directory: &Path) -> io::Result<TcpListener> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    std::fs::write(directory.join("system.md"), "Configured system")?;
    std::fs::write(
        directory.join("config.toml"),
        format!(
            r#"
[defaults]
model = "standard/primary"

[prompts]
system = "system.md"

[providers.standard]
type = "openai-compatible"
base_url = "http://{address}/default"
discovery = false
api_key_env = "AGENTOR_FIXTURE_DEFAULT_KEY"

[providers.standard.models.primary]
id = "default-fixture"
context_window = 32768
max_output_tokens = 64

[providers.alternate]
type = "openai-compatible"
base_url = "http://{address}/profile"
discovery = false
api_key_env = "AGENTOR_FIXTURE_PROFILE_KEY"

[providers.alternate.models.primary]
id = "profile-fixture"
context_window = 16384
max_output_tokens = 256
edit_format = "hashline"

[agents.Reviewer]
model = "alternate/primary"
instructions = "  Review fixture.\n"
"#
        ),
    )?;
    Ok(listener)
}

fn profile_fixture_command(directory: &Path) -> Command {
    let mut command = support::binary::agentor_in(&fixture_environment(directory));
    set_fixture_home(&mut command, &directory.join("home"));
    command
        .current_dir(directory)
        .env("AGENTOR_FIXTURE_DEFAULT_KEY", "default-key")
        .env("AGENTOR_FIXTURE_PROFILE_KEY", "profile-key")
        .env("NO_PROXY", "127.0.0.1");
    command
}

#[test]
fn selects_an_agent_profile_interactively_and_in_workflow_steps() {
    let directory = tempfile::tempdir().unwrap();
    let listener = profile_model_fixture(directory.path()).unwrap();
    let command = || profile_fixture_command(directory.path());
    let profiles = command()
        .args(["profiles", "list", "config.toml"])
        .output()
        .unwrap();
    assert!(profiles.status.success());
    assert!(profiles.stderr.is_empty());
    assert_eq!(profiles.stdout, b"Reviewer\tprofile-fixture\n");
    let snapshot = serde_json::json!({
        "format": "agentor-workflow-run", "version": 1,
        "spec": {"workflow": {"name": "example"}, "steps": [
            {"id": "first", "agent": "Reviewer", "prompt": "Prepare"},
            {"id": "last", "agent": "Reviewer", "prompt": "Review", "depends_on": ["first"]}
        ]},
        "transitions": [
            {"start": {"step": "first"}},
            {"finish": {"step": "first", "outcome": {"succeeded": "Prepared document"}}}
        ]
    })
    .to_string();
    let snapshot_path = directory.path().join("state file.json");
    std::fs::write(&snapshot_path, &snapshot).unwrap();
    let snapshot_step = |confirmed, id| {
        let mut command = command();
        command.args(["workflow", "run-snapshot-step"]);
        if confirmed {
            command.arg("--confirm");
        }
        command.args(["state file.json", "config.toml", id]);
        command
    };
    for (confirmed, id, diagnostic) in [
        (false, "last", "--confirm"),
        (true, "first", "not ready"),
        (true, "Last", "not found"),
    ] {
        let output = snapshot_step(confirmed, id).output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains(diagnostic));
    }
    let mut child = snapshot_step(true, "last").spawn_fixture().unwrap();
    let (headers, request) = serve_model_fixture(&listener, &mut child).unwrap();
    let output = wait_without_model_request(&listener, child).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"Fixture response\n");
    assert!(headers[0].starts_with("POST /profile/chat/completions "));
    assert!(
        request
            .get("tools")
            .is_none_or(|tools| tools.as_array().is_some_and(Vec::is_empty))
    );
    let content: Value =
        serde_json::from_str(request["messages"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(
        content,
        serde_json::json!({
            "prompt": "Review",
            "dependency_results": [{"id": "first", "result": "Prepared document"}]
        })
    );
    assert_eq!(std::fs::read_to_string(snapshot_path).unwrap(), snapshot);
    std::fs::write(
        directory.path().join("single workflow.toml"),
        "[workflow]\nname = 'check'\n[[steps]]\nid = 'root'\nagent = 'Reviewer'\nprompt = 'Check the document'\n",
    )
    .unwrap();
    let unconfirmed = command()
        .args([
            "workflow",
            "run-step",
            "single workflow.toml",
            "config.toml",
            "root",
        ])
        .output()
        .unwrap();
    assert!(!unconfirmed.status.success());
    assert!(unconfirmed.stdout.is_empty());
    let mut child = command()
        .args([
            "workflow",
            "run-step",
            "--confirm",
            "single workflow.toml",
            "config.toml",
            "root",
        ])
        .spawn_fixture()
        .unwrap();
    let (headers, request) = serve_model_fixture(&listener, &mut child).unwrap();
    let output = wait_without_model_request(&listener, child).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"Fixture response\n");
    assert!(headers[0].starts_with("POST /profile/chat/completions "));
    assert!(
        headers
            .iter()
            .any(|header| header.eq_ignore_ascii_case("authorization: Bearer profile-key\r\n"))
    );
    assert_eq!(request["model"], "profile-fixture");
    assert_eq!(request["max_completion_tokens"], 256);
    assert_eq!(
        request["messages"],
        serde_json::json!([
            {"role":"system", "content":"Configured system\n\n  Review fixture.\n"},
            {"role":"user", "content":"Check the document"}
        ])
    );
    assert!(
        request
            .get("tools")
            .is_none_or(|tools| tools.as_array().is_some_and(Vec::is_empty))
    );
    for args in [
        &["--config", "config.toml", "--agent", "reviewer"][..],
        &["--config", "config.toml", "--agent"],
        &[
            "--config",
            "config.toml",
            "--agent",
            "Reviewer",
            "--agent",
            "Reviewer",
        ],
    ] {
        let output = command().args(args).output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let diagnostic = String::from_utf8(output.stderr).unwrap();
        if args.last() == Some(&"reviewer") {
            assert!(diagnostic.contains("unknown agent profile \"reviewer\""));
        } else if args.last() == Some(&"--agent") {
            assert!(diagnostic.contains("a value is required for '--agent"));
        } else {
            assert!(diagnostic.contains("cannot be used multiple times"));
        }
    }

    for (options, endpoint, model, max_tokens, instructions, edit_keys, window) in [
        (
            &["--agent", "Reviewer", "--mode", "read-write"][..],
            "profile",
            "profile-fixture",
            256,
            "Configured system\n\n  Review fixture.\n",
            &["first", "last", "new"][..],
            16384,
        ),
        (
            &["--mode", "read-write", "--session", "default"][..],
            "default",
            "default-fixture",
            64,
            "Configured system",
            &["old", "new"][..],
            32768,
        ),
    ] {
        let mut child = command()
            .args(["--config", "config.toml"])
            .args(options)
            .stdin(Stdio::piped())
            .spawn_fixture()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"Hello\n/context\n/exit\n")
            .unwrap();
        let (headers, request) = serve_model_fixture(&listener, &mut child).unwrap();
        let output = wait_without_model_request(&listener, child).unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(headers[0].starts_with(&format!("POST /{endpoint}/chat/completions ")));
        assert!(headers.iter().any(|header| {
            header.eq_ignore_ascii_case(&format!("authorization: Bearer {endpoint}-key\r\n"))
        }));
        assert_eq!(request["model"], model);
        assert_eq!(request["max_completion_tokens"], max_tokens);
        assert_eq!(
            configured_system(&request),
            workspace_prompt(directory.path(), instructions)
        );
        assert_eq!(request["messages"][1]["content"], "Hello");
        let edit = request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["function"]["name"] == "edit")
            .unwrap();
        assert_eq!(
            edit["function"]["parameters"]["properties"]["changes"]["items"]["required"],
            json!(edit_keys),
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("Fixture response"));
        assert!(stdout.contains(&format!("Window: {window} tokens")));
    }
}

#[test]
fn provider_only_startup_selects_and_restores_nested_id_from_cache() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let listener = TcpListener::bind("127.0.0.1:0")?;
    std::fs::write(
        root.join("config.toml"),
        format!(
            "[providers.local]\ntype='openai-compatible'\nbase_url='http://{}/v1'\napi_key='test'\n",
            listener.local_addr()?
        ),
    )?;
    let home = fixture_home(root)?;
    let serve_catalog = |mut stream: std::net::TcpStream| -> io::Result<()> {
        let mut lines = BufReader::new(&mut stream).lines();
        assert_eq!(
            lines.next().transpose()?.as_deref(),
            Some("GET /v1/models HTTP/1.1")
        );
        for line in lines {
            if line?.is_empty() {
                break;
            }
        }
        let body = r#"{"data":[{"id":"alpha","context_window":32000,"max_output_tokens":4000},{"id":"org/family/model","context_window":872000,"max_output_tokens":128000}]}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    for (script, source) in [("2\n/model info", "provider"), ("/model info", "cache")] {
        let mut command = session_fixture_command(root);
        set_fixture_home(&mut command, &home);
        let mut child = command.stdin(Stdio::piped()).spawn_fixture()?;
        writeln!(child.stdin.take().unwrap(), "{script}\n/exit")?;
        if source == "provider" {
            serve_catalog(
                accept_request(&listener, &mut child)?.expect("model discovery request"),
            )?;
        }
        let output = wait_without_model_request(&listener, child)?;
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            text.contains("local/org/family/model") && text.contains(&format!("872000 ({source})")),
            "{text}"
        );
    }
    drop(listener);
    let mut command = session_fixture_command(root);
    set_fixture_home(&mut command, &home);
    let output = command.args(["run", "hello"]).output()?;
    assert!(!output.status.success());
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(
        text.contains("local/alpha") && text.contains("local/org/family/model"),
        "{output:?}"
    );
    Ok(())
}

#[test]
fn interactive_reasoning_effort_validates_overrides_and_restores_model_default() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let listener = profile_model_fixture(directory.path())?;
    let config = directory.path().join("config.toml");
    let contents = std::fs::read_to_string(&config)?.replace(
        "id = \"default-fixture\"",
        "id = \"default-fixture\"\nreasoning_effort = \"low\"\nreasoning_efforts = [\"none\", \"low\", \"high\"]",
    );
    std::fs::write(config, contents)?;

    let run = |script: &str| -> io::Result<(Value, String)> {
        let mut child = profile_fixture_command(directory.path())
            .args(["--config", "config.toml"])
            .stdin(Stdio::piped())
            .spawn_fixture()?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("missing fixture stdin"))?;
        writeln!(stdin, "{script}\n/exit")?;
        drop(stdin);
        let (_, request) = serve_model_fixture(&listener, &mut child)?;
        let output = wait_without_model_request(&listener, child)?;
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).map_err(io::Error::other)?;
        Ok((request, text))
    };

    let (request, text) = run("/help\n/effort\n/effort none\n/effort medium\n/effort typo\nFirst")?;
    for expected in [
        "/effort [level|default]",
        "Reasoning effort · low",
        "Available: default none low high",
        "Reasoning effort changed · none",
        "Reasoning effort 'medium' is not supported by this model",
        "Unknown reasoning effort 'typo'",
    ] {
        assert!(text.contains(expected), "expected {expected:?} in {text:?}");
    }
    assert_eq!(request["reasoning_effort"], "none");

    let (request, text) = run("/effort\n/effort default\nSecond")?;
    assert!(text.contains("Reasoning effort · none"), "{text:?}");
    assert!(text.contains("Reasoning effort changed · low"), "{text:?}");
    assert_eq!(request["reasoning_effort"], "low");
    Ok(())
}

/// The console names the offer, takes the decision only as a command and
/// sends exactly one message to the chosen model.
#[test]
fn interactive_next_model_needs_a_command_and_serves_one_message() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let listener = profile_model_fixture(directory.path())?;
    let config = directory.path().join("config.toml");
    let contents = std::fs::read_to_string(&config)?.replace(
        "[providers.alternate]\n",
        "[providers.standard.models.other]\nid = \"other-fixture\"\ncontext_window = 32768\nmax_output_tokens = 64\n\n[providers.alternate]\n",
    );
    std::fs::write(
        config,
        format!("{contents}\n[environment_control]\nmode = \"once\"\n"),
    )?;
    let mut child = profile_fixture_command(directory.path())
        .args(["--config", "config.toml"])
        .stdin(Stdio::piped())
        .spawn_fixture()?;
    // "yes" in the chat is a message: it decides nothing and ends the offer.
    writeln!(
        child.stdin.take().unwrap(),
        "/next-model\nOffer\nyes\nOffer again\n/next-model\n/next-model use\nOnce\nAfter\n/exit"
    )?;
    let offer = |child: &mut Child, expected: &str| -> io::Result<()> {
        serve_model_fixture_with(&listener, child, |request| {
            assert_eq!(request["model"], "default-fixture");
            assert_eq!(
                request["messages"].as_array().unwrap().last().unwrap()["content"],
                expected
            );
            Ok(fixture_tool_call(
                "session_propose_model",
                "propose",
                json!({"model_key":"standard/other"}),
            ))
        })?;
        let (_, request) = serve_model_fixture(&listener, child)?;
        assert_eq!(request["model"], "default-fixture");
        Ok(())
    };
    offer(&mut child, "Offer")?;
    let (_, yes) = serve_model_fixture(&listener, &mut child)?;
    assert_eq!(yes["model"], "default-fixture");
    offer(&mut child, "Offer again")?;
    for (text, model) in [("Once", "other-fixture"), ("After", "default-fixture")] {
        let (_, request) = serve_model_fixture(&listener, &mut child)?;
        assert_eq!(request["model"], model, "{text}");
        let last = request["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        assert_eq!(without_status(last), text);
        // Both the switch and the return are named once.
        assert!(last.contains("Changed since your previous response: model was"));
    }
    let output = wait_without_model_request(&listener, child)?;
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).map_err(io::Error::other)?;
    for expected in [
        "No model is offered.",
        "/next-model · Use standard/other for one message?",
        "standard/other will not be used · another message came first",
        "Now standard/primary · connection standard · #1",
        "/next-model use",
        "standard/other for the next message, then back to standard/primary",
        "Message sent to standard/other · the next one goes to standard/primary",
    ] {
        assert!(text.contains(expected), "expected {expected:?} in {text}");
    }
    Ok(())
}

/// The project default through the commands an operator has: set in one
/// process, used by the next, recovered without a configuration.
#[test]
fn a_default_model_is_saved_for_new_sessions_and_reset_offline() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let listener = profile_model_fixture(directory.path())?;
    let config = directory.path().join("config.toml");
    let contents = std::fs::read_to_string(&config)?.replace(
        "[providers.alternate]\n",
        "[providers.standard.models.other]\nid = \"other-fixture\"\ncontext_window = 32768\nmax_output_tokens = 64\n\n[providers.alternate]\n",
    );
    std::fs::write(&config, &contents)?;
    let run = |script: &str, models: &[&str]| -> io::Result<String> {
        let mut child = profile_fixture_command(directory.path())
            .args(["--config", "config.toml"])
            .stdin(Stdio::piped())
            .spawn_fixture()?;
        writeln!(child.stdin.take().unwrap(), "{script}\n/exit")?;
        for model in models {
            let (_, request) = serve_model_fixture(&listener, &mut child)?;
            assert_eq!(request["model"], *model, "{script}");
        }
        let output = wait_without_model_request(&listener, child)?;
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).map_err(io::Error::other)
    };
    let offline = |arguments: &[&str]| -> io::Result<String> {
        let output = profile_fixture_command(directory.path())
            .args(arguments)
            .output()?;
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).map_err(io::Error::other)
    };

    let text = run(
        "/default-model\n/default-model alternate/primary\n/default-model standard/other\nStay\n/new Second\nFresh",
        &["default-fixture", "other-fixture"],
    )?;
    for expected in [
        "This project has no default model.",
        "Choose a model of this conversation's connection.",
        "New conversations of this project: no project default → standard/other",
        "This conversation keeps its model · /default-model undo",
    ] {
        assert!(text.contains(expected), "expected {expected:?} in {text}");
    }
    run("/new Third\nAfter a restart", &["other-fixture"])?;

    // The recovery reads no configuration and contacts no model.
    std::fs::write(&config, "not a configuration")?;
    let shown = offline(&["default-model"])?;
    assert!(shown.contains("use standard/other"), "{shown}");
    assert!(shown.contains("#1  none → standard/other"), "{shown}");
    let reset = offline(&["default-model", "--reset"])?;
    assert!(reset.contains("no longer use standard/other"), "{reset}");
    let again = offline(&["default-model", "--reset"])?;
    assert!(again.contains("has no default model"), "{again}");

    // The undo of the reset is an ordinary change of the next process.
    std::fs::write(&config, &contents)?;
    let text = run(
        "/new Fourth\nInherited\n/default-model undo\n/new Fifth\nRestored",
        &["default-fixture", "other-fixture"],
    )?;
    assert!(
        text.contains("no project default → standard/other"),
        "{text}"
    );
    Ok(())
}

#[test]
fn interactive_choices_follow_the_session_across_processes() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let listener = profile_model_fixture(directory.path())?;
    let run = |script: &str| -> io::Result<Value> {
        let mut child = profile_fixture_command(directory.path())
            .args(["--config", "config.toml"])
            .stdin(Stdio::piped())
            .spawn_fixture()?;
        writeln!(child.stdin.take().unwrap(), "{script}\n/exit")?;
        // Exercise both compaction requests independently of tool catalog size.
        for (index, _) in script.matches("/compact-generate ").enumerate() {
            let (_, summary) = serve_model_fixture(&listener, &mut child)?;
            assert!(summary["tools"].as_array().is_none_or(Vec::is_empty));
            let history = summary["messages"][1]["content"].as_str().unwrap();
            assert!(history.contains(["First", "Back"][index]), "{history}");
        }
        let (_, ordinary) = serve_model_fixture(&listener, &mut child)?;
        let output = wait_without_model_request(&listener, child)?;
        assert!(output.status.success(), "{output:?}");
        Ok(ordinary)
    };
    let first = run(
        "/session rename Original\n/mode read-write\n/profile Reviewer\n/model standard/primary\nFirst",
    )?;
    let second =
        run("/new Second\n/mode read-only\n/profile default\n/model alternate/primary\nSecond")?;
    assert_eq!(second["messages"].as_array().unwrap().len(), 2);
    let next = run("Again")?;
    assert_eq!(next["model"], "profile-fixture");
    assert_eq!(
        configured_system(&next),
        workspace_prompt(directory.path(), "Configured system")
    );
    assert_eq!(next["messages"][1]["content"], "Second");
    let original = run("/session switch 1\nBack")?;
    assert_eq!(original["model"], "default-fixture");
    assert_eq!(
        configured_system(&original),
        workspace_prompt(directory.path(), "Configured system\n\n  Review fixture.\n")
    );
    assert_eq!(original["messages"][1]["content"], "First");
    assert_eq!(original["tools"], first["tools"]);
    assert_ne!(original["tools"], next["tools"]);
    let fork = run("/fork Branch\nBranch only")?;
    assert_eq!(fork["messages"][3]["content"], "Back");
    let back = run("/session switch 1\n/session delete 3\nyes\nOriginal only")?;
    assert_eq!(back["messages"][5]["content"], "Original only");
    let config = directory.path().join("config.toml");
    let contents = std::fs::read_to_string(&config)?;
    std::fs::write(
        config,
        contents
            .replace("standard/primary", "standard/replacement")
            .replace(
                "models.primary]\nid = \"default-fixture\"",
                "models.replacement]\nid = \"replacement-fixture\"",
            )
            .replace("agents.Reviewer", "agents.Renamed"),
    )?;
    let recovered =
        run("/model missing/alias\n/compact-generate 1\n/compact-generate 2\nAfter config change")?;
    assert_eq!(recovered["model"], "replacement-fixture");
    assert_eq!(
        configured_system(&recovered),
        workspace_prompt(directory.path(), "Configured system")
    );
    assert_eq!(
        recovered["messages"].as_array().unwrap().last().unwrap()["content"],
        "After config change"
    );
    Ok(())
}

#[test]
fn interactive_recalls_only_current_project_memory_after_restart() -> io::Result<()> {
    use agentor_memory::{
        MemoryEntry, MemoryId, MemoryScope, MemorySource, MemoryStore, Provenance, ScopeId,
    };

    let directory = tempfile::tempdir()?;
    let root = directory.path();
    std::fs::create_dir(root.join(".agentor"))?;
    let listener = profile_model_fixture(root)?;
    let launch = |input: &str| -> io::Result<Child> {
        let mut child = profile_fixture_command(root)
            .args(["--config", "config.toml"])
            .stdin(Stdio::piped())
            .spawn_fixture()?;
        child.stdin.take().unwrap().write_all(input.as_bytes())?;
        Ok(child)
    };

    let saved = wait_without_model_request(
        &listener,
        launch(
            "/memory-add release Use the sapphire release channel.\n/memory-add unrelated Use tabs in reports.\n/exit\n",
        )?,
    )?;
    assert!(saved.status.success(), "{saved:?}");
    assert!(String::from_utf8_lossy(&saved.stdout).contains("Memory added."));

    let store = MemoryStore::open(root.join(".agentor/local/memory.sqlite3")).unwrap();
    for (scope, text) in [
        (
            MemoryScope::Project(ScopeId::new("neighbor").unwrap()),
            "Neighbor private release channel",
        ),
        (MemoryScope::User, "User private release channel"),
    ] {
        store
            .insert(&MemoryEntry {
                scope,
                id: MemoryId::new("release").unwrap(),
                text: text.into(),
                provenance: Provenance {
                    source: MemorySource::User,
                    reference: None,
                    recorded_at_unix_ms: 1,
                },
            })
            .unwrap();
    }

    let prompt = "Which release channel should we use?";
    let mut child = launch(&format!("/new Release\n{prompt}\n/exit\n"))?;
    let (_, request) = serve_model_fixture(&listener, &mut child)?;
    assert!(
        wait_without_model_request(&listener, child)?
            .status
            .success()
    );
    let messages = request["messages"].as_array().unwrap();
    assert_eq!(
        messages.last().unwrap(),
        &json!({"role":"user", "content":prompt})
    );
    let memory = messages[1]["content"].as_str().unwrap();
    let (guidance, data) = memory.split_once('\n').unwrap();
    assert!(guidance.contains("Follow the current user request"));
    assert_eq!(messages[1]["role"], "assistant");
    let data: Value = serde_json::from_str(data)?;
    assert_eq!(data["text"], "Use the sapphire release channel.");
    assert_eq!(data["scope"], "project");
    assert_eq!(data["source"], "user");
    assert_eq!(messages.len(), 3);

    let shared = root.join(".agentor/memory/decisions");
    std::fs::create_dir_all(&shared)?;
    std::fs::write(
        shared.join("release.md"),
        "---\nid: release\ntype: decision\nstatus: active\nsource: user\n---\nRelease channel is emerald.",
    )?;
    let mut child = launch(&format!("/memory-delete release\nyes\n{prompt}\n/exit\n"))?;
    let (_, request) = serve_model_fixture(&listener, &mut child)?;
    let output = wait_without_model_request(&listener, child)?;
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("Memory deleted."));
    let messages = request["messages"].as_array().unwrap();
    // The prior user/assistant turn was persisted; its recalled memory was not.
    assert_eq!(messages.len(), 5);
    assert_eq!(messages[3]["role"], "assistant");
    let (_, data) = messages[3]["content"]
        .as_str()
        .unwrap()
        .split_once('\n')
        .unwrap();
    let note: Value = serde_json::from_str(data)?;
    assert_eq!(note["text"], "Release channel is emerald.");
    assert_eq!(note["reference"], ".agentor/memory/decisions/release.md");
    assert_eq!(messages[1], json!({"role":"user", "content":prompt}));
    assert_eq!(messages[4], messages[1]);
    Ok(())
}

#[test]
fn sends_scoped_project_and_configured_instructions_on_first_request() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let listener = profile_model_fixture(root)?;
    std::fs::create_dir(root.join(".agentor"))?;
    let module = root.join("module");
    std::fs::create_dir(&module)?;
    std::fs::write(root.join("AGENTS.md"), "Root rules")?;
    std::fs::write(module.join("AGENTS.md"), "Module rules")?;
    let config = root.join("config.toml");
    let original = std::fs::read_to_string(&config)?;
    for (name, text) in [
        ("code", "Code"),
        ("talk", "Talk"),
        ("extra", "Extra"),
        ("model", "Model"),
    ] {
        std::fs::write(root.join(format!("{name}.md")), text)?;
    }
    for headless in [false, true] {
        let settings = original.replace(
            "system = \"system.md\"",
            r#"files = ["extra.md"]
[prompts.sections]
coding = "code.md"
interaction = "talk.md"
[model_profiles."alternate/primary"]
instructions = "model.md""#,
        );
        std::fs::write(&config, settings)?;
        let mut command = profile_fixture_command(root);
        command.current_dir(&module);
        if headless {
            command.arg("run");
        }
        command
            .arg("--config")
            .arg(&config)
            .args(["--agent", "Reviewer"]);
        if headless {
            command
                .args(["--format", "json"])
                .args(FIXTURE_SESSION_ARGS)
                .arg("Hello");
        }
        let mut child = command.stdin(Stdio::piped()).spawn_fixture()?;
        if !headless {
            child.stdin.take().unwrap().write_all(b"Hello\n/exit\n")?;
        }
        let (_, request) = serve_model_fixture(&listener, &mut child)?;
        let output = wait_without_model_request(&listener, child)?;
        assert!(output.status.success(), "{output:?}");
        let system = configured_system(&request).replace('\\', "/");
        assert_eq!(
            system,
            workspace_prompt(
                if headless { &module } else { root },
                concat!(
                    "Code\n\nTalk\n\nExtra\n\nModel\n\n  Review fixture.\n\n\n",
                    "Project instructions from AGENTS.md:\nRoot rules\n\n",
                    "Project instructions from module/AGENTS.md:\nModule rules",
                )
            )
            .replace('\\', "/")
        );
    }
    Ok(())
}

#[test]
fn headless_run_and_resume_select_only_an_explicit_agent_profile() -> io::Result<()> {
    for format in ["json", "jsonl"] {
        let directory = tempfile::tempdir()?;
        let listener = profile_model_fixture(directory.path())?;
        let headless = |subcommand: &[&str], agent: Option<&str>| {
            let mut command = profile_fixture_command(directory.path());
            command.args(subcommand).args(["--config", "config.toml"]);
            if let Some(agent) = agent {
                command.args(["--agent", agent]);
            }
            command
                .args(["--format", format])
                .args(FIXTURE_SESSION_ARGS)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            command
        };

        let unknown_run = headless(&["run"], Some("reviewer"))
            .arg("Review")
            .spawn_fixture()?;
        assert_unknown_headless_profile(wait_without_model_request(&listener, unknown_run)?)?;

        let mut child = headless(&["run"], Some("Reviewer"))
            .arg("Review")
            .spawn_fixture()?;
        let write = fixture_tool_call(
            "write",
            "call_write",
            json!({"path":"unexpected.txt", "text":"This must not be written"}),
        );
        let (headers, request) = serve_model_fixture_response(&listener, &mut child, &write)?;
        let (_, follow_up) = serve_model_fixture(&listener, &mut child)?;
        let output = wait_without_model_request(&listener, child)?;
        assert_completed_headless_output(format, output)?;
        assert_profile_request(directory.path(), &headers, &request);
        assert_read_only_tools(&request)?;
        assert_eq!(
            request["messages"][1],
            json!({"role":"user", "content":"Review"})
        );
        let result = &follow_up["messages"][3];
        assert_eq!(result["role"], "tool");
        assert_eq!(result["tool_call_id"], "call_write");
        let content: Value = serde_json::from_str(result["content"].as_str().unwrap())?;
        assert!(
            content["error"]
                .as_str()
                .unwrap()
                .contains("permission denied")
        );
        assert!(!directory.path().join("unexpected.txt").exists());

        let question =
            fixture_tool_call("question", "call_question", json!({"question":"Continue?"}));
        let mut child = headless(&["run"], None).arg("Inspect").spawn_fixture()?;
        let (headers, request) = serve_model_fixture_response(&listener, &mut child, &question)?;
        let output = wait_without_model_request(&listener, child)?;
        assert!(headers[0].starts_with("POST /default/chat/completions "));
        assert!(
            headers
                .iter()
                .any(|header| header.eq_ignore_ascii_case("authorization: Bearer default-key\r\n"))
        );
        assert_eq!(request["model"], "default-fixture");
        assert_eq!(request["max_completion_tokens"], 64);
        assert_read_only_tools(&request)?;
        assert_eq!(
            (&request["messages"][0]["role"], configured_system(&request)),
            (
                &json!("system"),
                workspace_prompt(directory.path(), "Configured system")
            )
        );
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert_eq!(
            headless_records(&output)?.last().unwrap()["status"],
            "needs_input"
        );

        let answered = profile_fixture_command(directory.path())
            .args(["session", "answer"])
            .args(FIXTURE_SESSION_ARGS)
            .args(["--question", "1", "--", "Continue"])
            .output()?;
        assert!(answered.status.success(), "{answered:?}");

        let unknown_resume = headless(&["run", "resume"], Some("reviewer")).spawn_fixture()?;
        assert_unknown_headless_profile(wait_without_model_request(&listener, unknown_resume)?)?;

        let mut child = headless(&["run", "resume"], Some("Reviewer")).spawn_fixture()?;
        let (headers, request) = serve_model_fixture(&listener, &mut child)?;
        let output = wait_without_model_request(&listener, child)?;
        assert_completed_headless_output(format, output)?;
        assert_profile_request(directory.path(), &headers, &request);
        assert_read_only_tools(&request)?;
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 8);
        assert_eq!(messages[5], json!({"role":"user", "content":"Inspect"}));
        let answer = &messages[7];
        assert_eq!(answer["role"], "tool");
        assert_eq!(answer["tool_call_id"], "call_question");
        assert_eq!(
            serde_json::from_str::<Value>(answer["content"].as_str().unwrap())?,
            json!({"status":"answered", "text":"Continue"})
        );
    }
    Ok(())
}

fn headless_records(output: &Output) -> io::Result<Vec<Value>> {
    BufReader::new(output.stdout.as_slice())
        .lines()
        .map(|line| Ok(serde_json::from_str(&line?)?))
        .collect()
}

fn assert_unknown_headless_profile(output: Output) -> io::Result<()> {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown agent profile \"reviewer\""));
    assert_eq!(
        headless_records(&output)?,
        [json!({
            "type":"result", "session_id":"named", "artifacts":[], "status":"failed", "error":"setup"
        })]
    );
    Ok(())
}

fn assert_completed_headless_output(format: &str, output: Output) -> io::Result<()> {
    assert!(output.status.success(), "{output:?}");
    let records = headless_records(&output)?;
    assert_eq!(
        records.last(),
        Some(&json!({
            "type":"result", "session_id":"named", "artifacts":[], "status":"completed",
            "result":"Fixture response", "finish_reason":"stop"
        }))
    );
    if format == "json" {
        assert_eq!(records.len(), 1);
    } else {
        assert!(records.contains(&json!({"type":"text_delta", "text":"Fixture response"})));
    }
    Ok(())
}

fn assert_profile_request(root: &Path, headers: &[String], request: &Value) {
    assert!(headers[0].starts_with("POST /profile/chat/completions "));
    assert!(
        headers
            .iter()
            .any(|header| header.eq_ignore_ascii_case("authorization: Bearer profile-key\r\n"))
    );
    assert_eq!(request["model"], "profile-fixture");
    assert_eq!(request["max_completion_tokens"], 256);
    assert_eq!(
        (&request["messages"][0]["role"], configured_system(request)),
        (
            &json!("system"),
            workspace_prompt(root, "Configured system\n\n  Review fixture.\n")
        )
    );
}

fn assert_read_only_tools(request: &Value) -> io::Result<()> {
    let tools = request["tools"]
        .as_array()
        .ok_or_else(|| io::Error::other("missing model tools"))?;
    assert!(
        tools
            .iter()
            .all(|tool| !matches!(tool["function"]["name"].as_str(), Some("write" | "edit")))
    );
    let read = tools
        .iter()
        .find(|tool| tool["function"]["name"] == "read")
        .ok_or_else(|| io::Error::other("missing read tool"))?;
    assert!(
        read["function"]["parameters"]["properties"]
            .get("for_edit")
            .is_none()
    );
    Ok(())
}

// The pause and recovery replays must exercise the same safe boundary.
const STALL_REPEATS: usize = 8;

fn result(request: &Value, id: &str) -> io::Result<Value> {
    let content = tool_content(request, id)?;
    serde_json::from_str(content).or_else(|_| worker_status(content))
}

/// A worker's status is shown to the model as text; read its fields back.
fn worker_status(content: &str) -> io::Result<Value> {
    let (heading, mut rest) = content.split_once('\n').unwrap_or((content, ""));
    let id = heading
        .strip_prefix("agent_wait ")
        .or_else(|| heading.strip_prefix("agent_status "))
        .ok_or_else(|| io::Error::other(format!("not a worker status: {content}")))?;
    let mut status = json!({"id": serde_json::from_str::<Value>(id)?});
    while let Some((line, tail)) = rest.split_once('\n') {
        if let Some((key, _)) = line
            .split_once(" (")
            .filter(|_| line.ends_with(" UTF-8 bytes):"))
        {
            status[key] = json!(tail.trim_end_matches('\n'));
            break;
        }
        let (key, value) = line
            .split_once(": ")
            .ok_or_else(|| io::Error::other(format!("unexpected line: {line}")))?;
        status[key] = serde_json::from_str(value).unwrap_or_else(|_| json!(value));
        rest = tail;
    }
    Ok(status)
}

fn tool_content<'a>(request: &'a Value, id: &str) -> io::Result<&'a str> {
    let message = request["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|message| message["tool_call_id"] == id)
        .ok_or_else(|| io::Error::other(format!("missing result for {id}")))?;
    message["content"]
        .as_str()
        .map(without_status)
        .ok_or_else(|| io::Error::other("missing tool content"))
}

/// The message without the request status the session adds to the last one.
fn without_status(content: &str) -> &str {
    content
        .split_once("\n\n[Agentor status")
        .map_or(content, |(content, _)| content)
}

fn fixture_tool_call(name: &str, id: &str, arguments: Value) -> String {
    let chunk = json!({"choices":[{"index":0, "delta":{"tool_calls":[{
        "index":0, "id":id, "type":"function",
        "function":{"name":name, "arguments":arguments.to_string()}
    }]}, "finish_reason":"tool_calls"}]});
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

const FIXTURE_RESPONSE: &str = concat!(
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Fixture response\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);

fn serve_model_fixture(
    listener: &TcpListener,
    child: &mut Child,
) -> io::Result<(Vec<String>, Value)> {
    serve_model_fixture_response(listener, child, FIXTURE_RESPONSE)
}

fn serve_model_fixture_response(
    listener: &TcpListener,
    child: &mut Child,
    response: &str,
) -> io::Result<(Vec<String>, Value)> {
    serve_model_fixture_with(listener, child, |_| Ok(response.to_owned()))
}

fn serve_model_fixture_with(
    listener: &TcpListener,
    child: &mut Child,
    respond: impl FnOnce(&Value) -> io::Result<String>,
) -> io::Result<(Vec<String>, Value)> {
    let Some(stream) = accept_request(listener, child)? else {
        return Err(io::Error::other(format!(
            "CLI exited before requesting the model: {:?}",
            child.output()?
        )));
    };
    respond_to_fixture(stream, respond)
}

fn respond_to_fixture(
    mut stream: std::net::TcpStream,
    respond: impl FnOnce(&Value) -> io::Result<String>,
) -> io::Result<(Vec<String>, Value)> {
    let timeout = Some(Duration::from_secs(5));
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    let mut reader = BufReader::new(&mut stream);
    let mut headers = Vec::new();
    let mut length = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "fixture request headers",
            ));
        }
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = Some(value.trim().parse().map_err(io::Error::other)?);
        }
        headers.push(line);
    }
    let length =
        length.ok_or_else(|| io::Error::other("fixture request missing content length"))?;
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let request = serde_json::from_slice(&body)?;
    let response = respond(&request)?;
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
        response.len()
    )?;
    Ok((headers, request))
}

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
))]
mod native {
    use super::*;
    use agentor_process::{CancellationToken, ExecTermination, Terminal};

    async fn visible(terminal: &Terminal, marker: &str) -> io::Result<()> {
        loop {
            let output = terminal.output().map_err(io::Error::other)?;
            if String::from_utf8_lossy(&output.bytes).contains(marker) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn ready_after(terminal: &Terminal, reply: &str) -> io::Result<()> {
        loop {
            let output = terminal.output().map_err(io::Error::other)?;
            if String::from_utf8_lossy(&output.bytes)
                .rsplit_once(reply)
                .is_some_and(|(_, tail)| tail.contains("Ready"))
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn enter(terminal: &Terminal, text: &str) -> Result<(), agentor_process::TerminalError> {
        terminal.write(text).await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
        terminal.write("\r").await
    }

    async fn accept(listener: &TcpListener) -> io::Result<std::net::TcpStream> {
        loop {
            match listener.accept() {
                Ok((stream, _)) => return Ok(stream),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(20)).await
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn answer(stream: std::net::TcpStream, message: &str) -> io::Result<Value> {
        let response =
            json!({"choices":[{"index":0,"delta":{"content":message},"finish_reason":"stop"}]});
        respond_to_fixture(stream, |_| {
            Ok(format!("data: {response}\n\ndata: [DONE]\n\n"))
        })
        .map(|(_, request)| request)
    }

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    async fn drive(terminal: &Terminal, test: impl Future<Output = TestResult>) -> TestResult {
        let cancel = CancellationToken::new();
        let driver = async {
            let result = tokio::time::timeout(Duration::from_secs(25), test).await;
            if !matches!(result, Ok(Ok(()))) {
                cancel.cancel();
            }
            result?
        };
        let (status, test) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(32), terminal.run(cancel.clone())),
            driver
        );
        if let Err(error) = test {
            let bytes = terminal.output()?.bytes;
            return Err(io::Error::other(format!(
                "{error}: {:?}",
                String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(3000)..])
            ))
            .into());
        }
        assert_eq!(status??, (ExecTermination::Exited, Some(0)));
        Ok(())
    }

    #[tokio::test]
    async fn worker_question_and_steering_at_pause_verify_then_resume_queue_after_restart()
    -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let listener = session_model_fixture(root)?;
        let home = fixture_home(root)?;
        let config = home.join(".config/agentor/config.toml");
        // The loopback server requires no credentials.
        let settings = std::fs::read_to_string(root.join("config.toml"))?.replace(
            "api_key_env = \"AGENTOR_HEADLESS_FIXTURE_KEY\"",
            "auth = 'none'",
        );
        std::fs::write(
            &config,
            format!(
                "{settings}\ncontext_window=128000\n[providers.fixture.models.small]\nid='fixture-small'\ncontext_window=32000\nmax_output_tokens=2000\n"
            ),
        )?;
        std::fs::write(root.join("result.txt"), "unchanged evidence\n")?;
        std::fs::write(root.join("final.txt"), "confirmed copper\n")?;
        worker_question(root, &home, &listener)?;
        let terminal = support::binary::terminal_in(
            root,
            &fixture_environment(root),
            Some(&home),
            &[
                "--config".into(),
                config.to_string_lossy().into_owned(),
                "--mode".into(),
                "bypass".into(),
            ],
        )
        .await?;
        let steer = "Use final.txt instead";
        let exchange = |stream, name: &'static str, id: String, arguments| async move {
            let reply = fixture_tool_call(name, &id, arguments);
            tokio::task::spawn_blocking(move || {
                respond_to_fixture(stream, |_| Ok(reply)).map(|(_, request)| request)
            })
            .await?
        };
        drive(&terminal, async {
            visible(&terminal, "Ready").await?;
            enter(&terminal, "Inspect result.txt and verify the result").await?;
            exchange(
                accept(&listener).await?,
                "session_goal",
                "goal-start".into(),
                json!({"action":"start","outcome":"Verify the result"}),
            )
            .await?;
            let mut goal = Value::Null;
            for index in 0..=STALL_REPEATS {
                let stream = accept(&listener).await?;
                if index == STALL_REPEATS {
                    // Hold back the last repeated result until the live CLI has queued the correction.
                    enter(&terminal, steer).await?;
                    visible(&terminal, "Pending #").await?;
                }
                let request = exchange(
                    stream,
                    "read",
                    format!("read-{index}"),
                    json!({"path":"result.txt"}),
                )
                .await?;
                if index == 0 {
                    goal = result(&request, "goal-start")?["goal"].clone();
                } else {
                    assert_eq!(
                        tool_content(&request, &format!("read-{}", index - 1))?,
                        "read \"result.txt\"\n1 | unchanged evidence\n"
                    );
                }
            }
            let stream = accept(&listener).await?;
            enter(&terminal, "/next Summarize the review").await?;
            visible(&terminal, "Next #").await?;
            enter(&terminal, "/queue pause").await?;
            visible(&terminal, "Paused · /queue resume").await?;
            let request =
                exchange(stream, "read", "final".into(), json!({"path":"final.txt"})).await?;
            let users: Vec<_> = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["role"] == "user")
                .filter_map(|m| m["content"].as_str().map(super::without_status))
                .collect();
            assert_eq!(users.last(), Some(&steer));
            assert_eq!(
                users
                    .iter()
                    .filter(|text| **text == steer)
                    .count(),
                1
            );
            let script = if cfg!(windows) {
                "if ((Get-Content final.txt) -cne 'confirmed copper') { exit 1 }"
            } else {
                "grep -Fx 'confirmed copper' final.txt"
            };
            let request = exchange(accept(&listener).await?, "shell", "check".into(),
                json!({"script":script})).await?;
            assert_eq!(
                tool_content(&request, "final")?,
                "read \"final.txt\"\n1 | confirmed copper\n"
            );
            let request = exchange(
                accept(&listener).await?,
                "session_goal",
                "verify".into(),
                json!({
                    "action":"verify", "id":goal["id"], "revision":goal["revision"], "passed":true,
                    "evidence":"final.txt contains confirmed copper", "coverage":["confirmed copper"]
                }),
            ).await?;
            let check = tool_content(&request, "check")?;
            assert!(check.lines().any(|line| line.starts_with("exit 0 (")), "{check}");
            let request = exchange(
                accept(&listener).await?,
                "session_goal",
                "complete".into(),
                json!({"action":"complete","id":goal["id"],"revision":goal["revision"]}),
            )
            .await?;
            let verification = result(&request, "verify")?;
            assert!(verification["goal"]["verification"]["check_ids"].is_null(), "{verification}");
            assert_eq!(
                verification["goal"]["verification"]["passed"], true,
                "{verification}"
            );
            let stream = accept(&listener).await?;
            let request =
                tokio::task::spawn_blocking(move || answer(stream, "Copper verified")).await??;
            assert!(result(&request, "complete")?.get("error").is_none());
            ready_after(&terminal, "Copper verified").await?;
            enter(&terminal, "/exit").await?;
            Ok(())
        })
        .await?;

        let mut command = session_fixture_command(root);
        set_fixture_home(&mut command, &home);
        let mut child = command.stdin(Stdio::piped()).spawn_fixture()?;
        writeln!(
            child.stdin.take().unwrap(),
            "/goal\n/queue list\n/compact-generate 2\n/exit"
        )?;
        let summary = "Verified copper using final.txt after correction.";
        let request = answer(
            accept_request(&listener, &mut child)?.expect("compaction"),
            summary,
        )?;
        assert!(request["tools"].as_array().is_none_or(Vec::is_empty));
        assert!(request["messages"].to_string().contains(steer));
        assert!(request["messages"].to_string().contains("Which module?"));
        let output = wait_without_model_request(&listener, child)?;
        let text = String::from_utf8_lossy(&output.stdout);
        for marker in [
            "Completed",
            "Queue: 1 · paused",
            "Next · Summarize the review",
            "Summary applied",
        ] {
            assert!(text.contains(marker), "missing {marker}: {output:?}");
        }
        let mut child = command.stdin(Stdio::piped()).spawn_fixture()?;
        writeln!(
            child.stdin.take().unwrap(),
            "/model fixture/small\n/queue resume\n/queue list\n/exit"
        )?;
        let (_, request) = serve_model_fixture(&listener, &mut child)?;
        assert_eq!(request["model"], "fixture-small");
        assert!(request["messages"].to_string().contains(summary));
        assert_eq!(
            request["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap()
                .split("\n\n[Agentor status at this point,")
                .next(),
            Some("Summarize the review")
        );
        let output = wait_without_model_request(&listener, child)?;
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("Queue: 0"),
            "{output:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn native_console_switches_live_dialogues() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let listener = session_model_fixture(root)?;
        let config = root.join("config.toml");
        std::fs::write(
            &config,
            std::fs::read_to_string(&config)?.replace(
                "api_key_env = \"AGENTOR_HEADLESS_FIXTURE_KEY\"",
                "api_key = 'pty-fixture'",
            ),
        )?;
        let home = fixture_home(root)?;
        let terminal = support::binary::terminal_in(
            root,
            &fixture_environment(root),
            Some(&home),
            &["--config".into(), "config.toml".into()],
        )
        .await?;
        drive(&terminal, async {
            visible(&terminal, "Ready").await?;
            if cfg!(unix) {
                // The editor owns the keyboard before the client invites input.
                let output = String::from_utf8_lossy(&terminal.output()?.bytes).into_owned();
                let editor = output
                    .find("\u{1b}[?2004h")
                    .ok_or("the editor is not open")?;
                assert!(editor < output.find("Ready").ok_or("no status")?);
            }
            enter(&terminal, "First dialogue prompt").await?;
            let first = accept(&listener).await?;
            enter(&terminal, "/new Second").await?;
            visible(&terminal, "Created session #2 · Second").await?;
            enter(&terminal, "Second dialogue prompt").await?;
            let second = accept(&listener).await?;
            enter(&terminal, "/resume 1").await?;
            visible(&terminal, "Resumed #1 · Default").await?;
            let second =
                tokio::task::spawn_blocking(move || answer(second, "Second dialogue result"))
                    .await??;
            let first = tokio::task::spawn_blocking(move || answer(first, "First dialogue result"))
                .await??;
            for (request, prompt) in [
                (first, "First dialogue prompt"),
                (second, "Second dialogue prompt"),
            ] {
                let messages = request["messages"]
                    .as_array()
                    .ok_or_else(|| io::Error::other("missing messages"))?;
                if messages.len() != 2 || messages[1]["content"] != prompt {
                    return Err(io::Error::other(format!(
                        "unexpected dialogue messages: {messages:?}"
                    ))
                    .into());
                }
            }
            visible(&terminal, "Session #2 · finished").await?;
            ready_after(&terminal, "First dialogue result").await?;
            enter(&terminal, "First dialogue follow-up").await?;
            let follow_up = accept(&listener).await?;
            let follow_up =
                tokio::task::spawn_blocking(move || answer(follow_up, "Follow-up result"))
                    .await??;
            if follow_up["messages"][1]["content"] != "First dialogue prompt"
                || follow_up["messages"][2]["content"] != "First dialogue result"
                || follow_up["messages"][3]["content"] != "First dialogue follow-up"
            {
                return Err(io::Error::other(
                    "switch back did not restore the first dialogue history",
                )
                .into());
            }
            ready_after(&terminal, "Follow-up result").await?;
            enter(&terminal, "/resume 2").await?;
            visible(&terminal, "Second dialogue result").await?;
            enter(&terminal, "/exit").await?;
            Ok(())
        })
        .await
    }
}

#[test]
fn diagnostics_record_every_run_until_cleared_without_project_logs() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let nested = root.join("src");
    std::fs::create_dir(&nested)?;
    std::fs::create_dir(root.join(".git"))?;
    let _listener = session_model_fixture(root)?;
    let home = fixture_home(root)?;
    let run = |args: &[&str]| diagnostic_command(&nested, &home, args);
    let local = root.join(".agentor/local");
    run(&[])?;
    assert!(home.join(".local/state/agentor/diagnostics").is_dir());
    assert!(
        !home.join(".agentor").exists(),
        "unexpected workspace marker"
    );
    let report = diagnostic_report(&nested, &home, false)?.to_string();
    assert!(report.contains("run_started") && report.contains("run_finished"));
    run(&["diagnostics", "clear"])?;
    let empty = diagnostic_report(&nested, &home, false)?;
    assert_eq!(empty["events"], json!([]));
    assert!(!local.join("logs").exists());
    assert!(!local.join("diagnostics").exists());
    assert!(!nested.join(".agentor").exists());
    assert!(!home.join(".config/agentor").join("logs").exists());
    Ok(())
}

/// Diagnostics that cannot record leave the client working.
#[test]
fn a_turn_does_not_need_diagnostics() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let listener = session_model_fixture(root)?;
    let occupied = root.join("not-a-directory");
    std::fs::write(&occupied, b"")?;
    let mut child = headless_session_command(root, "Answer without a report")
        .env("AGENTOR_HEADLESS_FIXTURE_KEY", "fixture")
        .env("AGENTOR_DIAGNOSTICS", &occupied)
        .spawn_fixture()?;
    serve_model_fixture(&listener, &mut child)?;
    let output = wait_without_model_request(&listener, child)?;
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("Could not start diagnostics"));
    assert!(String::from_utf8_lossy(&output.stdout).contains("Fixture response"));
    Ok(())
}

fn diagnostic_command(root: &Path, home: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
    let mut command = session_fixture_command(root);
    set_fixture_home(&mut command, home);
    let output = command.args(args).stdin(Stdio::null()).output()?;
    assert!(output.status.success(), "{output:?}");
    Ok(output.stdout)
}

fn diagnostic_report(root: &Path, home: &Path, include_content: bool) -> io::Result<Value> {
    let mut args = vec!["diagnostics", "show"];
    if include_content {
        args.push("--include-content");
    }
    Ok(serde_json::from_slice(&diagnostic_command(
        root, home, &args,
    )?)?)
}

fn diagnostic_edit_failure(root: &Path, home: &Path, listener: &TcpListener) -> io::Result<()> {
    let file_name = "diagnostic-edit.txt";
    let original = "unchanged private file text\nline two\n";
    std::fs::write(root.join(file_name), original)?;
    let mut command = session_fixture_command(root);
    set_fixture_home(&mut command, home);
    let mut child = command
        .args(["--mode", "read-write"])
        .stdin(Stdio::piped())
        .spawn_fixture()?;
    child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing fixture stdin"))?
        .write_all(b"private fixture prompt\n/exit\n")?;
    let read = fixture_tool_call("read", "fixture-read", json!({"path":file_name}));
    serve_model_fixture_response(listener, &mut child, &read)?;
    serve_model_fixture_with(listener, &mut child, |request| {
        assert!(tool_content(request, "fixture-read")?.contains("unchanged private file text"));
        Ok(fixture_tool_call(
            "edit",
            "fixture-edit",
            json!({
                "path": file_name,
                "changes": [
                    {"old": "unchanged private file text", "new": "private proposed replacement"},
                    {"old": "line two", "new": "other wording"},
                    {"old": "private missing fragment", "new": "unused"}
                ]
            }),
        ))
    })?;
    let (_, request) = serve_model_fixture(listener, &mut child)?;
    let output = wait_without_model_request(listener, child)?;
    assert!(output.status.success(), "{output:?}");
    assert!(tool_content(&request, "fixture-edit")?.contains("replacement 2 was not found"));
    assert_eq!(std::fs::read_to_string(root.join(file_name))?, original);
    Ok(())
}

/// The report holds every session record and the trace of the requests around
/// them; content appears only when asked for.
#[test]
fn diagnostics_mirror_the_session_and_show_content_only_on_request() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let listener = session_model_fixture(root)?;
    let home = fixture_home(root)?;
    diagnostic_edit_failure(root, &home, &listener)?;
    let report = diagnostic_report(root, &home, false)?.to_string();
    for event in [
        "context_prepared",
        "model_stream_completed",
        "edit_replacement_rejected",
    ] {
        assert!(report.contains(event), "missing {event}");
    }
    let full = diagnostic_report(root, &home, true)?;
    let local = full.to_string();
    for payload in [
        "diagnostic-edit.txt",
        "private fixture prompt",
        "unchanged private file text",
        "private proposed replacement",
        "private missing fragment",
        "Fixture response",
    ] {
        assert!(!report.contains(payload), "report exposed {payload}");
        assert!(local.contains(payload), "not captured: {payload}");
    }
    assert!(!report.contains("auto-fixture-key"));
    assert!(!local.contains("auto-fixture-key"));

    let mut mirrored = std::collections::BTreeMap::<String, Vec<(u64, String, Value)>>::new();
    for event in full["events"].as_array().unwrap() {
        if event["name"] == "session_record" {
            let fields = &event["fields"];
            mirrored
                .entry(fields["conversation"].as_str().unwrap().into())
                .or_default()
                .push((
                    fields["seq"].as_u64().unwrap(),
                    fields["kind"].as_str().unwrap().into(),
                    serde_json::from_str(event["content"].as_str().unwrap())?,
                ));
        }
    }
    assert!(!mirrored.is_empty());
    let store = agentor_storage::EnvironmentRoot::at(fixture_environment(root))
        .open()
        .map_err(io::Error::other)?;
    for (conversation, records) in mirrored {
        let id = agentor_storage::ConversationId::new(conversation).map_err(io::Error::other)?;
        let saved = store
            .timeline(&id, agentor_storage::Seq(0))
            .map_err(io::Error::other)?
            .records
            .into_iter()
            .map(|record| {
                (
                    record.seq.0,
                    record.kind.as_str().to_owned(),
                    record.payload,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(records, saved);
    }
    Ok(())
}

#[test]
fn checks_a_workflow_snapshot_without_model_configuration() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("state file.json");
    let mut snapshot = serde_json::json!({
        "format": "agentor-workflow-run", "version": 1,
        "spec": {"workflow": {"name": "local"}, "steps": [
            {"id": "first", "agent": "reader", "prompt": "private prompt"},
            {"id": "other", "agent": "reader", "prompt": "private prompt"}
        ]},
        "transitions": [{"start": {"step": "first"}}]
    });
    let check = |action, id| {
        support::binary::agentor()
            .current_dir(directory.path())
            .args(["workflow", action, "state file.json"])
            .args(id)
            .output()
            .unwrap()
    };
    std::fs::write(&path, snapshot.to_string()).unwrap();
    let output = check("snapshot-check", None);
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Steps: 2\nAccepted transitions: 1\nFinished: false\n"
    );
    let output = check("snapshot-ready", None);
    assert!(output.status.success());
    assert_eq!(output.stdout, b"Ready steps: [\"other\"]\n");
    let output = check("snapshot-step", Some("first"));
    assert!(output.status.success());
    assert_eq!(output.stdout, b"Step: \"first\"\nStatus: Running\n");
    let output = check("snapshot-step", Some("First"));
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(diagnostic.contains("unknown step in workflow run snapshot"));
    assert!(!diagnostic.contains("First"));
    snapshot["transitions"][0]["start"]["step"] = "unknown-private-id".into();
    std::fs::write(&path, snapshot.to_string()).unwrap();
    for (action, id) in [
        ("snapshot-check", None),
        ("snapshot-ready", None),
        ("snapshot-step", Some("first")),
    ] {
        let output = check(action, id);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let diagnostic = String::from_utf8(output.stderr).unwrap();
        assert!(diagnostic.contains("index 0"));
        assert!(!diagnostic.contains("private"));
    }
}

#[test]
fn validates_mcp_declarations_without_launching_or_printing_launch_values() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("mcp.toml");
    let check = || {
        support::binary::agentor()
            .args(["mcp", "check"])
            .arg(&path)
            .output()
            .unwrap()
    };
    std::fs::write(&path, "[servers.local]\ntransport = 'stdio'\ncommand = 'nonexistent-fixture-command'\nargs = ['private argument']\nenv = { EXAMPLE = 'private value' }\n").unwrap();
    let output = check();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "MCP stdio servers: 1\n[\"local\"]\n"
    );
    std::fs::write(&path, "[servers.local]\ntransport = 'stdio'\ncommand = 'private command'\ninvalid = 'private field'\n").unwrap();
    let output = check();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(diagnostic.contains("invalid MCP TOML"));
    assert!(!diagnostic.contains("private"));
}

#[test]
fn checks_hooks_without_printing_definition_values() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("hooks.toml");
    let check = || {
        support::binary::agentor()
            .args(["hooks", "check"])
            .arg(&path)
            .output()
            .unwrap()
    };
    std::fs::write(
        &path,
        r#"
[[hooks]]
id = "private-id"
event = "before-write"
under = "generated"
deny = "private reason"
[[hooks]]
id = "finished"
event = "task-finished"
"#,
    )
    .unwrap();
    let output = check();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Hooks: 2\nbefore-write: 1 (deny: 1)\nafter-write: 0\ntask-finished: 1\n"
    );
    let preview = |event, paths: &[&str]| {
        support::binary::agentor()
            .args(["hooks", "preview"])
            .arg(&path)
            .arg(event)
            .args(paths)
            .output()
            .unwrap()
    };
    let output = preview("before-write", &["generated/file with spaces.txt"]);
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Observers: 0\nDenials: 1\n  \"private-id\"\n"
    );
    let output = preview("task-finished", &[]);
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Observers: 1\n  \"finished\"\nDenials: 0\n"
    );
    for (event, paths) in [
        ("before-write", &[][..]),
        ("before-write", &["../file"][..]),
        ("task-finished", &["file"][..]),
    ] {
        let output = preview(event, paths);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
    std::fs::write(
        &path,
        "[[hooks]]\nid = 'private-id'\nevent = 'task-finished'\ncommand = 'private command'\n",
    )
    .unwrap();
    let output = check();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(diagnostic.contains("invalid hooks TOML"));
    assert!(!diagnostic.contains("private"));
}

const SNAPSHOT_NOTES: [(&str, &str); 3] = [
    ("base", "private old"),
    ("proposed", "private new"),
    ("current", "private old"),
];

fn snapshot_notes_fixture() -> io::Result<tempfile::TempDir> {
    let directory = tempfile::tempdir()?;
    for (tree, text) in SNAPSHOT_NOTES {
        let root = directory.path().join(tree);
        std::fs::create_dir(&root)?;
        std::fs::write(root.join("notes file.txt"), text)?;
    }
    Ok(directory)
}

#[test]
fn previews_snapshot_changes_without_publishing_them() {
    let directory = snapshot_notes_fixture().unwrap();
    let preview = || {
        support::binary::agentor()
            .current_dir(directory.path())
            .args([
                "snapshot",
                "preview",
                "base",
                "proposed",
                "current",
                "notes file.txt",
            ])
            .output()
            .unwrap()
    };
    let output = preview();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary = String::from_utf8(output.stdout).unwrap();
    assert!(summary.contains("Modify \"notes file.txt\""));
    assert!(!summary.contains("private"));
    let current = directory.path().join("current/notes file.txt");
    assert_eq!(std::fs::read_to_string(&current).unwrap(), "private old");
    std::fs::write(&current, "independent current state").unwrap();
    let output = preview();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("conflicts"));
}

#[test]
fn snapshot_startup_check_rejects_checkout_drift_on_an_unchanged_path() -> io::Result<()> {
    let directory = snapshot_notes_fixture()?;
    for (tree, _) in SNAPSHOT_NOTES {
        std::fs::write(directory.path().join(tree).join("same.txt"), b"same")?;
    }
    let check = |action| {
        support::binary::agentor()
            .current_dir(directory.path())
            .args([
                "snapshot",
                action,
                "base",
                "proposed",
                "current",
                "notes file.txt",
                "same.txt",
            ])
            .output()
    };
    let valid = check("startup-check")?;
    assert!(valid.status.success(), "{valid:?}");
    assert_eq!(valid.stdout, b"Transferable changes: 1\n");

    let checkout = directory.path().join("current/same.txt");
    std::fs::write(&checkout, b"checkout drift")?;
    assert!(check("check")?.status.success());
    let conflict = check("startup-check")?;
    assert!(!conflict.status.success());
    assert!(conflict.stdout.is_empty());
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("same.txt"));
    assert_eq!(std::fs::read(checkout)?, b"checkout drift");
    assert_eq!(
        std::fs::read(directory.path().join("current/notes file.txt"))?,
        b"private old"
    );
    Ok(())
}

#[test]
fn snapshot_check_reports_only_the_count_of_publishable_strict_changes() {
    let directory = snapshot_notes_fixture().unwrap();
    let extra_path = "z asset";
    let original = b"private asset";
    for (tree, _) in SNAPSHOT_NOTES {
        std::fs::write(directory.path().join(tree).join(extra_path), original).unwrap();
    }
    let proposed_extra = directory.path().join("proposed").join(extra_path);
    let check = |options: &[&str]| {
        support::binary::agentor()
            .current_dir(directory.path())
            .args(["snapshot", "check"])
            .args(options)
            .args(["base", "proposed", "current", "notes file.txt", extra_path])
            .output()
            .unwrap()
    };
    let assert_unchanged = |proposed: Option<&[u8]>| {
        for (tree, notes) in SNAPSHOT_NOTES {
            let root = directory.path().join(tree);
            assert_eq!(
                std::fs::read(root.join("notes file.txt")).unwrap(),
                notes.as_bytes()
            );
            let expected = if tree == "proposed" {
                proposed
            } else {
                Some(original.as_slice())
            };
            match expected {
                Some(bytes) => assert_eq!(std::fs::read(root.join(extra_path)).unwrap(), bytes),
                None => assert_eq!(
                    std::fs::read(root.join(extra_path)).unwrap_err().kind(),
                    io::ErrorKind::NotFound
                ),
            }
            assert_eq!(
                std::fs::read_dir(root).unwrap().count(),
                1 + usize::from(expected.is_some())
            );
        }
    };

    let output = check(&[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary = String::from_utf8(output.stdout).unwrap();
    assert_eq!(summary.lines().count(), 1, "{summary:?}");
    let numbers: Vec<_> = summary
        .split(|character: char| !character.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .collect();
    assert_eq!(numbers, ["1"], "{summary:?}");
    for detail in ["notes file.txt", extra_path, "private"] {
        assert!(!summary.contains(detail), "{summary:?}");
    }
    assert_unchanged(Some(original));

    let output = check(&["--auto-merge"]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_unchanged(Some(original));

    std::fs::remove_file(&proposed_extra).unwrap();
    let output = check(&[]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(diagnostic.contains(extra_path), "{diagnostic}");
    assert!(diagnostic.contains("delete"), "{diagnostic}");
    assert_unchanged(None);

    let binary = b"\0\xff";
    std::fs::write(proposed_extra, binary).unwrap();
    let output = check(&[]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(diagnostic.contains(extra_path), "{diagnostic}");
    assert!(diagnostic.contains("UTF-8"), "{diagnostic}");
    assert_unchanged(Some(binary));
}

#[test]
fn applies_snapshot_only_with_confirmation_and_can_be_repeated() {
    let directory = tempfile::tempdir().unwrap();
    for (tree, contents) in [
        ("base", b"old\r\n"),
        ("proposed", b"new\r\n"),
        ("current", b"old\r\n"),
    ] {
        let root = directory.path().join(tree);
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("notes file.txt"), contents).unwrap();
    }
    let apply = |confirmed| {
        let mut command = support::binary::agentor();
        command
            .current_dir(directory.path())
            .args(["snapshot", "apply"]);
        if confirmed {
            command.arg("--confirm");
        }
        command
            .args(["base", "proposed", "current", "notes file.txt"])
            .output()
            .unwrap()
    };
    let target = directory.path().join("current/notes file.txt");
    let output = apply(false);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("snapshot apply --confirm"));
    assert_eq!(std::fs::read(&target).unwrap(), b"old\r\n");
    let output = apply(true);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Applied \"notes file.txt\""));
    assert_eq!(std::fs::read(&target).unwrap(), b"new\r\n");
    let output = apply(true);
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("no pending changes"));
}

#[test]
fn snapshot_apply_rejects_a_pending_deletion_before_writing() {
    let directory = tempfile::tempdir().unwrap();
    let trees = [
        ("base", "old notes", Some("obsolete notes")),
        ("proposed", "new notes", None),
        ("current", "old notes", Some("obsolete notes")),
    ];
    for (tree, notes, obsolete) in trees {
        let root = directory.path().join(tree);
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.txt"), notes).unwrap();
        if let Some(obsolete) = obsolete {
            std::fs::write(root.join("z.txt"), obsolete).unwrap();
        }
    }
    let run = |operation: &[&str]| {
        support::binary::agentor()
            .current_dir(directory.path())
            .arg("snapshot")
            .args(operation)
            .args(["base", "proposed", "current", "a.txt", "z.txt"])
            .output()
            .unwrap()
    };
    let preview = run(&["preview"]);
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    let summary = String::from_utf8(preview.stdout).unwrap();
    assert!(summary.contains("Modify \"a.txt\""));
    assert!(summary.contains("Delete \"z.txt\""));

    let apply = run(&["apply", "--confirm"]);
    assert!(!apply.status.success());
    assert!(apply.stdout.is_empty());
    let diagnostic = String::from_utf8(apply.stderr).unwrap();
    assert!(diagnostic.contains("z.txt"), "{diagnostic}");
    assert!(
        diagnostic.contains("snapshot publication only supports Modify transitions"),
        "{diagnostic}"
    );

    for (tree, notes, obsolete) in trees {
        let root = directory.path().join(tree);
        assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), notes.as_bytes());
        if let Some(obsolete) = obsolete {
            assert_eq!(
                std::fs::read(root.join("z.txt")).unwrap(),
                obsolete.as_bytes()
            );
        }
        assert_eq!(
            std::fs::read_dir(root).unwrap().count(),
            1 + usize::from(obsolete.is_some())
        );
    }
}

#[test]
fn snapshot_apply_auto_merge_records_one_change_set_for_the_destination() {
    use agentor_storage::{FileHistoryStore, FileVersionStore, HistoryPath, HistoryWorkspaceId};

    let directory = tempfile::tempdir().unwrap();
    let current = "old\r\nanchor\r\nuser edit";
    let merged = "new\r\nanchor\r\nuser edit";
    for (tree, contents) in [
        ("base", "old\r\nanchor\r\noriginal"),
        ("proposed", "new\r\nanchor\r\noriginal"),
        ("current", current),
    ] {
        let root = directory.path().join(tree);
        std::fs::create_dir(&root).unwrap();
        for path in ["a", "b"] {
            std::fs::write(root.join(path), contents).unwrap();
        }
    }
    let check = support::binary::agentor()
        .current_dir(directory.path())
        .args(["snapshot", "check", "base", "proposed", "current", "a", "b"])
        .output()
        .unwrap();
    assert!(!check.status.success());
    assert!(check.stdout.is_empty());
    let diagnostic = String::from_utf8(check.stderr).unwrap();
    assert!(diagnostic.contains("conflicts"), "{diagnostic}");
    for path in ["current/a", "current/b"] {
        assert_eq!(
            std::fs::read_to_string(directory.path().join(path)).unwrap(),
            current
        );
    }

    let apply = || {
        support::binary::agentor()
            .current_dir(directory.path())
            .args([
                "snapshot",
                "apply",
                "--confirm",
                "--auto-merge",
                "--history-db",
                "history.db",
                "--versions-db",
                "versions.db",
                "--workspace-id",
                "destination",
                "base",
                "proposed",
                "current",
                "a",
                "b",
            ])
            .output()
            .unwrap()
    };
    let output = apply();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = String::from_utf8(output.stdout).unwrap();
    let store = FileHistoryStore::open(directory.path().join("history.db")).unwrap();
    let workspace = HistoryWorkspaceId::new("destination").unwrap();
    let path = HistoryPath::new("a").unwrap();
    let entries = store.history(&workspace, &path).unwrap();
    let [entry] = entries.as_slice() else {
        panic!("expected one change")
    };
    let versions = FileVersionStore::open(directory.path().join("versions.db")).unwrap();
    for (revision, contents) in [
        (entry.change.before(), current),
        (entry.change.after(), merged),
    ] {
        assert_eq!(
            versions
                .load(&revision.unwrap().version)
                .unwrap()
                .as_deref(),
            Some(contents.as_bytes())
        );
    }
    assert_eq!(
        std::fs::read_to_string(directory.path().join("current/a")).unwrap(),
        merged
    );
    assert!(output.contains(entry.change_set_id.as_str()));
    assert_eq!(
        store
            .change_set(&workspace, &entry.change_set_id)
            .unwrap()
            .len(),
        2
    );
    assert!(apply().status.success());
    assert_eq!(store.history(&workspace, &path).unwrap().len(), 1);
}

#[test]
fn native_terminal_and_git_commands_are_not_agentor_commands() {
    for args in [
        &["exec", "--help"][..],
        &["shell", "--help"],
        &["git", "status", "--trust-workspace"],
        &["git", "worktrees", "--trust-workspace"],
        &["git", "worktree-add", "--help"],
        &["session", "resume", "--help"],
    ] {
        let output = support::binary::agentor().args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn checks_a_workflow_without_model_configuration() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("workflow.toml"),
        r#"
[workflow]
name = "local"
[[steps]]
id = "inspect"
agent = "reader"
prompt = "private text"
"#,
    )
    .unwrap();
    let output = support::binary::agentor()
        .current_dir(directory.path())
        .args(["workflow", "check", "workflow.toml"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let summary = String::from_utf8(output.stdout).unwrap();
    assert!(summary.contains("Initially ready: [\"inspect\"]"));
    assert!(!summary.contains("private text"));
    let step = support::binary::agentor()
        .current_dir(directory.path())
        .args(["workflow", "step", "workflow.toml", "inspect"])
        .output()
        .unwrap();
    assert!(step.status.success());
    assert_eq!(
        String::from_utf8(step.stdout).unwrap(),
        "Step: \"inspect\"\nDirect dependencies: []\n"
    );
}

#[test]
fn help_keeps_command_details_in_their_own_topics() -> io::Result<()> {
    let output = support::binary::agentor().arg("--help").output()?;
    assert!(output.status.success(), "{output:?}");
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("agentor sessions"));
    assert!(!help.contains("--help-all"));
    assert!(!help.contains("--history-db"));
    assert!(!help.contains("git,"));
    assert!(!help.contains("exec, shell"));

    let output = support::binary::agentor().arg("--help-all").output()?;
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());

    let output = support::binary::agentor()
        .args(["new", "--help"])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("Advanced options:"));
    assert!(help.contains("--history-db"));
    assert!(help.contains("--write-hooks"));
    let output = support::binary::agentor()
        .args(["session", "answer", "--help"])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("An empty argument skips the question"));
    assert!(!help.contains("agentor session resume"));
    let output = support::binary::agentor()
        .args([
            "run",
            "--config",
            "missing.toml",
            "--format",
            "json",
            "--help",
        ])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty());
    assert!(String::from_utf8_lossy(&output.stdout).contains("agentor run"));

    let output = support::binary::agentor()
        .args(["resume", "--help"])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("Usage: agentor resume"));
    assert!(help.contains("--last"));
    assert!(!help.contains("--session-db"));
    Ok(())
}

#[test]
fn usage_errors_do_not_write_stdout() {
    let output = support::binary::agentor()
        .args([
            "run",
            "--config",
            "config.toml",
            "--format",
            "yaml",
            "Inspect",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Usage:"));
}

#[test]
fn missing_config_has_one_structured_result_and_a_stderr_diagnostic() {
    let directory = tempfile::tempdir().unwrap();
    for format in ["json", "jsonl"] {
        let output = support::binary::agentor()
            .current_dir(directory.path())
            .args([
                "run",
                "--config",
                "missing.toml",
                "--format",
                format,
                "Inspect",
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let record: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(record["type"], "result");
        assert_eq!(record["status"], "failed");
        assert_eq!(record["error"], "setup");
        assert_eq!(record["session_id"].as_str().unwrap().len(), 32);
        assert!(!output.stderr.is_empty());
    }
}
