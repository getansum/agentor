use super::*;

fn mcp(mut stream: TcpStream, method: &str) -> io::Result<()> {
    let mut reader = BufReader::new(&mut stream);
    let mut size = 0;
    for line in reader.by_ref().lines() {
        let line = line?;
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            size = value.trim().parse().map_err(io::Error::other)?;
        }
    }
    let mut body = vec![0; size];
    reader.read_exact(&mut body)?;
    let request: Value = serde_json::from_slice(&body)?;
    assert_eq!(request["method"], method);
    let result = match method {
        "initialize" => {
            json!({"protocolVersion":request["params"]["protocolVersion"],"capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}})
        }
        "notifications/initialized" => {
            return write!(
                stream,
                "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
        _ => {
            assert_eq!(request["params"]["name"], "echo");
            assert_eq!(request["params"]["arguments"], json!({"fixed":true}));
            json!({"content":[{"type":"text","text":"external-result"}]})
        }
    };
    let response = json!({"jsonrpc":"2.0","id":request["id"],"result":result}).to_string();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
        response.len()
    )
}

#[test]
fn guarded_graph_delegates_and_resumes_without_replaying_mcp() -> io::Result<()> {
    let workspace = workspace()?;
    let root = workspace.path();
    let listener = TcpListener::bind("127.0.0.1:0")?;
    write_config(&workspace, listener.local_addr()?)?;
    fs::write(
        root.join("mcp.toml"),
        format!(
            "[servers.fixture]\ntransport='streamable-http'\nurl='http://{}/mcp'",
            listener.local_addr()?
        ),
    )?;
    let mut graph: Value = serde_json::from_str(SNAPSHOT)?;
    let steps = &mut graph["spec"]["steps"];
    steps[1]["delegate"] = json!("Reviewer");
    steps[1]["mcp"] = json!({"server":"fixture","tool":"echo","arguments":"{\"fixed\":true}"});
    steps[2]["depends_on"] = json!(["review"]);
    fs::write(root.join(SOURCE), graph.to_string())?;
    let command = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agentor"));
        command
            .current_dir(root)
            .env("NO_PROXY", "127.0.0.1")
            .stdin(std::process::Stdio::null());
        command
    };
    let start = |source: &str, output: &str, flags: &[&str]| {
        command()
            .args([
                "workflow",
                "run-snapshot",
                "--confirm",
                source,
                "config.toml",
                "--save-next",
                output,
                "--checkpoint-batches",
            ])
            .args(flags)
            .args([
                "--session-db",
                "operations.db",
                "--session",
                "workflow-owner",
            ])
            .spawn_fixture()
    };
    let flags = [
        "--delegate",
        "--confirm-mcp",
        "mcp.toml",
        "--trust-db",
        "trust.db",
    ];
    for denied in [&flags[..1], &flags[1..], &flags[..]] {
        assert!(
            !wait_without_model_request(&listener, start(SOURCE, NEXT, denied)?)?
                .status
                .success()
        );
        assert!(!root.join(NEXT).exists());
    }
    assert!(
        command()
            .args([
                "workspace",
                "trust-set",
                "--trust-db",
                "trust.db",
                "--confirm",
                "trusted"
            ])
            .output()?
            .status
            .success()
    );
    let accept = |child: &mut Child| -> io::Result<TcpStream> {
        match accept_request(&listener, child)? {
            Some(stream) => Ok(stream),
            None => Err(io::Error::other(format!(
                "unexpected exit: {:?}",
                child.output()?
            ))),
        }
    };
    let mut original = start(SOURCE, NEXT, &flags)?;
    let helper = serve_model(accept(&mut original)?, MODEL_SUCCESS)?;
    assert!(model_prompt(Some(&helper)).contains("Prepared document"));
    for method in ["initialize", "notifications/initialized", "tools/call"] {
        mcp(accept(&mut original)?, method)?;
    }
    let main = serve_model(accept(&mut original)?, MODEL_SUCCESS)?;
    let prompt = model_prompt(Some(&main));
    assert!(prompt.contains("external-result") && prompt.contains("Fixture response"));
    let _unfinished = accept(&mut original)?;
    drop(original);
    let replay = wait_without_model_request(&listener, start(SOURCE, "retry.json", &flags)?)?;
    assert!(!replay.status.success());
    assert!(String::from_utf8_lossy(&replay.stderr).contains("MCP intent already exists"));
    let checkpoint = "next state.json.batch-1.json";
    let mut resumed = start(checkpoint, "done.json", &[])?;
    let final_request = serve_model(accept(&mut resumed)?, MODEL_SUCCESS)?;
    assert!(model_prompt(Some(&final_request)).contains("Write notes"));
    assert_success(
        &wait_without_model_request(&listener, resumed)?,
        b"Succeeded: 3\nFailed: 0\nBlocked: 0\n",
    );
    Ok(())
}
