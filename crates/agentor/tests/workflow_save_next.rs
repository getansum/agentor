use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

const SOURCE: &str = "runs/source state.json";
const NEXT: &str = "next state.json";
const SNAPSHOT: &str = r#"{
  "format": "agentor-workflow-run",
  "version": 1,
  "spec": {
    "workflow": {"name": "review"},
    "steps": [
      {"id": "prepare", "agent": "Reviewer", "prompt": "Prepare", "depends_on": []},
      {"id": "review", "agent": "Reviewer", "prompt": "Review", "depends_on": ["prepare"]},
      {"id": "notes", "agent": "Reviewer", "prompt": "Write notes", "depends_on": []}
    ]
  },
  "transitions": [
    {"start": {"step": "prepare"}},
    {"finish": {"step": "prepare", "outcome": {"succeeded": "Prepared document"}}}
  ]
}
"#;
const MODEL_SUCCESS: (&str, &str, &str) = (
    "200 OK",
    "text/event-stream",
    concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Fixture response\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    ),
);
const MODEL_FAILURE: (&str, &str, &str) = (
    "400 Bad Request",
    "application/json",
    r#"{"error":{"message":"Fixture rejected request"}}"#,
);
const TIMEOUT: Duration = Duration::from_secs(5);

#[test]
fn runs_remaining_workflow_steps_and_saves_mixed_outcomes() -> io::Result<()> {
    let workspace = workspace()?;
    let mut source: Value = serde_json::from_str(SNAPSHOT)?;
    source["spec"]["steps"].as_array_mut().unwrap().push(json!({
        "id": "finalize", "agent": "Reviewer", "prompt": "Finalize",
        "depends_on": ["review", "notes"]
    }));
    let source = serde_json::to_string(&source)?;
    fs::write(workspace.path().join(SOURCE), &source)?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    write_config(&workspace, listener.local_addr()?)?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentor"))
        .current_dir(workspace.path())
        .env("NO_PROXY", "127.0.0.1")
        .args([
            "workflow",
            "run-snapshot",
            "--confirm",
            SOURCE,
            "config.toml",
            "--save-next",
            NEXT,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let requests = (|| {
        let first = accept_request(&listener, &mut child)?
            .ok_or_else(|| io::Error::other("first step did not run"))?;
        // Both independent requests must be started before either has a response.
        let second = accept_request(&listener, &mut child)?
            .ok_or_else(|| io::Error::other("second step did not run"))?;
        Ok::<_, io::Error>([
            serve_model(first, MODEL_SUCCESS)?,
            serve_model(second, MODEL_FAILURE)?,
        ])
    })();
    if requests.is_err() {
        let _ = child.kill();
    }
    let output = child.wait_with_output()?;
    let requests = requests?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(output.stdout, b"Succeeded: 2\nFailed: 1\nBlocked: 1\n");
    let mut prompts = requests
        .iter()
        .map(|request| model_prompt(Some(request)))
        .collect::<Vec<_>>();
    prompts.sort_unstable();
    assert_eq!(prompts[0], "Write notes");
    assert_eq!(
        serde_json::from_str::<Value>(prompts[1])?,
        json!({"prompt":"Review","dependency_results":[{"id":"prepare","result":"Prepared document"}]})
    );
    let next: Value = serde_json::from_slice(&fs::read(workspace.path().join(NEXT))?)?;
    let transitions = next["transitions"].as_array().unwrap();
    assert_eq!(transitions.len(), 6);
    assert_eq!(transitions[2]["start"]["step"], "review");
    assert_eq!(transitions[4]["start"]["step"], "notes");
    assert_eq!(fs::read_to_string(workspace.path().join(SOURCE))?, source);
    Ok(())
}

#[test]
fn resumes_from_a_completed_batch_after_process_is_killed() -> io::Result<()> {
    const CHECKPOINT: &str = "next state.json.batch-1.json";
    let workspace = workspace()?;
    let mut source: Value = serde_json::from_str(SNAPSHOT)?;
    source["spec"]["steps"].as_array_mut().unwrap().push(json!({
        "id": "finalize", "agent": "Reviewer", "prompt": "Finalize",
        "depends_on": ["review", "notes"]
    }));
    fs::write(workspace.path().join(SOURCE), serde_json::to_vec(&source)?)?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    write_config(&workspace, listener.local_addr()?)?;
    let start = |input: &str, output: &str| {
        Command::new(env!("CARGO_BIN_EXE_agentor"))
            .current_dir(workspace.path())
            .env("NO_PROXY", "127.0.0.1")
            .args([
                "workflow",
                "run-snapshot",
                "--confirm",
                input,
                "config.toml",
                "--save-next",
                output,
                "--checkpoint-batches",
                "--session-db",
                "operations.db",
                "--session",
                "workflow-owner",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    };
    let accept = |child: &mut Child| {
        accept_request(&listener, child)?
            .ok_or_else(|| io::Error::other("workflow did not request a model response"))
    };
    let mut original = start(SOURCE, NEXT)?;
    let checkpoint = (|| {
        for _ in 0..2 {
            serve_model(accept(&mut original)?, MODEL_SUCCESS)?;
        }
        // Accept the dependent request but never respond. Its predecessors must be durable now.
        let _in_flight = accept(&mut original)?;
        fs::read(workspace.path().join(CHECKPOINT))
    })();
    let _ = original.kill();
    original.wait_with_output()?;
    let checkpoint = checkpoint?;
    assert!(!workspace.path().join(NEXT).exists());

    let mut resumed = start(CHECKPOINT, "resumed.json")?;
    let request = accept(&mut resumed).and_then(|stream| serve_model(stream, MODEL_SUCCESS));
    if request.is_err() {
        let _ = resumed.kill();
    }
    let output = resumed.wait_with_output()?;
    let request = request?;
    assert_success(&output, b"Succeeded: 4\nFailed: 0\nBlocked: 0\n");
    let prompt: Value = serde_json::from_str(model_prompt(Some(&request)))?;
    assert_eq!(prompt["prompt"], "Finalize");
    assert_eq!(prompt["dependency_results"].as_array().unwrap().len(), 2);
    assert_eq!(fs::read(workspace.path().join(CHECKPOINT))?, checkpoint);
    let actions = Command::new(env!("CARGO_BIN_EXE_agentor"))
        .current_dir(workspace.path())
        .args([
            "session",
            "actions",
            "--session-db",
            "operations.db",
            "--session",
            "workflow-owner",
        ])
        .output()?;
    assert!(actions.status.success(), "{actions:?}");
    let actions: Vec<Value> = serde_json::from_slice(&actions.stdout)?;
    let [original, first, second, interrupted, resumed, finished] = actions.as_slice() else {
        panic!("unexpected attempt history: {actions:?}");
    };
    assert_eq!(original["kind"], "workflow_run");
    assert_eq!(original["status"], "outcome_unknown");
    assert_eq!(resumed["kind"], "workflow_run");
    assert_eq!(resumed["status"], "completed");
    for step in [first, second] {
        assert_eq!(step["kind"], "workflow_step");
        assert_eq!(step["parent_id"], original["id"]);
        assert_eq!(step["status"], "completed");
    }
    assert_eq!(interrupted["workflow_step"], "finalize");
    assert_eq!(interrupted["parent_id"], original["id"]);
    assert_eq!(interrupted["status"], "outcome_unknown");
    assert_eq!(finished["workflow_step"], "finalize");
    assert_eq!(finished["parent_id"], resumed["id"]);
    assert_eq!(finished["status"], "completed");
    Ok(())
}

#[test]
fn graph_inspection_is_opt_in_and_checkpoints_only_final_text() -> io::Result<()> {
    let workspace = workspace()?;
    fs::write(
        workspace.path().join("document.txt"),
        "local workflow fixture",
    )?;
    let mut source: Value = serde_json::from_str(SNAPSHOT)?;
    source["spec"]["steps"][1]["read_only_tools"] = json!(true);
    source["spec"]["steps"][2]["depends_on"] = json!(["review"]);
    fs::write(workspace.path().join(SOURCE), serde_json::to_vec(&source)?)?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    write_config(&workspace, listener.local_addr()?)?;
    let start = |extra: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_agentor"))
            .current_dir(workspace.path())
            .env("NO_PROXY", "127.0.0.1")
            .args([
                "workflow",
                "run-snapshot",
                "--confirm",
                SOURCE,
                "config.toml",
                "--save-next",
                NEXT,
            ])
            .args(extra)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    };
    let mut disabled = start(&[])?;
    let request = accept_request(&listener, &mut disabled);
    if !matches!(request, Ok(None)) {
        let _ = disabled.kill();
    }
    let output = disabled.wait_with_output()?;
    assert!(
        request?.is_none(),
        "missing opt-in must fail before generation"
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("read_only_tools"));
    assert!(!workspace.path().join(NEXT).exists());

    let accept = |child: &mut Child| {
        accept_request(&listener, child)?.ok_or_else(|| io::Error::other("expected model request"))
    };
    let flags = ["--read-only-tools", "--checkpoint-batches"];
    let mut interrupted = start(&flags)?;
    let pending = (|| {
        serve_tool_call(
            accept(&mut interrupted)?,
            "read",
            json!({"path": "document.txt"}),
        )?;
        accept(&mut interrupted)
    })();
    let _ = interrupted.kill();
    interrupted.wait_with_output()?;
    drop(pending?);
    assert!(
        !workspace
            .path()
            .join("next state.json.batch-1.json")
            .exists()
    );

    let mut child = start(&flags)?;
    let requests = (|| {
        let first = serve_tool_call(accept(&mut child)?, "read", json!({"path": "document.txt"}))?;
        let second = serve_model(accept(&mut child)?, MODEL_SUCCESS)?;
        let third = accept(&mut child)?;
        let checkpoint = fs::read(workspace.path().join("next state.json.batch-1.json"))?;
        Ok::<_, io::Error>((
            first,
            second,
            serve_model(third, MODEL_SUCCESS)?,
            checkpoint,
        ))
    })();
    if requests.is_err() {
        let _ = child.kill();
    }
    let output = child.wait_with_output()?;
    let (first, second, third, checkpoint) = requests?;
    assert_success(&output, b"Succeeded: 3\nFailed: 0\nBlocked: 0\n");
    let names: Vec<_> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["read", "glob", "grep"]);
    let result = second["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(result["role"], "tool");
    assert_eq!(result["tool_call_id"], "fixture-call");
    assert!(
        result["content"]
            .as_str()
            .unwrap()
            .contains("local workflow fixture")
    );
    let prompt: Value = serde_json::from_str(model_prompt(Some(&third)))?;
    assert_eq!(
        prompt["dependency_results"],
        json!([{"id":"review","result":"Fixture response"}])
    );
    let checkpoint: Value = serde_json::from_slice(&checkpoint)?;
    assert_eq!(checkpoint["spec"]["steps"][1]["read_only_tools"], true);
    assert_eq!(
        checkpoint["transitions"][3]["finish"]["outcome"]["succeeded"],
        "Fixture response"
    );
    assert!(!checkpoint.to_string().contains("local workflow fixture"));

    Ok(())
}

#[test]
fn graph_inspection_rejects_unadvertised_calls() -> io::Result<()> {
    let workspace = workspace()?;
    let mut source: Value = serde_json::from_str(SNAPSHOT)?;
    source["spec"]["steps"][1]["read_only_tools"] = json!(true);
    source["spec"]["steps"][2]["depends_on"] = json!(["review"]);
    fs::write(workspace.path().join(SOURCE), serde_json::to_vec(&source)?)?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    write_config(&workspace, listener.local_addr()?)?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentor"))
        .current_dir(workspace.path())
        .env("NO_PROXY", "127.0.0.1")
        .args([
            "workflow",
            "run-snapshot",
            "--confirm",
            SOURCE,
            "config.toml",
            "--save-next",
            NEXT,
            "--read-only-tools",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let request = (|| {
        let stream = accept_request(&listener, &mut child)?
            .ok_or_else(|| io::Error::other("expected model request"))?;
        serve_tool_call(
            stream,
            "write",
            json!({"path":"unexpected.txt","content":"fixture"}),
        )?;
        accept_request(&listener, &mut child)
    })();
    if !matches!(request, Ok(None)) {
        let _ = child.kill();
    }
    let output = child.wait_with_output()?;
    assert!(request?.is_none());
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(output.stdout, b"Succeeded: 1\nFailed: 1\nBlocked: 1\n");
    assert!(!workspace.path().join("unexpected.txt").exists());
    let next: Value = serde_json::from_slice(&fs::read(workspace.path().join(NEXT))?)?;
    assert_eq!(
        next["transitions"][3]["finish"]["outcome"]["failed"]["reason"],
        "workflow step requested a tool outside its read-only catalog"
    );
    Ok(())
}

fn serve_tool_call(stream: TcpStream, name: &str, arguments: Value) -> io::Result<Value> {
    let chunk = json!({"choices":[{"index":0,"delta":{"tool_calls":[{
        "index":0,"id":"fixture-call","type":"function",
        "function":{"name":name,"arguments":arguments.to_string()}
    }]},"finish_reason":"tool_calls"}]});
    serve_model(
        stream,
        (
            "200 OK",
            "text/event-stream",
            &format!("data: {chunk}\n\ndata: [DONE]\n\n"),
        ),
    )
}

#[test]
fn completes_a_workflow_through_separately_confirmed_snapshot_steps() {
    const INITIAL: &str = "initial state.json";
    const FINAL: &str = "final state.json";
    const PREPARED_TEXT: &str = "Prepared \"draft\"\nLine two";
    const PREPARE_RESPONSE: (&str, &str, &str) = (
        "200 OK",
        "text/event-stream",
        concat!(
            r#"data: {"choices":[{"index":0,"delta":{"content":"Prepared \"draft\"\nLine two"},"finish_reason":"stop"}]}"#,
            "\n\ndata: [DONE]\n\n",
        ),
    );

    let workspace = tempfile::tempdir().unwrap();
    fs::write(
        workspace.path().join("workflow.toml"),
        r#"
[workflow]
name = "review"
[[steps]]
id = "prepare"
agent = "Reviewer"
prompt = "Prepare"
[[steps]]
id = "review"
agent = "Reviewer"
prompt = "Review"
depends_on = ["prepare"]
"#,
    )
    .unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_agentor"))
            .current_dir(workspace.path())
            .arg("workflow")
            .args(args)
            .output()
            .unwrap()
    };
    let init = run(&["snapshot-init", "--confirm", "workflow.toml", INITIAL]);
    let initial_path = workspace.path().join(INITIAL);
    assert_success(&init, b"");
    let initial_bytes = fs::read(&initial_path).unwrap();
    let mut expected: Value = serde_json::from_slice(&initial_bytes).unwrap();
    assert_eq!(expected["transitions"], json!([]));

    let (output, request) =
        run_step(&workspace, INITIAL, "prepare", NEXT, PREPARE_RESPONSE).unwrap();
    assert_success(&output, b"Prepared \"draft\"\nLine two\n");
    assert_eq!(model_prompt(request.as_ref()), "Prepare");

    let next_path = workspace.path().join(NEXT);
    let next_bytes = fs::read(&next_path).unwrap();
    expected["transitions"] = json!([
        {"start": {"step": "prepare"}},
        {"finish": {"step": "prepare", "outcome": {"succeeded": PREPARED_TEXT}}}
    ]);
    assert_eq!(
        serde_json::from_slice::<Value>(&next_bytes).unwrap(),
        expected
    );

    let (output, request) = run_step(&workspace, NEXT, "review", FINAL, MODEL_SUCCESS).unwrap();
    assert_success(&output, b"Fixture response\n");
    assert_eq!(
        serde_json::from_str::<Value>(model_prompt(request.as_ref())).unwrap(),
        json!({
            "prompt": "Review",
            "dependency_results": [{"id": "prepare", "result": PREPARED_TEXT}]
        }),
    );
    expected["transitions"].as_array_mut().unwrap().extend([
        json!({"start": {"step": "review"}}),
        json!({"finish": {"step": "review", "outcome": {"succeeded": "Fixture response"}}}),
    ]);
    let final_bytes = fs::read(workspace.path().join(FINAL)).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&final_bytes).unwrap(),
        expected
    );
    assert_success(
        &run(&["snapshot-check", FINAL]),
        b"Steps: 2\nAccepted transitions: 4\nFinished: true\n",
    );
    assert_eq!(fs::read(initial_path).unwrap(), initial_bytes);
    assert_eq!(fs::read(next_path).unwrap(), next_bytes);
}

#[test]
fn saves_the_next_snapshot_for_only_the_selected_ready_step() {
    let workspace = workspace().unwrap();
    let (output, request) = run_step(&workspace, SOURCE, "review", NEXT, MODEL_SUCCESS).unwrap();
    assert_success(&output, b"Fixture response\n");
    assert_eq!(
        serde_json::from_str::<Value>(model_prompt(request.as_ref())).unwrap(),
        json!({
            "prompt": "Review",
            "dependency_results": [{"id": "prepare", "result": "Prepared document"}]
        }),
    );

    let mut expected: Value = serde_json::from_str(SNAPSHOT).unwrap();
    expected["transitions"].as_array_mut().unwrap().extend([
        json!({"start": {"step": "review"}}),
        json!({"finish": {"step": "review", "outcome": {"succeeded": "Fixture response"}}}),
    ]);
    let next: Value =
        serde_json::from_slice(&fs::read(workspace.path().join(NEXT)).unwrap()).unwrap();
    assert_eq!(next, expected);
    let replay = Command::new(env!("CARGO_BIN_EXE_agentor"))
        .current_dir(workspace.path())
        .args(["workflow", "snapshot-ready", NEXT])
        .output()
        .unwrap();
    assert_success(&replay, b"Ready steps: [\"notes\"]\n");
    assert_eq!(
        fs::read(workspace.path().join(SOURCE)).unwrap(),
        SNAPSHOT.as_bytes()
    );
}

#[test]
fn rejects_an_existing_output_without_overwriting_it() {
    let workspace = workspace().unwrap();
    let next = workspace.path().join(NEXT);
    let existing = b"existing file\r\n";
    fs::write(&next, existing).unwrap();

    let (output, request) = run_step(&workspace, SOURCE, "review", NEXT, MODEL_SUCCESS).unwrap();
    assert!(
        request.is_none(),
        "an existing destination must fail before generation"
    );
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(diagnostic.contains("already exists"), "{diagnostic}");
    assert_eq!(fs::read(next).unwrap(), existing);
    assert_eq!(
        fs::read(workspace.path().join(SOURCE)).unwrap(),
        SNAPSHOT.as_bytes()
    );
}

#[test]
fn does_not_save_a_snapshot_when_the_model_rejects_the_request() {
    let workspace = workspace().unwrap();
    let (output, request) = run_step(&workspace, SOURCE, "review", NEXT, MODEL_FAILURE).unwrap();
    assert!(
        request.is_some(),
        "the request should reach the model fixture"
    );
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = fs::symlink_metadata(workspace.path().join(NEXT)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    assert_eq!(
        fs::read(workspace.path().join(SOURCE)).unwrap(),
        SNAPSHOT.as_bytes()
    );
}

fn assert_success(output: &Output, stdout: &[u8]) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    assert_eq!(output.stdout, stdout);
}

fn model_prompt(request: Option<&Value>) -> &str {
    let Some(request) = request else {
        panic!("the selected step should request model output");
    };
    assert_eq!(request["model"], "fixture-model");
    assert!(
        request
            .get("tools")
            .is_none_or(|tools| tools.as_array().is_some_and(Vec::is_empty))
    );
    let user_message = &request["messages"][1];
    assert_eq!(user_message["role"], "user");
    let Some(content) = user_message["content"].as_str() else {
        panic!("the user message should contain text: {user_message}");
    };
    content
}

fn workspace() -> io::Result<tempfile::TempDir> {
    let workspace = tempfile::tempdir()?;
    fs::create_dir(workspace.path().join("runs"))?;
    fs::write(workspace.path().join(SOURCE), SNAPSHOT)?;
    Ok(workspace)
}

fn run_step(
    workspace: &tempfile::TempDir,
    source: &str,
    step: &str,
    next: &str,
    response: (&str, &str, &str),
) -> io::Result<(Output, Option<Value>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    write_config(workspace, address)?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentor"))
        .current_dir(workspace.path())
        .env("NO_PROXY", "127.0.0.1")
        .args([
            "workflow",
            "run-snapshot-step",
            "--confirm",
            source,
            "config.toml",
            step,
            "--save-next",
            next,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let request = accept_request(&listener, &mut child).and_then(|stream| {
        stream
            .map(|stream| serve_model(stream, response))
            .transpose()
    });
    drop(listener);
    if request.is_err() {
        let _ = child.kill();
    }
    Ok((child.wait_with_output()?, request?))
}

fn write_config(workspace: &tempfile::TempDir, address: std::net::SocketAddr) -> io::Result<()> {
    fs::write(
        workspace.path().join("config.toml"),
        format!(
            r#"
[defaults]
model = "fixture/default"
[providers.fixture]
type = "openai-compatible"
base_url = "http://{address}/v1"
discovery = false
api_key = "fixture-key"
[providers.fixture.models.default]
id = "fixture-model"
context_window = 8192
max_output_tokens = 64
[agents.Reviewer]
model = "fixture/default"
instructions = "Review the document."
"#
        ),
    )
}

fn accept_request(listener: &TcpListener, child: &mut Child) -> io::Result<Option<TcpStream>> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match listener.accept() {
            Ok((stream, _)) => return Ok(Some(stream)),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if child.try_wait()?.is_some() {
                    return Ok(None);
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the CLI neither exited nor requested model output",
                    ));
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    }
}

fn serve_model(
    mut stream: TcpStream,
    (status, content_type, response): (&str, &str, &str),
) -> io::Result<Value> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut reader = BufReader::new(&mut stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if !line.starts_with("POST /v1/chat/completions ") {
        return Err(io::Error::other(format!(
            "unexpected request line: {line:?}"
        )));
    }
    let mut content_length = None;
    let mut authenticated = false;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "incomplete fixture request headers",
            ));
        }
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = Some(value.trim().parse().map_err(io::Error::other)?);
        }
        authenticated |= line.eq_ignore_ascii_case("authorization: Bearer fixture-key\r\n");
    }
    if !authenticated {
        return Err(io::Error::other(
            "missing or incorrect fixture authorization",
        ));
    }
    let length =
        content_length.ok_or_else(|| io::Error::other("request needs a content length"))?;
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
        response.len()
    )?;
    Ok(serde_json::from_slice(&body)?)
}
