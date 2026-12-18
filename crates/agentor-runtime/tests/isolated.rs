use std::{error::Error, fs, io, path::Path, process::Command, time::Duration};

use agentor_agents::{
    AgentInstanceId, AgentProfileId, Member, Team, TeamError, TeamId, WorkItemId, WorkItemSpec,
};
use agentor_protocol::FinishReason;
use agentor_runtime::{
    BootstrapOptions, CancellationToken, DeletionPolicy, PermissionMode, PermissionPolicy,
    RuntimeError, SessionId, SnapshotPath, Workspace, WorkspaceTrust,
    file_history::{FileHistory, HistoryMutation, Reversal},
    isolated::{
        IsolatedOptions, IsolatedRunError, IsolatedTurnError, IsolatedWorkItemRun,
        WorkItemRunError, WorkItemSelection, run_isolated, run_work_item,
    },
    snapshot_preview::{
        SnapshotApplyError, SnapshotTransferMode, history::SnapshotApplyWithHistoryError,
    },
};
use agentor_storage::{HistoryWorkspaceId, SessionEntry, SessionPayload, SessionStore};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

#[tokio::test]
async fn read_project_image_reaches_model_in_read_only_mode() -> Result<(), Box<dyn Error>> {
    use agentor_runtime::{application::SessionServices, interactive::InteractiveSessions};
    use base64::Engine;
    let fixture = Fixture::with_repository(false).await?;
    let path = fixture.source.join("drawing.png");
    image::RgbaImage::new(7, 4).save(&path)?;
    let (_manager, view) = InteractiveSessions::open(
        fixture.options()?.source,
        SessionServices::default(),
        Some(PermissionMode::ReadOnly),
    )?;
    let turn = view.session.send_message("Read the drawing".into())?;
    let (stream, _) = timeout(Duration::from_secs(10), accept(&fixture.listener)).await??;
    tool(stream, "read", json!({"path":"drawing.png"})).await?;
    let (stream, request) = timeout(Duration::from_secs(10), accept(&fixture.listener)).await??;
    let last = request["messages"]
        .as_array()
        .and_then(|a| a.last())
        .ok_or("missing result")?;
    assert_eq!(
        last["content"][1]["image_url"]["url"],
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(fs::read(path)?)
        )
    );
    complete(stream, "stop").await?;
    turn.wait().await?;
    Ok(())
}

#[tokio::test]
async fn attached_images_survive_reopen_after_source_removal() -> Result<(), Box<dyn Error>> {
    use agentor_runtime::{
        application::SessionServices, interactive::InteractiveSessions, media::MediaStore,
    };
    let fixture = Fixture::with_repository(false).await?;
    let path = fixture.source.join("source.png");
    image::RgbaImage::new(12, 8).save(&path)?;
    let store = MediaStore::new(&fixture.source.canonicalize()?);
    let original = store.import(&path)?;
    let second = store.rgba(3, 3, vec![255; 36])?;
    fs::remove_file(path)?;
    for index in 0..2 {
        let (_manager, view) = InteractiveSessions::open(
            fixture.options()?.source,
            SessionServices::default(),
            Some(PermissionMode::ReadOnly),
        )?;
        let turn = if index == 0 {
            view.session
                .try_submit(agentor_protocol::SessionCommand::SendImages {
                    text: "compare".into(),
                    images: vec![original.clone(), second.clone()],
                })?
        } else {
            view.session.send_message("what changed?".into())?
        };
        let (stream, request) =
            timeout(Duration::from_secs(10), accept(&fixture.listener)).await??;
        let parts = request["messages"]
            .as_array()
            .ok_or("messages")?
            .iter()
            .find_map(|m| m["content"].as_array())
            .ok_or("image message")?;
        assert_eq!(parts[0]["text"], "compare");
        assert_eq!(parts.len(), 3);
        for (part, descriptor) in parts[1..].iter().zip([&original, &second]) {
            use base64::Engine;
            let data = part["image_url"]["url"]
                .as_str()
                .and_then(|s| s.strip_prefix("data:image/png;base64,"))
                .ok_or("png")?;
            assert_eq!(
                base64::engine::general_purpose::STANDARD.decode(data)?,
                store.load(descriptor)?
            );
        }
        complete(stream, "stop").await?;
        turn.wait().await?;
    }
    Ok(())
}

#[tokio::test]
async fn mcp_search_and_image_reach_the_model_without_base64_in_history()
-> Result<(), Box<dyn Error>> {
    use agentor_runtime::{application::SessionServices, interactive::InteractiveSessions};
    let fixture = Fixture::with_repository(false).await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let project = fixture.source.join(".agentor");
    fs::create_dir_all(&project)?;
    fs::write(
        project.join("mcp.toml"),
        format!(
            "[servers.design]\ntransport='streamable-http'\nurl='http://{}/mcp'",
            listener.local_addr()?
        ),
    )?;
    let (mut manager, view) = InteractiveSessions::open(
        fixture.options()?.source,
        SessionServices::default(),
        Some(PermissionMode::Bypass),
    )?;
    manager.trust_session()?;
    use base64::Engine;
    let mut png = io::Cursor::new(Vec::new());
    image::RgbaImage::new(2, 2).write_to(&mut png, image::ImageFormat::Png)?;
    png.get_mut().resize(75000, 42);
    let image = base64::engine::general_purpose::STANDARD.encode(png.into_inner());
    let server = async {
        for method in [
            "initialize",
            "notifications/initialized",
            "tools/list",
            "tools/call",
        ] {
            let (mut stream, request) = accept(&listener).await?;
            assert_eq!(request["method"], method);
            let result = match method {
                "initialize" => {
                    json!({"protocolVersion":request["params"]["protocolVersion"],"capabilities":{"tools":{}},"serverInfo":{"name":"test","version":"1"}})
                }
                "notifications/initialized" => {
                    stream.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
                    continue;
                }
                "tools/list" => {
                    json!({"tools":[{"name":"screenshot","inputSchema":{"type":"object"}}]})
                }
                _ => json!({"content":[{"type":"image","mimeType":"image/png","data":image}]}),
            };
            let body = json!({"jsonrpc":"2.0","id":request["id"],"result":result}).to_string();
            stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await?;
        }
        Ok::<_, Box<dyn Error>>(())
    };
    let model = async {
        let run = view.session.send_message("Read the layout".into())?;
        let (stream, _) = accept(&fixture.listener).await?;
        tool(stream, "tool_search", json!({"query":"design screenshot"})).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert_eq!(tool_result(&reply)?["mcp"][0]["tool"], "screenshot");
        assert!(
            reply["tools"]
                .as_array()
                .ok_or("tools")?
                .iter()
                .any(|t| t["function"]["name"] == "mcp_call")
        );
        tool(
            stream,
            "mcp_call",
            json!({"server":"design","tool":"screenshot","arguments":{}}),
        )
        .await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        let messages = reply["messages"].as_array().ok_or("messages")?;
        let last = messages.last().ok_or("missing image")?;
        assert_eq!(
            last["content"][1]["image_url"]["url"],
            format!("data:image/png;base64,{image}")
        );
        assert!(
            !messages
                .iter()
                .filter(|m| m["role"] == "tool")
                .any(|m| m.to_string().contains(&image[..64]))
        );
        complete(stream, "stop").await?;
        run.wait().await?;
        Ok::<_, Box<dyn Error>>(())
    };
    timeout(Duration::from_secs(15), async {
        tokio::try_join!(server, model)
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn mcp_layers_activate_only_after_session_trust() -> Result<(), Box<dyn Error>> {
    use agentor_runtime::{application::SessionServices, interactive::InteractiveSessions};
    let fixture = Fixture::with_repository(false).await?;
    let mut options = fixture.options()?.source;
    options.policy = options
        .policy
        .with_workspace_trust(WorkspaceTrust::Undecided);
    let global = fixture.directory.path().join(".config/agentor");
    let project = fixture.source.join(".agentor");
    fs::create_dir_all(&global)?;
    fs::create_dir_all(project.join("local"))?;
    fs::write(
        global.join("mcp.toml"),
        "[servers.design]\ntransport='stdio'\ncommand='unused'",
    )?;
    let shared = project.join("mcp.toml");
    fs::write(&shared, "invalid")?;
    let (mut manager, view) = InteractiveSessions::open(
        options,
        SessionServices::default(),
        Some(PermissionMode::ReadWrite),
    )?;
    assert!(manager.trust_session().is_err());
    fs::write(
        &shared,
        "[servers.docs]\ntransport='stdio'\ncommand='unused'",
    )?;
    fs::write(
        project.join("local/mcp.toml"),
        "[servers.docs]\ntransport='streamable-http'\nurl='https://example.org/mcp'",
    )?;
    manager.trust_session()?;
    timeout(Duration::from_secs(10), async {
        let run = view.session.send_message("List servers".into())?;
        let (stream, _) = accept(&fixture.listener).await?;
        tool(stream, "mcp_servers", json!({})).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert_eq!(tool_result(&reply)?["servers"], json!(["design", "docs"]));
        complete(stream, "stop").await?;
        run.wait().await?;
        Ok::<_, Box<dyn Error>>(())
    })
    .await?
}

#[tokio::test]
async fn trust_refusal_allows_explicit_retry_on_same_item_and_worker() -> Result<(), Box<dyn Error>>
{
    use agentor_runtime::{application::SessionServices, interactive::InteractiveSessions};
    let fixture = Fixture::with_repository(false).await?;
    let mut options = fixture.options()?.source;
    options.policy = options
        .policy
        .with_workspace_trust(WorkspaceTrust::Undecided);
    let (mut manager, view) = InteractiveSessions::open(
        options,
        SessionServices::default(),
        Some(PermissionMode::Bypass),
    )?;
    let args = json!({"id":"editor","prompt":"Edit body","item":"body","paths":["file"]});
    let listener = &fixture.listener;
    timeout(Duration::from_secs(20), async {
        let run = view.session.send_message("Coordinate".into())?;
        let (stream, _) = accept(listener).await?;
        assert!(manager.trust_session().is_err());
        tool(
            stream,
            "team_add",
            json!({"id":"body","expected_result":"Edit body"}),
        )
        .await?;
        let (stream, reply) = accept(listener).await?;
        assert_eq!(tool_result(&reply)?["status"], "added");
        tool(stream, "agent_start", args.clone()).await?;
        let (stream, reply) = accept(listener).await?;
        assert!(
            tool_result(&reply)?.to_string().contains("/trust session"),
            "{reply}"
        );
        complete(stream, "stop").await?;
        run.wait().await?;
        manager.trust_session()?;
        let run = view.session.send_message("Retry".into())?;
        let (stream, _) = accept(listener).await?;
        tool(stream, "agent_start", args).await?;
        let (owner, worker) = started(listener).await?;
        assert_eq!(tool_result(&owner.1)?["status"], "started");
        complete(worker.0, "stop").await?;
        tool(owner.0, "agent_wait", json!({"id":"editor"})).await?;
        let (stream, _) = accept(listener).await?;
        complete(stream, "stop").await?;
        run.wait().await?;
        Ok::<_, Box<dyn Error>>(())
    })
    .await?
}

#[tokio::test]
async fn research_needs_review_and_cannot_replace_implementation() -> Result<(), Box<dyn Error>> {
    use agentor_runtime::{application::SessionServices, interactive::InteractiveSessions};
    let fixture = Fixture::with_repository(false).await?;
    let (_manager, view) = InteractiveSessions::open(
        fixture.options()?.source,
        SessionServices::default(),
        Some(PermissionMode::ReadOnly),
    )?;
    let listener = &fixture.listener;
    timeout(Duration::from_secs(20), async {
        let run = view.session.send_message("Review then edit".into())?;
        let (stream, _) = accept(listener).await?;
        tool(
            stream,
            "team_add",
            json!({"id":"body","expected_result":"Edit body"}),
        )
        .await?;
        let (stream, reply) = accept(listener).await?;
        assert_eq!(tool_result(&reply)?["requirement"], "implementation");
        tool(
            stream,
            "team_add",
            json!({"id":"review","expected_result":"Find body", "requirement":"research"}),
        )
        .await?;
        let (stream, reply) = accept(listener).await?;
        assert_eq!(tool_result(&reply)?["requirement"], "research");
        tool(stream, "team_claim", json!({"item":"review"})).await?;
        let (stream, reply) = accept(listener).await?;
        assert!(tool_result(&reply)?["error"].is_string());
        tool(
            stream,
            "agent_start",
            json!({"id":"reader","prompt":"Review the file"}),
        )
        .await?;
        let (owner, worker) = started(listener).await?;
        tool(worker.0, "team_claim", json!({"item":"body"})).await?;
        let (stream, reply) = accept(listener).await?;
        assert!(tool_result(&reply)?["error"].is_string(), "{reply}");
        tool(stream, "team_claim", json!({"item":"review"})).await?;
        let (stream, reply) = accept(listener).await?;
        assert_eq!(tool_result(&reply)?["claimed"], true);
        tool(
            stream,
            "team_submit",
            json!({"item":"review", "artifacts":["file:6 old body"]}),
        )
        .await?;
        let (stream, reply) = accept(listener).await?;
        assert_eq!(tool_result(&reply)?["status"], "submitted", "{reply}");
        complete(stream, "stop").await?;
        tool(owner.0, "agent_wait", json!({"id":"reader"})).await?;
        let (stream, _) = accept(listener).await?;
        tool(
            stream,
            "team_accept",
            json!({"item":"review", "id":"reader"}),
        )
        .await?;
        let (stream, reply) = accept(listener).await?;
        assert!(
            tool_result(&reply)?["error"]
                .as_str()
                .is_some_and(|error| error.contains("team_board"))
        );
        tool(stream, "team_board", json!({})).await?;
        let (stream, reply) = accept(listener).await?;
        let submission = &tool_result(&reply)?["items"][1];
        assert_eq!(submission["status"], "submitted");
        assert_eq!(submission["artifacts"][0], "file:6 old body");
        tool(
            stream,
            "team_accept",
            json!({"item":"review", "id":"reader"}),
        )
        .await?;
        let (stream, reply) = accept(listener).await?;
        assert_eq!(tool_result(&reply)?["status"], "completed", "{reply}");
        tool(stream, "team_board", json!({})).await?;
        let (stream, reply) = accept(listener).await?;
        let items = &tool_result(&reply)?["items"];
        assert_eq!(items[0]["status"], "open");
        assert_eq!(items[1]["artifacts"][0], "file:6 old body");
        complete(stream, "stop").await?;
        run.wait().await?;
        Ok::<_, Box<dyn Error>>(())
    })
    .await?
}

#[tokio::test]
async fn interactive_delegation_publishes_worker_edits_without_git_commands()
-> Result<(), Box<dyn Error>> {
    verify_interactive_delegation(true).await
}

#[tokio::test]
async fn interactive_delegation_publishes_without_a_git_repository() -> Result<(), Box<dyn Error>> {
    verify_interactive_delegation(false).await
}

#[tokio::test]
async fn one_batch_starts_eight_workers_with_overlapping_directory_selections()
-> Result<(), Box<dyn Error>> {
    use agentor_runtime::{application::SessionServices, interactive::InteractiveSessions};
    let fixture = Fixture::new().await?;
    let listener = &fixture.listener;
    fs::create_dir_all(fixture.source().join("src/builtin"))?;
    fs::write(fixture.source().join("src/builtin/files.rs"), "source\n")?;
    fs::write(fixture.source().join("src/builtin/asset.bin"), [0, 255])?;
    git(fixture.source(), &["add", "src"])?;
    git(
        fixture.source(),
        &["commit", "-qm", "clean directory with binary asset"],
    )?;
    git(fixture.source(), &["restore", "file"])?;
    fs::create_dir_all(fixture.source().join("node_modules/pkg"))?;
    fs::write(
        fixture.source().join("node_modules/pkg/index.js"),
        "generated",
    )?;
    fs::write(fixture.source().join("src/builtin/cache.bin"), [0, 255])?;
    fs::File::create(fixture.source().join("oversized.log"))?.set_len(12 * 1024 * 1024)?;
    let (_interactive, view) = InteractiveSessions::open(
        fixture.options()?.source,
        SessionServices::default(),
        Some(PermissionMode::Bypass),
    )?;
    let batch = |stream, name: &'static str, members: Vec<usize>| {
        let calls: Vec<_> = members.into_iter().enumerate().map(|(position, index)| {
            let id = format!("worker-{index}");
            let args = match name {
                "team_add" => json!({"id":id, "expected_result":"Update source"}),
                "agent_start" if index == 0 => json!({"id":id,"item":id,"prompt":"Edit source"}),
                "agent_start" => {
                    let paths = match index {
                        1 => json!(["src/builtin"]),
                        _ => json!(["src/builtin/files.rs", "src/builtin"]),
                    };
                    json!({"id":id,"item":id,"prompt":"Edit source", "paths":paths})
                }
                _ => json!({"id":id}),
            };
            json!({"index":position,"id":format!("{name}-{index}"),"type":"function","function":{"name":name,"arguments":args.to_string()}})
        }).collect();
        send(
            stream,
            json!({"choices":[{"index":0,"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]}),
        )
    };
    timeout(Duration::from_secs(60), async {
        let run = view.session.send_message("Coordinate".into())?;
        batch(accept(listener).await?.0, "team_add", (0..8).collect()).await?;
        batch(accept(listener).await?.0, "agent_start", (0..8).collect()).await?;
        let mut workers = Vec::new();
        let mut owner = None;
        for _ in 0..9 {
            let (stream, request) = accept(listener).await?;
            if tool_result(&request).is_err() {
                workers.push(stream);
                continue;
            }
            let mut roots = std::collections::BTreeSet::new();
            for message in request["messages"].as_array().unwrap().iter().rev().take(8) {
                let result: Value = serde_json::from_str(message["content"].as_str().unwrap())?;
                assert_eq!(result["status"], "started", "{result}");
                let checkout = Path::new(result["work"]["checkout"].as_str().unwrap());
                assert_eq!(result["work"]["omitted_untracked"], 2);
                assert!(!checkout.join("node_modules").exists());
                assert!(!checkout.join("src/builtin/cache.bin").exists());
                assert!(!checkout.join("oversized.log").exists());
                assert!(checkout.join("src/builtin/asset.bin").is_file());
                fs::write(checkout.join("src/builtin/files.rs"), "modified\n")?;
                roots.insert(checkout.to_owned());
            }
            assert_eq!(roots.len(), 8);
            owner = Some(stream);
        }
        assert_eq!(workers.len(), 8);
        let mut pending: Vec<_> = (0..8).collect();
        batch(owner.unwrap(), "agent_wait", pending.clone()).await?;
        for worker in workers {
            complete(worker, "stop").await?;
        }
        let stream = loop {
            let (stream, reply) = accept(listener).await?;
            let mut yielded = Vec::new();
            let messages = reply["messages"].as_array().unwrap();
            for (member, message) in pending.into_iter().rev().zip(messages.iter().rev()) {
                let result: Value = serde_json::from_str(message["content"].as_str().unwrap())?;
                if result["status"] == "wait_yielded" {
                    assert_eq!(result["cancelled"], false, "{result}");
                    yielded.push(member);
                    continue;
                }
                assert_eq!(result["work"]["ready"], true, "{result}");
                assert_eq!(
                    result["work"]["changed_paths"],
                    json!(["src/builtin/files.rs"])
                );
                assert_eq!(
                    result["work"]["additional_paths"],
                    if member == 0 {
                        json!(["src/builtin/files.rs"])
                    } else {
                        json!([])
                    }
                );
            }
            if yielded.is_empty() {
                break stream;
            }
            yielded.reverse();
            pending = yielded;
            batch(stream, "agent_wait", pending.clone()).await?;
        };
        complete(stream, "stop").await?;
        run.wait().await?;
        Ok::<_, Box<dyn Error>>(())
    })
    .await?
}

#[tokio::test]
async fn directory_selection_freezes_existing_files_and_reviews_new_children()
-> Result<(), Box<dyn Error>> {
    use agentor_runtime::{application::SessionServices, interactive::InteractiveSessions};
    for in_git in [true, false] {
        let fixture = Fixture::with_repository(in_git).await?;
        let source = fixture.source();
        fs::create_dir_all(source.join("src/nested"))?;
        fs::write(source.join("src/shared.rs"), "original\n")?;
        if in_git {
            fs::write(source.join(".gitignore"), "*.cache\n.agentor/\n")?;
            fs::write(source.join("src/data.cache"), [0, 255])?;
            git(source, &["add", "src/shared.rs", ".gitignore"])?;
            git(source, &["commit", "-qm", "tracked source"])?;
        }
        fs::write(source.join("src/nested/input.rs"), "untracked\n")?;
        fs::create_dir_all(source.join("src/.agentor/local"))?;
        fs::write(source.join("src/.agentor/local/private"), "private")?;
        let (_interactive, view) = InteractiveSessions::open(
            fixture.options()?.source,
            SessionServices::default(),
            Some(PermissionMode::Bypass),
        )?;
        let listener = &fixture.listener;
        timeout(Duration::from_secs(30), async {
            let run = view.session.send_message("Coordinate".into())?;
            let (stream, _) = accept(listener).await?;
            tool(stream, "team_add", json!({"id":"edit","expected_result":"update sources"})).await?;
            let (stream, _) = accept(listener).await?;
            tool(stream, "agent_start", json!({"id":"editor","item":"edit","prompt":"Implement","paths":["src/shared.rs","./src/","src/nested","src","fresh/deep/planned.rs", "empty/"]})).await?;
            let (owner, worker) = started(listener).await?;
            let work = tool_result(&owner.1)?;
            let checkout = Path::new(work["work"]["checkout"].as_str().ok_or("missing checkout")?);
            assert!(!checkout.join("src/.agentor/local/private").exists());
            assert!(!checkout.join("src/data.cache").exists());
            assert_eq!(fs::read_to_string(checkout.join("src/nested/input.rs"))?, "untracked\n");
            fs::write(checkout.join("src/shared.rs"), "edited\n")?;
            fs::write(checkout.join("src/nested/input.rs"), "updated\n")?;
            assert!(checkout.join("empty").is_dir());
            fs::write(checkout.join("fresh/deep/planned.rs"), "planned\n")?;
            fs::write(checkout.join("src/new.rs"), "extra\n")?;
            tool(owner.0, "agent_wait", json!({"id":"editor"})).await?;
            complete(worker.0, "stop").await?;
            let (stream, reply) = accept(listener).await?;
            let result = tool_result(&reply)?;
            assert_eq!(result["work"]["additional_paths"], json!(["src/new.rs"]), "{result}");
            assert_eq!(result["work"]["changed_paths"].as_array().unwrap().len(), 4);
            tool(stream, "agent_publish", json!({"id":"editor"})).await?;
            let (stream, reply) = accept(listener).await?;
            assert!(tool_result(&reply)?["error"].is_string());
            assert_eq!(fs::read_to_string(source.join("src/shared.rs"))?, "original\n");
            assert!(!source.join("fresh").exists());
            tool(stream, "agent_publish", json!({"id":"editor","additional_paths":["src/new.rs"]})).await?;
            let (stream, reply) = accept(listener).await?;
            assert_eq!(tool_result(&reply)?["work"]["published"], true);
            assert_eq!(fs::read_to_string(source.join("src/nested/input.rs"))?, "updated\n");
            assert_eq!(fs::read_to_string(source.join("fresh/deep/planned.rs"))?, "planned\n");
            assert!(!source.join("empty").exists());
            complete(stream, "stop").await?;
            run.wait().await?;
            Ok::<_,Box<dyn Error>>(())
        }).await??;
    }
    Ok(())
}

#[tokio::test]
async fn extra_files_require_review_and_integrated_versions_require_fresh_checks()
-> Result<(), Box<dyn Error>> {
    use agentor_runtime::{application::SessionServices, interactive::InteractiveSessions};
    let fixture = Fixture::with_repository(true).await?;
    fs::create_dir(fixture.source().join("extra"))?;
    for n in 0..135 {
        fs::write(
            fixture.source().join(format!("extra/input-{n}")),
            "x".repeat(8192),
        )?;
    }
    fs::write(fixture.source().join("extra/seed.rs"), "seed\n")?;
    fs::write(fixture.source().join("untracked.rs"), "coordinator\n")?;
    let open = || {
        InteractiveSessions::open(
            fixture.options()?.source,
            SessionServices::default(),
            Some(PermissionMode::Bypass),
        )
    };
    let (interactive, view) = open()?;
    let number = interactive.current().number;
    let integrated = || -> io::Result<bool> {
        Ok(
            fs::read(fixture.source().join("untracked.rs"))? == b"worker + IDE 2\n"
                && fs::read(fixture.source().join("new.rs"))? == b"new\n",
        )
    };
    timeout(Duration::from_secs(30), async {
        let run = view.session.send_message("Integrate worker".into())?;
        let listener = &fixture.listener;
        let (stream, _) = accept(listener).await?;
        tool(
            stream,
            "team_add",
            json!({"id":"integration","expected_result":"integrate"}),
        )
        .await?;
        let (stream, _) = accept(listener).await?;
        tool(
            stream,
            "agent_start",
            json!({"id":"editor","item":"integration","prompt":"Implement","paths":["file"]}),
        )
        .await?;
        let (owner, worker) = started(listener).await?;
        let result = tool_result(&owner.1)?;
        let checkout =
            std::path::Path::new(result["work"]["checkout"].as_str().ok_or("no checkout")?);
        assert_eq!(
            fs::read_to_string(checkout.join("untracked.rs"))?,
            "coordinator\n"
        );
        fs::write(checkout.join("untracked.rs"), "worker\n")?;
        assert_eq!(fs::metadata(checkout.join("extra/input-134"))?.len(),8192);
        assert_eq!(fs::read_to_string(checkout.join("extra/seed.rs"))?,"seed\n");
        fs::write(checkout.join("new.rs"), "new\n")?;
        tool(owner.0, "agent_wait", json!({"id":"editor"})).await?;
        complete(worker.0, "stop").await?;
        let (stream, reply) = accept(listener).await?;
        let paths = tool_result(&reply)?["work"]["additional_paths"].clone();
        assert_eq!(paths, json!(["new.rs", "untracked.rs"]));
        tool(stream, "agent_publish", json!({"id":"editor"})).await?;
        let (stream, reply) = accept(listener).await?;
        assert!(tool_result(&reply)?["error"].is_string());
        assert!(!fixture.source().join("new.rs").exists());
        let current=fixture.source().join("untracked.rs");
        fs::write(&current,"IDE\n")?;
        let diff=json!({"id":"editor","path":"untracked.rs"});
        tool(stream,"agent_diff",diff.clone()).await?;
        let (stream,reply)=accept(listener).await?;
        let preview=tool_result(&reply)?;
        assert_eq!(preview["base"],"coordinator\n");
        assert_eq!(preview["proposed"],"worker\n");
        assert_eq!(preview["current"],"IDE\n");
        let merge=|version:&Value|json!({"id":"editor","additional_paths":paths,"resolutions":[{"path":"untracked.rs","revision":version,"merged":"worker + IDE 2\n"}]});
        fs::write(&current,"IDE 2\n")?;
        tool(stream,"agent_publish",merge(&preview["revision"])).await?;
        let (stream,reply)=accept(listener).await?;
        assert!(tool_result(&reply)?["error"].as_str().is_some_and(|s|s.contains("stale conflict")));
        assert!(!fixture.source().join("new.rs").exists());
        assert_eq!(fs::read_to_string(&current)?,"IDE 2\n");
        tool(stream,"agent_diff",diff).await?;
        let (stream,reply)=accept(listener).await?;
        tool(
            stream,
            "agent_publish",
            merge(&tool_result(&reply)?["revision"]),
        )
        .await?;
        let (stream, reply) = accept(listener).await?;
        assert_eq!(tool_result(&reply)?["work"]["published"], true);
        assert_eq!(fs::read_to_string(&current)?,"worker + IDE 2\n");
        #[cfg(windows)]
        const CHECK: &str = "if ((Get-Content untracked.rs) -cne 'worker + IDE 2' -or (Get-Content check-input) -cne 'ready') { exit 1 }; if (Test-Path change-during-check) { Set-Content check-input changed }";
        #[cfg(not(windows))]
        const CHECK: &str = "grep -Fx 'worker + IDE 2' untracked.rs && grep -Fx ready check-input && if test -f change-during-check; then printf 'changed\\n' > check-input; fi";
        write_checks(&fixture, &[("merge", CHECK, &["check-input"])])?;
        fs::write(fixture.source().join("check-input"), "not ready\n")?;
        tool(stream, "shell", project_check_args("merge", CHECK, "editor")).await?;
        let (stream, reply) = accept(listener).await?;
        assert_eq!(tool_result(&reply)?["exit_code"], 1);
        tool(stream, "shell", json!({"script":"echo 'not a check'"})).await?;
        let (stream, reply) = accept(listener).await?;
        assert_eq!(tool_result(&reply)?["exit_code"], 0);
        tool(stream, "agent_accept", json!({"id":"editor"})).await?;
        let (stream, reply) = accept(listener).await?;
        assert!(tool_result(&reply)?["error"].as_str().is_some_and(|s| s.contains("did not pass")), "{reply}");
        complete(stream, "stop").await?;
        run.wait().await?;
        drop(view);
        drop(interactive);

        let (mut reopened, view) = open()?;
        let view = if reopened.current().number == number {
            view
        } else {
            reopened.switch(number)?
        };
        let run = view.session.send_message("Fix the failed check and accept".into())?;
        let (stream, _) = accept(listener).await?;
        assert!(integrated()?);
        tool(stream, "agent_publish", json!({"id":"editor","additional_paths":paths})).await?;
        let (stream, reply) = accept(listener).await?;
        assert!(tool_result(&reply)?["error"].is_string(), "{reply}");
        tool(stream, "agent_accept", json!({"id":"editor"})).await?;
        let (stream, reply) = accept(listener).await?;
        assert!(tool_result(&reply)?["error"].is_string(), "{reply}");
        fs::write(fixture.source().join("check-input"), "ready\n")?;
        tool(stream, "shell", project_check_args("merge", CHECK, "editor")).await?;
        let (stream, reply) = accept(listener).await?;
        assert_eq!(tool_result(&reply)?["exit_code"], 0, "{reply}");
        fs::write(fixture.source().join("check-input"), "stale\n")?;
        tool(stream, "agent_accept", json!({"id":"editor"})).await?;
        let (stream, reply) = accept(listener).await?;
        assert!(tool_result(&reply)?["error"].as_str().is_some_and(|s| s.contains("inputs changed")), "{reply}");
        fs::write(fixture.source().join("check-input"), "ready\n")?;
        fs::write(fixture.source().join("change-during-check"), "")?;
        tool(stream, "shell", project_check_args("merge", CHECK, "editor")).await?;
        let (stream, reply) = accept(listener).await?;
        assert_eq!(tool_result(&reply)?["exit_code"], 0);
        fs::remove_file(fixture.source().join("change-during-check"))?;
        fs::write(fixture.source().join("check-input"), "ready\n")?;
        tool(stream, "agent_accept", json!({"id":"editor"})).await?;
        let (stream, reply) = accept(listener).await?;
        assert!(tool_result(&reply)?["error"].as_str().is_some_and(|s| s.contains("inputs changed")));
        tool(stream, "shell", project_check_args("merge", CHECK, "editor")).await?;
        let (stream, reply) = accept(listener).await?;
        assert!(tool_result(&reply)?["check_id"].is_i64(), "{reply}");
        tool(stream, "team_board", json!({})).await?;
        let (stream, _) = accept(listener).await?;
        tool(stream, "agent_accept", json!({"id":"editor"})).await?;
        let (stream, reply) = accept(listener).await?;
        let result = tool_result(&reply)?;
        let hash = result["error"]
            .as_str()
            .and_then(|s| s.split_once("reviewed_revision="))
            .map(|(_, s)| &s[..64])
            .ok_or("expected explicit integration review")?;
        tool(
            stream,
            "agent_accept",
            json!({"id":"editor","reviewed_revision":hash}),
        )
        .await?;
        let (stream, reply) = accept(listener).await?;
        assert_eq!(tool_result(&reply)?["published"], true);
        complete(stream, "stop").await?;
        run.wait().await?;
        assert!(integrated()?);
        fs::write(&current, "worker\n")?;
        assert!(!integrated()?, "missing IDE edit must fail the independent check");
        assert_eq!(
            fs::read(fixture.source().join(".git/index"))?,
            fixture.index
        );
        Ok::<_, Box<dyn Error>>(())
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn manually_integrated_rename_requires_both_paths_and_a_checked_revision()
-> Result<(), Box<dyn Error>> {
    use agentor_runtime::{application::SessionServices, interactive::InteractiveSessions};
    let fixture = Fixture::with_repository(true).await?;
    let root = fixture.source();
    fs::remove_file(root.join("file"))?;
    fs::write(root.join("old.rs"), "original\n")?;
    let (_interactive, view) = InteractiveSessions::open(
        fixture.options()?.source,
        SessionServices::default(),
        Some(PermissionMode::Bypass),
    )?;
    timeout(Duration::from_secs(30), async {
        let run = view.session.send_message("Integrate a rename".into())?;
        let listener = &fixture.listener;
        let (stream, _) = accept(listener).await?;
        tool(
            stream,
            "team_add",
            json!({"id":"rename","expected_result":"rename file"}),
        )
        .await?;
        let (stream, _) = accept(listener).await?;
        tool(
            stream,
            "agent_start",
            json!({"id":"editor","item":"rename","prompt":"Rename","paths":["old.rs"]}),
        )
        .await?;
        let (owner, worker) = started(listener).await?;
        let result = tool_result(&owner.1)?;
        let checkout = Path::new(result["work"]["checkout"].as_str().ok_or("no checkout")?);
        assert!(!checkout.join("file").exists());
        fs::rename(checkout.join("old.rs"), checkout.join("new.rs"))?;
        tool(owner.0, "agent_wait", json!({"id":"editor"})).await?;
        complete(worker.0, "stop").await?;
        let (stream, reply) = accept(listener).await?;
        assert_eq!(
            tool_result(&reply)?["work"]["changed_paths"],
            json!(["new.rs", "old.rs"])
        );
        fs::copy(root.join("old.rs"), root.join("new.rs"))?;
        let mut args = json!({"id":"editor","additional_paths":["new.rs"]});
        #[cfg(windows)]
        const CHECK: &str =
            "if ((Test-Path old.rs) -or (Get-Content new.rs) -cne 'original') { exit 1 }";
        #[cfg(not(windows))]
        const CHECK: &str = "test ! -e old.rs && grep -Fx original new.rs";
        write_checks(&fixture, &[("rename", CHECK, &[])])?;
        tool(
            stream,
            "shell",
            project_check_args("rename", CHECK, "editor"),
        )
        .await?;
        let (stream, _) = accept(listener).await?;
        tool(stream, "agent_accept", args.clone()).await?;
        let (stream, reply) = accept(listener).await?;
        assert!(
            tool_result(&reply)?["error"]
                .as_str()
                .is_some_and(|s| s.contains("presence"))
        );
        fs::remove_file(root.join("old.rs"))?;
        tool(
            stream,
            "shell",
            project_check_args("rename", CHECK, "editor"),
        )
        .await?;
        let (stream, _) = accept(listener).await?;
        tool(stream, "agent_accept", args.clone()).await?;
        let (stream, reply) = accept(listener).await?;
        let result = tool_result(&reply)?;
        let (_, hash) = result["error"]
            .as_str()
            .and_then(|s| s.split_once("reviewed_revision="))
            .ok_or("missing manual review")?;
        args["reviewed_revision"] = json!(hash);
        tool(stream, "agent_accept", args).await?;
        let (stream, reply) = accept(listener).await?;
        assert_eq!(tool_result(&reply)?["manual_integration"], true);
        tool(
            stream,
            "agent_publish",
            json!({"id":"editor","additional_paths":["new.rs"]}),
        )
        .await?;
        let (stream, reply) = accept(listener).await?;
        assert!(tool_result(&reply)?["error"].is_string());
        complete(stream, "stop").await?;
        run.wait().await?;
        assert_eq!(fs::read(root.join(".git/index"))?, fixture.index);
        Ok::<_, Box<dyn Error>>(())
    })
    .await??;
    Ok(())
}

#[cfg(windows)]
const BODY_CHECK: &str = "if ((Get-Content file) -cnotcontains 'agent body') { exit 1 }";
#[cfg(not(windows))]
const BODY_CHECK: &str = "grep -Fx 'agent body' file";

fn write_checks(fixture: &Fixture, profiles: &[(&str, &str, &[&str])]) -> io::Result<()> {
    let root = fixture.source();
    let config: serde_json::Map<String, Value> = profiles
        .iter()
        .map(|(name, script, inputs)| {
            (
                (*name).into(),
                json!({"script":script,"criteria":[0],"inputs":inputs}),
            )
        })
        .collect();
    fs::create_dir_all(root.join(".agentor"))?;
    fs::write(
        root.join(".agentor/checks.json"),
        serde_json::to_vec(&config)?,
    )?;
    approve_fixture_checks(fixture).map_err(|error| io::Error::other(error.to_string()))
}

fn approve_fixture_checks(fixture: &Fixture) -> Result<(), Box<dyn Error>> {
    use agentor_runtime::coordination::{approve_check_contract, inspect_check_contract};
    let root = agentor_runtime::project_data::workspace(fixture.source(), false)?;
    let (digest, _) = inspect_check_contract(&root)?;
    approve_check_contract(&root, fixture.directory.path(), &digest)
}

fn project_check_args(name: &str, script: &str, worker: &str) -> Value {
    json!({"script":script,"check":name,"check_worker":worker})
}

async fn verify_interactive_delegation(in_git: bool) -> Result<(), Box<dyn Error>> {
    use agentor_runtime::{application::SessionServices, interactive::InteractiveSessions};
    let fixture = Fixture::with_repository(in_git).await?;
    let options = fixture.options()?.source;
    let (interactive, view) = InteractiveSessions::open(
        options,
        SessionServices::default(),
        Some(PermissionMode::Bypass),
    )?;
    let run = view.session.send_message("Coordinate this change".into())?;
    let model = async {
        let (stream, _) = accept(&fixture.listener).await?;
        tool(
            stream,
            "team_add",
            json!({"id":"body","expected_result":"Edit body"}),
        )
        .await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert_eq!(tool_result(&reply)?["status"], "added");
        tool(
            stream,
            "agent_start",
            json!({"id":"editor-1","prompt":"Edit body","item":"body","paths":["file"]}),
        )
        .await?;
        let (owner, worker) = started(&fixture.listener).await?;
        assert_eq!(tool_result(&owner.1)?["status"], "started");
        tool(
            owner.0,
            "team_add",
            json!({"id":"footer","expected_result":"Edit footer"}),
        )
        .await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert_eq!(tool_result(&reply)?["status"], "added");
        tool(
            stream,
            "agent_start",
            json!({"id":"editor-2","prompt":"Edit footer","item":"footer","paths":["file"]}),
        )
        .await?;
        let (owner, other) = started(&fixture.listener).await?;
        let (worker, reply) = fixture.edit(worker.0, "old body", "agent body").await?;
        assert_eq!(tool_result(&reply)?["status"], "edited");
        let (other, reply) = fixture.edit(other.0, "old footer", "agent footer").await?;
        assert_eq!(tool_result(&reply)?["status"], "edited");
        fs::write(
            fixture.source().join("file"),
            INITIAL.replace("working header", "IDE header"),
        )?;
        tool(owner.0, "agent_wait", json!({"id":"editor-1"})).await?;
        complete(worker, "stop").await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert_eq!(tool_result(&reply)?["work"]["ready"], true);
        tool(stream, "team_board", json!({})).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert_eq!(tool_result(&reply)?["items"][0]["status"], "submitted");
        tool(
            stream,
            "team_accept",
            json!({"id":"editor-1", "item":"body"}),
        )
        .await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert!(tool_result(&reply)?["error"].is_string());
        tool(stream, "agent_publish", json!({"id":"editor-1"})).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert!(
            tool_result(&reply)?["work"]["change_set"].is_string(),
            "{reply}"
        );
        tool(stream, "agent_wait", json!({"id":"editor-2"})).await?;
        complete(other, "stop").await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert_eq!(tool_result(&reply)?["work"]["ready"], true);
        let file = fixture.source().join("file");
        let before = fs::read_to_string(&file)?;
        let overlapping = before.replace("old footer", "IDE footer");
        fs::write(&file, &overlapping)?;
        tool(stream, "agent_publish", json!({"id":"editor-2"})).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert!(
            tool_result(&reply)?["error"]
                .as_str()
                .is_some_and(|error| error.contains("conflict")),
            "{reply}"
        );
        assert_eq!(fs::read_to_string(&file)?, overlapping);
        fs::write(&file, before)?;
        tool(stream, "agent_publish", json!({"id":"editor-2"})).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert!(
            tool_result(&reply)?["work"]["change_set"].is_string(),
            "{reply}"
        );
        tool(
            stream,
            "team_rework",
            json!({"id":"editor-1", "item":"body"}),
        )
        .await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert!(tool_result(&reply)?["error"].is_string());
        let mut stream = stream;
        let body = BODY_CHECK;
        #[cfg(windows)]
        let footer = "if ((Get-Content file) -cnotcontains 'agent footer') { exit 1 }";
        #[cfg(not(windows))]
        let footer = "grep -Fx 'agent footer' file";
        if in_git {
            write_checks(&fixture, &[("body", body, &[]), ("footer", footer, &[])])?;
        }
        for (id, name, script) in [("editor-1", "body", body), ("editor-2", "footer", footer)] {
            let args = if in_git {
                project_check_args(name, script, id)
            } else {
                json!({"script":script})
            };
            tool(stream, "shell", args).await?;
            let (next, reply) = accept(&fixture.listener).await?;
            assert_eq!(tool_result(&reply)?["exit_code"], 0, "{reply}");
            stream = next;
            tool(stream, "agent_accept", json!({"id":id})).await?;
            let (next, reply) = accept(&fixture.listener).await?;
            assert_eq!(tool_result(&reply)?["published"], true, "{reply}");
            stream = next;
        }
        complete(stream, "stop").await
    };
    let (outcome, model) = timeout(Duration::from_secs(20), async {
        tokio::join!(run.wait(), model)
    })
    .await?;
    model?;
    outcome?;
    assert_eq!(
        fs::read_to_string(fixture.source().join("file"))?,
        EDITED
            .replace("working header", "IDE header")
            .replace("old footer", "agent footer")
    );
    if in_git {
        assert_eq!(
            fs::read(fixture.source().join(".git/index"))?,
            fixture.index
        );
    } else {
        assert!(!fixture.source().join(".git").exists());
    }
    let local = fixture.source().join(".agentor/local");
    let saved = agentor_runtime::saved_sessions::SavedSessions::new(
        fixture.source(),
        local.join("sessions.sqlite3"),
    )?;
    let first = saved
        .external_actions(&interactive.current().id)?
        .into_iter()
        .find_map(|action| action.publication.filter(|p| p.work_item == "body"))
        .ok_or("missing body publication")?;
    let mut history = FileHistory::open(
        local.join("history.sqlite3"),
        local.join("versions.sqlite3"),
        HistoryWorkspaceId::new("project")?,
    )?;
    assert!(matches!(
        history.reverse(
            Reversal::Undo,
            &view.workspace,
            fixture.options()?.source.policy,
            agentor_storage::ChangeSetId::new(first.change_set)?,
            &fixture.paths[0]
        )?,
        HistoryMutation::Applied(_)
    ));
    assert_eq!(
        fs::read_to_string(fixture.source().join("file"))?,
        INITIAL
            .replace("working header", "IDE header")
            .replace("old footer", "agent footer")
    );
    Ok(())
}

#[tokio::test]
async fn managed_publication_creates_and_deletes_selected_files_with_history()
-> Result<(), Box<dyn Error>> {
    for in_git in [true, false] {
        verify_managed_file_transitions(in_git).await?;
    }
    Ok(())
}

async fn verify_managed_file_transitions(in_git: bool) -> Result<(), Box<dyn Error>> {
    use agentor_runtime::{application::SessionServices, interactive::InteractiveSessions};
    let fixture = Fixture::with_repository(in_git).await?;
    let mut options = fixture.options()?.source;
    options.policy = PermissionPolicy::new(
        PermissionMode::ReadWrite,
        DeletionPolicy::RequireConfirmation,
        WorkspaceTrust::Trusted,
    );
    let (interactive, view) = InteractiveSessions::open(
        options,
        SessionServices::default(),
        Some(PermissionMode::ReadWrite),
    )?;
    let run = view.session.send_message("Replace the old file".into())?;
    let permissions = view.session.permissions();
    let approve_delete = async |late_edit: bool| {
        let mut updates = permissions.subscribe();
        let mut requests = updates.snapshot();
        while requests.is_empty() {
            requests = updates
                .changed()
                .await
                .ok_or_else(|| io::Error::other("permission queue closed"))?;
        }
        let [request] = requests.as_slice() else {
            panic!("expected one deletion request")
        };
        let expected = fixture.source().canonicalize()?.join("file");
        assert!(
            matches!(&request.operation, agentor_runtime::PermissionOperation::DeleteFile { path, .. } if path == &expected),
            "unexpected operation: {:?}",
            request.operation
        );
        if late_edit {
            fs::write(&expected, "IDE edit during confirmation")?;
        }
        permissions
            .resolve(request.id, agentor_runtime::PermissionResponse::Approve)
            .map_err(io::Error::other)
    };
    let model = async {
        let (stream, _) = accept(&fixture.listener).await?;
        tool(
            stream,
            "team_add",
            json!({"id":"replace","expected_result":"Replace the file"}),
        )
        .await?;
        let (stream, _) = accept(&fixture.listener).await?;
        tool(stream, "agent_start", json!({"id":"editor","prompt":"Replace the file","item":"replace","paths":["file","new.txt"]})).await?;
        let (owner, worker) = started(&fixture.listener).await?;
        let report = tool_result(&owner.1)?;
        let checkout = Path::new(
            report["work"]["checkout"]
                .as_str()
                .ok_or_else(|| io::Error::other("missing checkout"))?,
        );
        fs::remove_file(checkout.join("file"))?;
        fs::write(checkout.join("new.txt"), "result\n")?;
        tool(owner.0, "agent_wait", json!({"id":"editor"})).await?;
        complete(worker.0, "stop").await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert_eq!(tool_result(&reply)?["work"]["ready"], true);
        // An IDE edit blocks the entire batch, including the independent creation.
        fs::write(fixture.source().join("file"), "IDE edit")?;
        tool(stream, "agent_publish", json!({"id":"editor"})).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert!(
            tool_result(&reply)?["error"]
                .as_str()
                .is_some_and(|s| s.contains("conflict")),
            "{reply}"
        );
        assert!(!fixture.source().join("new.txt").exists());
        fs::write(fixture.source().join("file"), INITIAL)?;
        tool(stream, "agent_publish", json!({"id":"editor"})).await?;
        approve_delete(true).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert!(tool_result(&reply)?["error"].is_string(), "{reply}");
        assert_eq!(
            fs::read_to_string(fixture.source().join("file"))?,
            "IDE edit during confirmation"
        );
        assert!(!fixture.source().join("new.txt").exists());
        fs::write(fixture.source().join("file"), INITIAL)?;
        tool(stream, "agent_publish", json!({"id":"editor"})).await?;
        approve_delete(false).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert!(
            tool_result(&reply)?["work"]["change_set"].is_string(),
            "{reply}"
        );
        complete(stream, "stop").await
    };
    let (result, model) = timeout(Duration::from_secs(20), async {
        tokio::join!(run.wait(), model)
    })
    .await?;
    model?;
    result?;
    assert!(!fixture.source().join("file").exists());
    assert_eq!(
        fs::read_to_string(fixture.source().join("new.txt"))?,
        "result\n"
    );
    if in_git {
        assert_eq!(
            fs::read(fixture.source().join(".git/index"))?,
            fixture.index
        );
    }
    let local = fixture.source().join(".agentor/local");
    let saved = agentor_runtime::saved_sessions::SavedSessions::new(
        fixture.source(),
        local.join("sessions.sqlite3"),
    )?;
    let publication = saved
        .external_actions(&interactive.current().id)?
        .into_iter()
        .find_map(|entry| entry.publication)
        .ok_or("missing publication")?;
    let history = agentor_storage::FileHistoryStore::open(local.join("history.sqlite3"))?;
    let changes = history.change_set(
        &HistoryWorkspaceId::new("project")?,
        &agentor_storage::ChangeSetId::new(publication.change_set)?,
    )?;
    let changes: Vec<_> = changes.into_iter().map(|entry| entry.change).collect();
    assert!(matches!(
        changes.as_slice(),
        [
            agentor_storage::FileChange::Deleted { .. },
            agentor_storage::FileChange::Created { .. }
        ]
    ));
    Ok(())
}

#[tokio::test]
async fn cancelled_implementation_worker_cannot_publish() -> Result<(), Box<dyn Error>> {
    use agentor_runtime::{application::SessionServices, interactive::InteractiveSessions};
    let fixture = Fixture::new().await?;
    let (_interactive, view) = InteractiveSessions::open(
        fixture.options()?.source,
        SessionServices::default(),
        Some(PermissionMode::ReadWrite),
    )?;
    let policy = fixture.options()?.source.policy;
    let run = view.session.send_message("Delegate one edit".into())?;
    let model = async {
        let (stream, _) = accept(&fixture.listener).await?;
        tool(
            stream,
            "team_add",
            json!({"id":"body","expected_result":"Edit body"}),
        )
        .await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert_eq!(tool_result(&reply)?["status"], "added");
        tool(
            stream,
            "agent_start",
            json!({"id":"editor","prompt":"Edit body","item":"body","paths":["file"]}),
        )
        .await?;
        let (owner, worker) = started(&fixture.listener).await?;
        let (worker, reply) = fixture.edit(worker.0, "old body", "agent body").await?;
        assert_eq!(tool_result(&reply)?["status"], "edited");
        let diff = json!({"id":"editor","path":"file"});
        tool(owner.0, "agent_diff", diff.clone()).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        let preview = tool_result(&reply)?;
        assert_eq!(preview["source"], "checkout", "{preview}");
        assert_eq!(preview["partial"], true);
        assert_eq!(preview["base"], INITIAL);
        assert_eq!(preview["proposed"], EDITED);
        let owner = view.session.coordination();
        let id = AgentInstanceId("editor".into());
        let changes = owner
            .worker_review(&id, policy, None)
            .map_err(io::Error::other)?;
        assert_eq!(changes["changed_paths"], json!(["file"]), "{changes}");
        assert_eq!(
            owner
                .worker_review(&id, policy, Some(("file", 0)))
                .map_err(io::Error::other)?,
            preview
        );
        view.session
            .coordination()
            .cancel(&AgentInstanceId("editor".into()))
            .await
            .map_err(io::Error::other)?;
        drop(worker);
        tool(stream, "agent_status", json!({"id":"editor"})).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        let work = &tool_result(&reply)?["work"];
        assert_eq!(work["execution"]["status"], "cancelled", "{work}");
        assert_eq!(work["source"], "checkpoint");
        assert_eq!(work["changed_paths"], json!(["file"]));
        assert_eq!(work["ready"], false);
        assert_eq!(work["accepted"], false);
        tool(stream, "agent_diff", diff).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert_eq!(tool_result(&reply)?["revision"], preview["revision"]);
        tool(stream, "agent_publish", json!({"id":"editor"})).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert!(
            tool_result(&reply)?["error"]
                .as_str()
                .is_some_and(|error| error.contains("no publishable")),
            "{reply}"
        );
        tool(stream, "team_rework", json!({"id":"editor","item":"body"})).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert_eq!(tool_result(&reply)?["status"], "ready", "{reply}");
        tool(
            stream,
            "agent_start",
            json!({"id":"replacement","prompt":"Rework body","item":"body","paths":["file"]}),
        )
        .await?;
        let (owner, worker) = started(&fixture.listener).await?;
        let (worker, reply) = fixture.edit(worker.0, "old body", "agent body").await?;
        assert_eq!(tool_result(&reply)?["status"], "edited");
        tool(owner.0, "agent_wait", json!({"id":"replacement"})).await?;
        complete(worker, "stop").await?;
        let (stream, _) = accept(&fixture.listener).await?;
        tool(stream, "agent_publish", json!({"id":"replacement"})).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert!(
            tool_result(&reply)?["work"]["change_set"].is_string(),
            "{reply}"
        );
        complete(stream, "stop").await
    };
    let (outcome, model) = timeout(Duration::from_secs(20), async {
        tokio::join!(run.wait(), model)
    })
    .await?;
    model?;
    outcome?;
    assert_eq!(fs::read_to_string(fixture.source().join("file"))?, EDITED);
    Ok(())
}

#[tokio::test]
async fn failed_worker_checkpoint_survives_reopen_and_late_edits() -> Result<(), Box<dyn Error>> {
    use agentor_runtime::{application::SessionServices, interactive::InteractiveSessions};
    let fixture = Fixture::with_repository(false).await?;
    let open = || {
        InteractiveSessions::open(
            fixture.options()?.source,
            SessionServices::default(),
            Some(PermissionMode::ReadWrite),
        )
    };
    let (interactive, view) = open()?;
    let number = interactive.current().number;
    let run = view.session.send_message("Delegate body".into())?;
    let model = async {
        let (stream, _) = accept(&fixture.listener).await?;
        tool(
            stream,
            "team_add",
            json!({"id":"body","expected_result":"Edit body"}),
        )
        .await?;
        let (stream, _) = accept(&fixture.listener).await?;
        tool(
            stream,
            "agent_start",
            json!({"id":"editor","prompt":"Edit body","item":"body","paths":["file"]}),
        )
        .await?;
        let (owner, worker) = started(&fixture.listener).await?;
        let (worker, _) = fixture.edit(worker.0, "old body", "agent body").await?;
        tool(owner.0, "agent_wait", json!({"id":"editor"})).await?;
        complete(worker, "length").await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        let result = tool_result(&reply)?;
        assert_eq!(result["attempt"]["status"], "failed", "{result}");
        assert_eq!(result["work"]["review"], "partial");
        let checkout = result["work"]["checkout"]
            .as_str()
            .ok_or_else(|| io::Error::other("missing checkout"))?;
        fs::write(Path::new(checkout).join("file"), "late checkout edit")?;
        complete(stream, "stop").await
    };
    let (result, model) = timeout(Duration::from_secs(20), async {
        tokio::join!(run.wait(), model)
    })
    .await?;
    result?;
    model?;
    drop(view);
    drop(interactive);
    fs::write(fixture.source().join("file"), "new user edit")?;
    let (mut reopened, view) = open()?;
    let view = if reopened.current().number == number {
        view
    } else {
        reopened.switch(number)?
    };
    let run = view
        .session
        .send_message("Inspect the failed edit".into())?;
    let model = async {
        let (stream, _) = accept(&fixture.listener).await?;
        tool(stream, "agent_diff", json!({"id":"editor","path":"file"})).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        let diff = tool_result(&reply)?;
        assert_eq!(diff["source"], "checkpoint", "{diff}");
        assert_eq!(diff["base"], INITIAL);
        assert_eq!(diff["current"], "new user edit");
        assert_eq!(diff["proposed"], EDITED);
        let mut stream = stream;
        for action in ["agent_publish", "agent_accept"] {
            tool(stream, action, json!({"id":"editor"})).await?;
            let (next, reply) = accept(&fixture.listener).await?;
            assert!(tool_result(&reply)?["error"].is_string(), "{reply}");
            stream = next;
        }
        complete(stream, "stop").await
    };
    let (result, model) = timeout(Duration::from_secs(20), async {
        tokio::join!(run.wait(), model)
    })
    .await?;
    result?;
    model?;
    assert_eq!(
        fs::read_to_string(fixture.source().join("file"))?,
        "new user edit"
    );
    Ok(())
}

#[tokio::test]
async fn resumes_saved_worker_question_with_original_baseline() -> Result<(), Box<dyn Error>> {
    use agentor_runtime::{
        application::SessionServices, interactive::InteractiveSessions, team::AgentInstanceId,
    };
    for (in_git, commit_only) in [(true, false), (false, false), (true, true)] {
        let fixture = Fixture::with_repository(in_git).await?;
        if commit_only {
            fs::create_dir(fixture.source().join("src"))?;
            fs::write(fixture.source().join("src/lib.rs"), "source\n")?;
            git(fixture.source(), &["add", "file", "src"])?;
            git(
                fixture.source(),
                &["commit", "-qm", "clean worker baseline"],
            )?;
        }
        let path = if commit_only { "src" } else { "file" };
        let additional = if commit_only { vec!["file"] } else { vec![] };
        let open = || {
            InteractiveSessions::open(
                fixture.options()?.source,
                SessionServices::default(),
                Some(PermissionMode::ReadWrite),
            )
        };
        let (interactive, view) = open()?;
        let number = interactive.current().number;
        let goal = view
            .session
            .set_goal("Publish and verify the edited body")?;
        let owner = view.session.coordination();
        let id = AgentInstanceId("editor".into());
        let run = view.session.send_message("Delegate body".into())?;
        let model = async {
            let (stream, _) = accept(&fixture.listener).await?;
            tool(
                stream,
                "team_add",
                json!({"id":"body","expected_result":"Edit body"}),
            )
            .await?;
            let (stream, _) = accept(&fixture.listener).await?;
            tool(
                stream,
                "agent_start",
                json!({"id":"editor","prompt":"Edit body","item":"body","paths":[path]}),
            )
            .await?;
            let (coordinator, worker) = started(&fixture.listener).await?;
            let (worker, _) = fixture.edit(worker.0, "old body", "agent body").await?;
            tool(coordinator.0, "agent_wait", json!({"id":"editor"})).await?;
            send(worker, json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"call-question","type":"function","function":{"name":"question","arguments":"{\"question\":\"Continue?\"}"}},
                {"index":1,"id":"call-unplayed","type":"function","function":{"name":"edit","arguments":"{\"path\":\"file\",\"old_text\":\"agent body\",\"new_text\":\"replayed body\"}"}}
            ]},"finish_reason":"tool_calls"}]})).await?;
            let (stream, _) = accept(&fixture.listener).await?;
            complete(stream, "stop").await
        };
        timeout(Duration::from_secs(20), async {
            model.await?;
            run.wait().await?;
            Ok::<_, Box<dyn Error>>(())
        })
        .await??;
        let agentor_protocol::SessionPhase::WaitingForAnswer(question) = owner
            .list()?
            .into_iter()
            .find(|member| member.member.instance_id == id)
            .ok_or("missing worker")?
            .phase
        else {
            return Err("missing pending question".into());
        };
        owner.close(&id)?;
        drop(owner);
        drop(view);
        drop(interactive);
        let (mut reopened, view) = open()?;
        let view = if reopened.current().number == number {
            view
        } else {
            reopened.switch(number)?
        };
        view.session.set_permission_mode(PermissionMode::Bypass)?;
        let owner = view.session.coordination();
        assert!(
            owner
                .answer(&id, agentor_protocol::QuestionId(question.id.0 + 1), "yes")
                .is_err()
        );
        owner.answer(&id, question.id, "yes")?;
        timeout(Duration::from_secs(20), async {
            let (stream, request) = accept(&fixture.listener).await?;
            let request = request.to_string();
            assert!(
                request.contains("yes") && request.contains("interrupted"),
                "{request}"
            );
            send(stream, json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"call-followup-question","type":"function","function":{"name":"question","arguments":"{\"question\":\"Use the edited body?\"}"}}
            ]},"finish_reason":"tool_calls"}]})).await?;
            let second = owner.wait(&id).await?;
            let agentor_protocol::SessionPhase::WaitingForAnswer(second) = second.snapshot.phase
            else {
                return Err("missing second question".into());
            };
            assert_ne!(question.id, second.id);
            owner.answer(&id, second.id, "use it")?;
            let (stream, request) = accept(&fixture.listener).await?;
            assert!(request.to_string().contains("use it"), "{request}");
            complete(stream, "stop").await?;
            owner.wait(&id).await?;
            Ok::<_, Box<dyn Error>>(())
        })
        .await??;
        assert_eq!(fs::read_to_string(fixture.source().join("file"))?, INITIAL);
        let saved = agentor_runtime::saved_sessions::SavedSessions::new(
            fixture.source(),
            fixture.source().join(".agentor/local/sessions.sqlite3"),
        )?;
        let attempts: Vec<_> = saved
            .external_actions(&reopened.current().id)?
            .into_iter()
            .filter(|attempt| {
                attempt.executor.as_deref() == Some("editor")
                    && attempt.kind
                        == agentor_runtime::saved_sessions::ExternalActionKind::AgentTurn
            })
            .collect();
        let [first, second, last] = attempts.as_slice() else {
            return Err(format!("expected three worker attempts, got {attempts:?}").into());
        };
        assert_eq!(second.parent_id, Some(first.id));
        assert_eq!(second.question_id, first.opened_question_id);
        assert_eq!(last.parent_id, Some(second.id));
        assert_eq!(last.question_id, second.opened_question_id);
        assert_eq!(last.goal, Some((goal.id, goal.revision)));
        let script = BODY_CHECK;
        write_checks(&fixture, &[("body", script, &["file"])])?;
        let run = view.session.send_message("Publish saved body".into())?;
        timeout(Duration::from_secs(60), async {
            let (stream, _) = accept(&fixture.listener).await?;
            tool(
                stream,
                "agent_publish",
                json!({"id":"editor", "additional_paths":additional}),
            )
            .await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            assert!(
                tool_result(&reply)?["work"]["change_set"].is_string(),
                "{reply}"
            );
            tool(stream, "team_receive", json!({"batch":true})).await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            let mail = tool_result(&reply)?;
            assert!(mail["messages"].as_array().is_some_and(|messages| messages.iter().any(|msg| {
                msg["body"].as_str().and_then(|body| serde_json::from_str::<Value>(body).ok())
                    .is_some_and(|body| body["status"] == "completed" && body["attempt"] == last.id && body["item"] == "body")
            })), "{reply}");
            tool(stream,"agent_wait",json!({"id":"editor"})).await?;
            let (stream, _) = accept(&fixture.listener).await?;
            tool(stream,"shell",json!({"script":script,"check":"body","check_worker":"editor"})).await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            assert_eq!(tool_result(&reply)?["exit_code"], 0, "{reply}");
            tool(stream,"session_goal",json!({"action":"revise","id":goal.id,"revision":goal.revision,"outcome":"Verify the published body again","constraints":[]})).await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            let revised = tool_result(&reply)?;
            assert_eq!(revised["goal"]["revision"], 2, "{revised}");
            let mut goal = goal.clone();
            goal.revision.0 = 2;
            tool(stream,"agent_accept",json!({"id":"editor"})).await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            let result = tool_result(&reply)?;
            let token = result["error"].as_str().and_then(|s|s.split_once("reviewed_revision="))
                .and_then(|(_,s)|s.get(..64)).ok_or_else(||format!("missing revision review: {result}"))?;
            let confirm = json!({"id":"editor","reviewed_revision":token});
            tool(stream,"agent_accept",confirm.clone()).await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            assert!(tool_result(&reply)?["error"].as_str().is_some_and(|s|s.contains("Rerun linked check")));
            tool(stream,"shell",json!({"script":script,"check":"body","check_worker":"editor"})).await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            assert_eq!(tool_result(&reply)?["exit_code"], 0, "{}",tool_result(&reply)?);
            tool(stream,"agent_accept",confirm).await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            assert_eq!(tool_result(&reply)?["accepted"], true, "{}",tool_result(&reply)?);
            fs::write(fixture.source().join("file"), format!("{EDITED}late edit\n"))?;
            tool(stream,"shell",json!({"script":script,"check":"body"})).await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            assert_eq!(tool_result(&reply)?["exit_code"], 0, "{reply}");
            let check = tool_result(&reply)?["check_id"].as_i64().ok_or("missing check attempt")?;
            tool(stream,"session_goal",json!({"action":"verify","id":goal.id,"revision":goal.revision,"passed":true,"coverage":["Checked the published body"],"evidence":"Unrelated goal check cannot refresh stale acceptance","check_ids":[check]})).await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            assert!(tool_result(&reply)?["error"].is_null(), "{reply}");
            tool(stream,"session_goal",json!({"action":"complete","id":goal.id,"revision":goal.revision})).await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            let result = tool_result(&reply)?;
            assert!(result["error"].as_str().is_some_and(|error| error.contains("check inputs changed")), "{result}");
            fs::write(fixture.source().join("file"), EDITED)?;
            let contract = fixture.source().join(".agentor/checks.json");
            let original_contract = fs::read(&contract)?;
            let replacement = "echo 'not a test'";
            fs::write(&contract, json!({"body":{"script":replacement,"criteria":[0],"inputs":["file"]}}).to_string())?;
            tool(stream,"shell",json!({"script":replacement,"check":"body","check_worker":"editor"})).await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            assert!(tool_result(&reply)?["error"].as_str().is_some_and(|error| error.contains("not approved")), "{reply}");
            approve_fixture_checks(&fixture)?;
            tool(stream,"shell",json!({"script":replacement,"check":"body","check_worker":"editor"})).await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            assert_eq!(tool_result(&reply)?["exit_code"], 0, "{reply}");
            let check = tool_result(&reply)?["check_id"].as_i64().ok_or("missing replacement check")?;
            tool(stream,"session_goal",json!({"action":"verify","id":goal.id,"revision":goal.revision,"passed":true,"coverage":["Published body"],"evidence":"Replacement check","check_ids":[check]})).await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            assert!(tool_result(&reply)?["error"].is_null(), "{reply}");
            tool(stream,"session_goal",json!({"action":"complete","id":goal.id,"revision":goal.revision})).await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            let result = tool_result(&reply)?;
            assert!(result["error"].as_str().is_some_and(|error| error.contains("changed its command")), "{result}");
            fs::write(contract, original_contract)?;
            tool(stream,"shell",json!({"script":script,"check":"body","check_worker":"editor"})).await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            assert_eq!(tool_result(&reply)?["exit_code"], 0, "{reply}");
            tool(stream,"session_goal",json!({"action":"checks"})).await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            let check = tool_result(&reply)?["checks"][0]["id"].as_i64().ok_or("missing check")?;
            tool(stream,"session_goal",json!({"action":"verify","id":goal.id,"revision":goal.revision,"passed":true,"coverage":["Checked the published body"],"evidence":"Project check matched agent body in the source file","check_ids":[check]})).await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            assert!(tool_result(&reply)?["error"].is_null(), "{reply}");
            tool(stream,"session_goal",json!({"action":"complete","id":goal.id,"revision":goal.revision})).await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            assert!(tool_result(&reply)?["error"].is_null(), "{reply}");
            complete(stream, "stop").await?;
            run.wait().await?;
            Ok::<_, Box<dyn Error>>(())
        })
        .await??;
        assert_eq!(
            view.session.goal()?.ok_or("missing goal")?.status,
            agentor_core::GoalStatus::Completed
        );
        assert_eq!(fs::read_to_string(fixture.source().join("file"))?, EDITED);
    }
    Ok(())
}

#[tokio::test]
async fn normally_completed_work_can_publish_after_reopening_the_dialogue()
-> Result<(), Box<dyn Error>> {
    verify_reopened_publication_and_cleanup(true).await
}

#[tokio::test]
async fn confirmed_plain_cleanup_preserves_changed_extra_and_replaced_entries()
-> Result<(), Box<dyn Error>> {
    verify_reopened_publication_and_cleanup(false).await
}

async fn verify_reopened_publication_and_cleanup(in_git: bool) -> Result<(), Box<dyn Error>> {
    use agentor_runtime::{application::SessionServices, interactive::InteractiveSessions};
    let fixture = Fixture::with_repository(in_git).await?;
    let open = || {
        InteractiveSessions::open(
            fixture.options()?.source,
            SessionServices::default(),
            Some(PermissionMode::ReadWrite),
        )
    };
    let (interactive, view) = open()?;
    let number = interactive.current().number;
    let owner_id = interactive.current().id.clone();
    let database = fixture.source().join(".agentor/local/sessions.sqlite3");
    let run = view.session.send_message("Delegate body".into())?;
    let model = async {
        let (stream, _) = accept(&fixture.listener).await?;
        tool(
            stream,
            "team_add",
            json!({"id":"body","expected_result":"Edit body"}),
        )
        .await?;
        let (stream, _) = accept(&fixture.listener).await?;
        tool(
            stream,
            "agent_start",
            json!({"id":"editor","prompt":"Edit body","item":"body","paths":["file"]}),
        )
        .await?;
        let (owner, worker) = started(&fixture.listener).await?;
        let checkout = tool_result(&owner.1)?["work"]["checkout"]
            .as_str()
            .ok_or_else(|| io::Error::other("missing checkout"))?
            .to_owned();
        let (_, assigned) = SessionStore::open(&database)
            .and_then(|store| store.load_team(b".", &owner_id))
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("missing assigned board"))?;
        let (worker, reply) = fixture.edit(worker.0, "old body", "agent body").await?;
        assert_eq!(tool_result(&reply)?["status"], "edited");
        tool(owner.0, "agent_wait", json!({"id":"editor"})).await?;
        complete(worker, "stop").await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert_eq!(tool_result(&reply)?["work"]["ready"], true);
        complete(stream, "stop").await?;
        Ok::<_, io::Error>((checkout, assigned))
    };
    let (result, checkout) = timeout(Duration::from_secs(20), async {
        tokio::join!(run.wait(), model)
    })
    .await?;
    result?;
    let (checkout, assigned) = checkout?;
    drop(view);
    drop(interactive);
    // Crash after the result and journal committed, before board submission.
    {
        let mut store = SessionStore::open(&database)?;
        let (revision, _) = store.load_team(b".", &owner_id)?.ok_or("missing board")?;
        store
            .save_team(b".", &owner_id, Some(revision), &assigned)?
            .ok_or("board conflict")?;
    }
    fs::write(
        Path::new(&checkout).join("file"),
        INITIAL.replace("old body", "late checkout edit"),
    )?;
    let (mut reopened, view) = open()?;
    let view = if reopened.current().number == number {
        view
    } else {
        reopened.switch(number)?
    };
    let run = view
        .session
        .send_message("Publish the saved result".into())?;
    let permissions = view.session.permissions();
    let approve_cleanup = || async {
        let mut updates = permissions.subscribe();
        let mut requests = updates.snapshot();
        while requests.is_empty() {
            requests = updates
                .changed()
                .await
                .ok_or_else(|| io::Error::other("permission queue closed"))?;
        }
        let [request] = requests.as_slice() else {
            panic!("expected one cleanup request")
        };
        assert!(
            matches!(&request.operation, agentor_runtime::PermissionOperation::DeleteFile { path, .. } if path == Path::new(&checkout))
        );
        permissions
            .resolve(request.id, agentor_runtime::PermissionResponse::Approve)
            .map_err(io::Error::other)
    };
    let model = async {
        let (stream, _) = accept(&fixture.listener).await?;
        tool(stream, "agent_status", json!({"id":"editor"})).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        let work = &tool_result(&reply)?["work"];
        assert_eq!(work["review"], "submitted", "{work}");
        assert_eq!(work["accepted"], false);
        assert_eq!(work["published"], false);
        // Listing a script in a profile does not make it read-only.
        fs::write(
            fixture.source().join(".agentor/checks.json"),
            json!({"body":{"script":"sh file","scripts":["file"],"criteria":[0],"inputs":[]}})
                .to_string(),
        )?;
        tool(stream, "agent_publish", json!({"id":"editor"})).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert!(
            tool_result(&reply)?["work"]["change_set"].is_string(),
            "{reply}"
        );
        tool(stream, "agent_publish", json!({"id":"editor"})).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert!(tool_result(&reply)?["error"].is_string(), "{reply}");
        // Model the durable history being available while an action outcome is not.
        let owner_id = &reopened.current().id;
        let key = serde_json::to_vec(&(owner_id.as_str(), "body"))?;
        let change_set = format!("work-item-{}", blake3::hash(&key));
        let database = fixture.source().join(".agentor/local/sessions.sqlite3");
        SessionStore::begin_external_action(
            &database, owner_id, b".",
            &serde_json::to_vec(&json!({"kind":"work_item_publication", "execution":"foreground", "executor":"editor", "publication":{"work_item":"body", "change_set":change_set}}))?,
        ).map_err(io::Error::other)?;
        tool(stream, "agent_status", json!({"id":"editor"})).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        let report = tool_result(&reply)?;
        assert_eq!(
            report["work"]["publication_status"]["status"],
            "outcome_unknown"
        );
        assert_eq!(
            report["work"]["publication_history"],
            json!({"status":"recorded", "change_set":change_set,"paths":["file"],"retry_safe":false})
        );
        assert_eq!(report["work"]["published"], false);
        tool(stream, "agent_accept", json!({"id":"editor"})).await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert!(
            tool_result(&reply)?["error"]
                .as_str()
                .is_some_and(|error| error.contains("ambiguous")),
            "{reply}"
        );
        tool(stream, "agent_cleanup", json!({"id":"editor"})).await?;
        approve_cleanup().await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert!(tool_result(&reply)?["error"].is_string(), "{reply}");
        let target = Path::new(&checkout);
        assert!(fs::read_to_string(target.join("file"))?.contains("late checkout edit"));
        let stream = if in_git {
            git(target, &["update-index", "--assume-unchanged", "file"])
                .map_err(|error| io::Error::other(error.to_string()))?;
            tool(stream, "agent_cleanup", json!({"id":"editor"})).await?;
            approve_cleanup().await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            assert!(
                tool_result(&reply)?["error"]
                    .as_str()
                    .is_some_and(|error| error.contains("Git may skip")),
                "{reply}"
            );
            assert!(fs::read_to_string(target.join("file"))?.contains("late checkout edit"));
            git(target, &["update-index", "--no-assume-unchanged", "file"])
                .map_err(|error| io::Error::other(error.to_string()))?;
            git(target, &["restore", "--", "file"])
                .map_err(|error| io::Error::other(error.to_string()))?;
            stream
        } else {
            fs::write(target.join("file"), INITIAL)?;
            let extra = target.join(".untracked");
            fs::write(&extra, "keep me")?;
            tool(stream, "agent_cleanup", json!({"id":"editor"})).await?;
            approve_cleanup().await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            assert!(tool_result(&reply)?["error"].is_string(), "{reply}");
            assert_eq!(fs::read_to_string(&extra)?, "keep me");
            assert_eq!(fs::read_to_string(target.join("file"))?, INITIAL);
            fs::remove_file(extra)?;

            let original = target.with_extension("original");
            fs::rename(target, &original)?;
            fs::create_dir(target)?;
            fs::write(target.join("file"), INITIAL)?;
            tool(stream, "agent_cleanup", json!({"id":"editor"})).await?;
            approve_cleanup().await?;
            let (stream, reply) = accept(&fixture.listener).await?;
            assert!(
                tool_result(&reply)?["error"]
                    .as_str()
                    .is_some_and(|error| error.contains("directory identity changed")),
                "{reply}"
            );
            assert_eq!(fs::read_to_string(target.join("file"))?, INITIAL);
            fs::remove_file(target.join("file"))?;
            fs::remove_dir(target)?;
            fs::rename(original, target)?;
            stream
        };
        let key = serde_json::to_vec(&(reopened.current().id.as_str(), "editor"))?;
        let lease = fs::OpenOptions::new().read(true).write(true).open(
            fixture
                .source()
                .join(".agentor/local")
                .join(format!("coding-lease-{}.lock", blake3::hash(&key))),
        )?;
        lease.try_lock().map_err(io::Error::from)?;
        tool(stream, "agent_cleanup", json!({"id":"editor"})).await?;
        approve_cleanup().await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert!(
            tool_result(&reply)?["error"]
                .as_str()
                .is_some_and(|error| error.contains("checkout lease")),
            "{reply}"
        );
        assert!(target.exists());
        drop(lease);
        tool(stream, "agent_cleanup", json!({"id":"editor"})).await?;
        approve_cleanup().await?;
        let (stream, reply) = accept(&fixture.listener).await?;
        assert_eq!(tool_result(&reply)?["status"], "removed", "{reply}");
        assert!(!Path::new(&checkout).exists());
        complete(stream, "stop").await
    };
    let (result, model) = timeout(Duration::from_secs(20), async {
        tokio::join!(run.wait(), model)
    })
    .await?;
    result?;
    model?;
    assert_eq!(fs::read_to_string(fixture.source().join("file"))?, EDITED);
    Ok(())
}

async fn started(listener: &TcpListener) -> io::Result<((TcpStream, Value), (TcpStream, Value))> {
    let first = accept(listener).await?;
    let owner_first = if let Ok(result) = tool_result(&first.1) {
        assert_eq!(result["status"], "started", "{result}");
        true
    } else {
        false
    };
    let second = accept(listener).await?;
    Ok(if owner_first {
        (first, second)
    } else {
        (second, first)
    })
}

const INITIAL: &str = "working header\nheader anchor 1\nheader anchor 2\nheader anchor 3\nheader anchor 4\nold body\nfooter anchor 1\nfooter anchor 2\nfooter anchor 3\nfooter anchor 4\nold footer\n";
const EDITED: &str = "working header\nheader anchor 1\nheader anchor 2\nheader anchor 3\nheader anchor 4\nagent body\nfooter anchor 1\nfooter anchor 2\nfooter anchor 3\nfooter anchor 4\nold footer\n";

#[tokio::test]
async fn durable_items_publish_once_with_independent_undo_and_no_index_writes()
-> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let session = fixture.create_board(None)?;
    let selection = |id: &str| WorkItemSelection {
        session_number: session.number,
        item: WorkItemId(id.into()),
    };
    let token = CancellationToken::new();
    let file = fixture.source().join("file");
    let first = fixture
        .plan_item(
            selection("body"),
            &fixture.checkout,
            "old body",
            "agent body",
            &token,
        )
        .await?;
    let stale = fixture
        .plan_item(
            selection("body"),
            &fixture.directory.path().join("stale"),
            "old body",
            "agent body",
            &token,
        )
        .await?;
    let duplicate = fixture
        .plan_item(
            selection("body"),
            &fixture.directory.path().join("duplicate"),
            "old body",
            "agent body",
            &token,
        )
        .await?;
    let denied = fixture
        .plan_item(
            selection("body"),
            &fixture.directory.path().join("denied"),
            "old body",
            "agent body",
            &token,
        )
        .await?;
    let policy = fixture.options()?.source.policy;
    assert_eq!(fs::read_to_string(&file)?, INITIAL);
    let read_only = policy.with_mode(PermissionMode::ReadOnly);
    assert!(matches!(
        denied.publish_confirmed(read_only, &token),
        Err(WorkItemRunError::Isolated(IsolatedRunError::Mode(
            PermissionMode::ReadOnly
        )))
    ));
    assert_eq!(fs::read_to_string(&file)?, INITIAL);
    fs::write(&file, INITIAL.replace("old body", "IDE body"))?;
    assert!(matches!(
        stale.publish_confirmed(policy, &token),
        Err(WorkItemRunError::Publication(
            SnapshotApplyWithHistoryError::Apply {
                source: SnapshotApplyError::DestinationChanged { .. },
                ..
            }
        ))
    ));
    assert_eq!(
        fs::read_to_string(&file)?,
        INITIAL.replace("old body", "IDE body")
    );
    fs::write(&file, INITIAL)?;
    let first_id = first
        .publish_confirmed(policy, &token)?
        .recorded_change_set
        .ok_or("missing first change set")?;
    let saved = agentor_runtime::saved_sessions::SavedSessions::new(
        fixture.source(),
        fixture.source().join(".agentor/local/sessions.sqlite3"),
    )?;
    let actions = saved.external_actions(&session.id)?;
    let [action] = actions.as_slice() else {
        panic!("expected only the confirmed publication: {actions:?}");
    };
    use agentor_runtime::saved_sessions::{ExternalActionKind, ExternalActionStatus};
    assert_eq!(action.kind, ExternalActionKind::WorkItemPublication);
    assert_eq!(action.status, ExternalActionStatus::Completed);
    assert_eq!(action.executor.as_deref(), Some("body-worker"));
    let publication = action.publication.as_ref().expect("publication metadata");
    assert_eq!(publication.work_item, "body");
    assert_eq!(publication.change_set, first_id.as_str());
    assert_eq!(fs::read_to_string(&file)?, EDITED);

    // The same file can contain disjoint contributions from separate assignments.
    let second = fixture
        .plan_item(
            selection("footer"),
            &fixture.directory.path().join("second"),
            "old footer",
            "second footer",
            &token,
        )
        .await?;
    let second_id = second
        .publish_confirmed(policy, &token)?
        .recorded_change_set
        .ok_or("missing second change set")?;
    assert_ne!(first_id, second_id);
    fs::write(
        &file,
        EDITED
            .replace("working header", "IDE header")
            .replace("old footer", "second footer"),
    )?;

    let local = fixture.source().join(".agentor/local");
    let mut history = FileHistory::open(
        local.join("history.sqlite3"),
        local.join("versions.sqlite3"),
        HistoryWorkspaceId::new("project")?,
    )?;
    let workspace = Workspace::new(fixture.source())?;
    assert!(matches!(
        history.reverse(
            Reversal::Undo,
            &workspace,
            policy,
            first_id,
            &fixture.paths[0]
        )?,
        HistoryMutation::Applied(_)
    ));
    let expected = INITIAL
        .replace("working header", "IDE header")
        .replace("old footer", "second footer");
    assert_eq!(fs::read_to_string(&file)?, expected);
    assert!(matches!(
        duplicate.publish_confirmed(policy, &token),
        Err(WorkItemRunError::AlreadyAttempted(_))
    ));
    let retry = fixture.directory.path().join("retry");
    let mut options = fixture.options()?;
    options.checkout = &retry;
    assert!(matches!(
        run_work_item(options, selection("body"), &token).await,
        Err(WorkItemRunError::AlreadyAttempted(_))
    ));
    assert!(!retry.exists());
    assert_eq!(fs::read_to_string(&file)?, expected);
    assert_eq!(
        fs::read(fixture.source().join(".git/index"))?,
        fixture.index
    );
    Ok(())
}

#[tokio::test]
async fn interrupted_work_item_reservation_blocks_replay_without_history()
-> Result<(), Box<dyn Error>> {
    verify_interrupted_reservation(InterruptedAt::Reservation).await
}

#[tokio::test]
async fn interrupted_publication_intent_blocks_replay_before_marker() -> Result<(), Box<dyn Error>>
{
    verify_interrupted_reservation(InterruptedAt::Intent).await
}

#[tokio::test]
async fn interrupted_publication_after_effect_preserves_ide_edit_without_replay()
-> Result<(), Box<dyn Error>> {
    verify_interrupted_reservation(InterruptedAt::FileWritten).await
}

enum InterruptedAt {
    Intent,
    Reservation,
    FileWritten,
}

async fn verify_interrupted_reservation(stage: InterruptedAt) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let session = fixture.create_board(None)?;
    let selection = || WorkItemSelection {
        session_number: session.number,
        item: WorkItemId("body".into()),
    };
    let token = CancellationToken::new();
    let plan = fixture
        .plan_item(
            selection(),
            &fixture.checkout,
            "old body",
            "agent body",
            &token,
        )
        .await?;
    // Simulate the durable state left by a crash before the history append.
    let key = serde_json::to_vec(&(session.id.as_str(), "body"))?;
    let local = fixture.source().join(".agentor/local");
    let change_set = format!("work-item-{}", blake3::hash(&key));
    if !matches!(stage, InterruptedAt::Reservation) {
        drop(SessionStore::begin_external_action(
            &local.join("sessions.sqlite3"),
            &session.id,
            b".",
            &serde_json::to_vec(&json!({
                "kind":"work_item_publication", "execution":"foreground", "executor":"editor",
                "publication":{"work_item":"body", "change_set":change_set}
            }))?,
        )?);
    }
    if !matches!(stage, InterruptedAt::Intent) {
        fs::File::create_new(local.join(format!("{change_set}.attempted")))?.sync_all()?;
    }
    let file = fixture.source().join("file");
    let expected = if matches!(stage, InterruptedAt::FileWritten) {
        fs::write(&file, EDITED)?;
        let edited = EDITED.replace("working header", "IDE after interruption");
        fs::write(&file, &edited)?;
        edited
    } else {
        INITIAL.to_owned()
    };
    assert!(matches!(
        plan.publish_confirmed(fixture.options()?.source.policy, &token),
        Err(WorkItemRunError::AlreadyAttempted(_))
    ));
    let replacement = fixture.directory.path().join("replacement");
    let mut options = fixture.options()?;
    options.checkout = &replacement;
    assert!(matches!(
        run_work_item(options, selection(), &token).await,
        Err(WorkItemRunError::AlreadyAttempted(_))
    ));
    assert!(!replacement.exists());
    assert_eq!(fs::read_to_string(fixture.checkout.join("file"))?, EDITED);
    assert_eq!(fs::read_to_string(&file)?, expected);
    if matches!(stage, InterruptedAt::FileWritten) {
        use agentor_runtime::saved_sessions::{ExternalActionStatus, SavedSessions};
        let saved = SavedSessions::new(fixture.source(), local.join("sessions.sqlite3"))?;
        let actions = saved.external_actions(&session.id)?;
        let [publication] = actions.as_slice() else {
            panic!("expected one unreconciled publication: {actions:?}");
        };
        assert_eq!(publication.status, ExternalActionStatus::OutcomeUnknown);
    }
    Ok(())
}

#[tokio::test]
async fn confirmed_publication_rejects_saved_goal_changes_before_writing()
-> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let session = fixture.create_board(Some(agentor_agents::WorkGoal { id: 1, revision: 1 }))?;
    let local = fixture.source().join(".agentor/local");
    let mut store = SessionStore::open(local.join("sessions.sqlite3"))?;
    let goal = |revision, status| -> Result<SessionPayload, serde_json::Error> {
        Ok(SessionPayload {
            version: 1,
            bytes: serde_json::to_vec(&json!({
                "root": ".", "messages": [], "goal": {
                    "id": 1, "revision": revision, "status": status,
                    "spec": {"outcome": "Make independent edits", "constraints": []}
                }
            }))?,
        })
    };
    let initial = goal(1, "active")?;
    let token = CancellationToken::new();
    let policy = fixture.options()?.source.policy;
    for (revision, status) in [(2, "active"), (2, "completed")] {
        store.save(&session.id, &initial)?;
        let result = fixture
            .plan_item(
                WorkItemSelection {
                    session_number: session.number,
                    item: WorkItemId("body".into()),
                },
                &fixture.directory.path().join(status),
                "old body",
                "agent body",
                &token,
            )
            .await?;
        let changed = goal(revision, status)?;
        store.save(&session.id, &changed)?;
        assert!(matches!(
            result.publish_confirmed(policy, &token),
            Err(WorkItemRunError::GoalChanged)
        ));
        assert_eq!(store.load(&session.id)?, Some(changed));
        assert_eq!(fs::read_to_string(fixture.source().join("file"))?, INITIAL);
        assert!(!local.join("history.sqlite3").exists());
        assert!(!local.join("isolated-publication.lock").exists());
    }
    Ok(())
}

#[tokio::test]
async fn applies_an_explicitly_approved_plan_from_a_configured_foreground_turn()
-> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let token = CancellationToken::new();
    let options = fixture.options()?;
    let model = async {
        let (stream, request) = fixture.after_edit().await?;
        assert_eq!(tool_result(&request)?["status"], "edited");
        fs::write(
            fixture.source().join("file"),
            INITIAL.replace("old footer", "IDE footer"),
        )?;
        complete(stream, "stop").await
    };
    let (result, model) = timeout(Duration::from_secs(20), async {
        tokio::join!(run_isolated(options, &token), model)
    })
    .await?;
    model?;
    let result = result?;
    assert_eq!(result.text.as_deref(), Some("Fixture finished"));
    assert_eq!(fs::read_to_string(result.checkout.join("file"))?, EDITED);
    let file = fixture.source().join("file");
    assert_eq!(
        fs::read_to_string(&file)?,
        INITIAL.replace("old footer", "IDE footer")
    );
    assert_eq!(
        result.transfer.paths().collect::<Vec<_>>(),
        [&fixture.paths[0]]
    );
    assert_eq!(result.transfer.publish()?, fixture.paths);
    assert_eq!(
        fs::read_to_string(file)?,
        EDITED.replace("old footer", "IDE footer")
    );
    assert_eq!(
        fs::read(fixture.source().join(".git/index"))?,
        fixture.index
    );
    Ok(())
}

#[tokio::test]
async fn retains_agent_edits_without_a_plan_on_question_incomplete_or_permission_request()
-> Result<(), Box<dyn Error>> {
    for finish in ["question", "length", "shell", "failure", "cancel"] {
        let fixture = Fixture::new().await?;
        let token = CancellationToken::new();
        let options = fixture.options()?;
        let model = async {
            let (mut stream, request) = fixture.after_edit().await?;
            assert_eq!(tool_result(&request)?["status"], "edited");
            match finish {
                "question" => tool(stream, "question", json!({"question":"Continue?"})).await,
                "shell" => tool(stream, "shell", json!({"script":"echo no > denied-marker"})).await,
                "failure" => stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await,
                "cancel" => {
                    token.cancel();
                    assert_eq!(stream.read(&mut [0]).await?, 0);
                    Ok(())
                }
                reason => complete(stream, reason).await,
            }
        };
        let (result, model) = timeout(Duration::from_secs(20), async {
            tokio::join!(run_isolated(options, &token), model)
        })
        .await?;
        model?;
        let Err(IsolatedRunError::AfterCheckout { checkout, source }) = result else {
            panic!("expected no publication plan for {finish}");
        };
        assert!(matches!(
            (finish, *source),
            ("question", IsolatedTurnError::WaitingForAnswer(_))
                | (
                    "length",
                    IsolatedTurnError::Incomplete(FinishReason::Length)
                )
                | ("shell", IsolatedTurnError::PermissionRequired)
                | (
                    "failure",
                    IsolatedTurnError::Runtime(RuntimeError::Session(_))
                )
                | (
                    "cancel",
                    IsolatedTurnError::Runtime(RuntimeError::Cancelled)
                )
        ));
        assert_eq!(fs::read_to_string(checkout.join("file"))?, EDITED);
        assert!(!checkout.join("denied-marker").exists());
        assert_eq!(fs::read_to_string(fixture.source().join("file"))?, INITIAL);
    }
    Ok(())
}

#[tokio::test]
async fn rejects_missing_trust_and_non_read_write_without_creating_a_checkout()
-> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let token = CancellationToken::new();
    for (mode, trust) in [
        (PermissionMode::ReadWrite, WorkspaceTrust::Undecided),
        (PermissionMode::ReadWrite, WorkspaceTrust::Untrusted),
        (PermissionMode::ReadOnly, WorkspaceTrust::Trusted),
        (PermissionMode::Bypass, WorkspaceTrust::Trusted),
    ] {
        let mut options = fixture.options()?;
        options.source.policy = PermissionPolicy::new(mode, DeletionPolicy::Deny, trust);
        let result = run_isolated(options, &token).await;
        if trust == WorkspaceTrust::Trusted {
            assert!(matches!(result, Err(IsolatedRunError::Mode(actual)) if actual == mode));
        } else {
            assert!(matches!(result, Err(IsolatedRunError::TrustRequired)));
        }
        assert!(!fixture.checkout.exists());
    }
    let mut options = fixture.options()?;
    options.commit_oid = "HEAD";
    assert!(matches!(
        run_isolated(options, &token).await,
        Err(IsolatedRunError::Repository(
            agentor_runtime::git_summary::GitSummaryError::InvalidCommit(_)
        ))
    ));
    assert!(!fixture.checkout.exists());
    token.cancel();
    assert!(matches!(
        run_isolated(fixture.options()?, &token).await,
        Err(IsolatedRunError::BeforeCheckout(RuntimeError::Cancelled))
    ));
    assert!(!fixture.checkout.exists());
    Ok(())
}

#[tokio::test]
async fn dropping_the_foreground_turn_releases_its_connection_without_publication()
-> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new().await?;
    let token = CancellationToken::new();
    let options = fixture.options()?;
    let (mut stream, request) = timeout(Duration::from_secs(20), async {
        tokio::select! {
            result = run_isolated(options, &token) => panic!("turn terminated before its third request: {:?}", result.err()),
            request = fixture.after_edit() => request,
        }
    })
    .await??;
    assert_eq!(tool_result(&request)?["status"], "edited");
    assert_eq!(
        timeout(Duration::from_secs(5), stream.read(&mut [0])).await??,
        0
    );
    assert_eq!(fs::read_to_string(fixture.checkout.join("file"))?, EDITED);
    assert_eq!(fs::read_to_string(fixture.source().join("file"))?, INITIAL);
    Ok(())
}

struct Fixture {
    directory: tempfile::TempDir,
    checkout: std::path::PathBuf,
    source: std::path::PathBuf,
    commit: String,
    paths: [SnapshotPath; 1],
    listener: TcpListener,
    index: Vec<u8>,
}

impl Fixture {
    fn create_board(
        &self,
        goal: Option<agentor_agents::WorkGoal>,
    ) -> Result<SessionEntry, Box<dyn Error>> {
        let local = self.source.join(".agentor/local");
        fs::create_dir_all(&local)?;
        let database = local.join("sessions.sqlite3");
        let key = agentor_runtime::project_data::session_catalog_key(
            &agentor_workspace::WorkspaceRoot::new(&self.source)?,
        )?;
        let session = SessionStore::open(&database)?.create_session(&key, "Fixture board", None)?;
        let coordinator = AgentInstanceId("local".into());
        let team = Team::new(
            TeamId("fixture".into()),
            "Make independent edits".into(),
            Member {
                instance_id: coordinator.clone(),
                profile_id: AgentProfileId("fixture".into()),
                identity_id: None,
            },
        )
        .with_goal_source(move || Ok(goal));
        for name in ["body", "footer"] {
            let worker = AgentInstanceId(format!("{name}-worker"));
            team.add_member(Member {
                instance_id: worker.clone(),
                profile_id: AgentProfileId("editor".into()),
                identity_id: None,
            })?;
            let id = WorkItemId(name.into());
            team.add_work_item(WorkItemSpec {
                id: id.clone(),
                expected_result: format!("Update the {name} only"),
                dependencies: Default::default(),
            })?;
            team.assign_work_item(&coordinator, &id, &worker)?;
        }
        let id = session.id.clone();
        team.with_persistence(move |snapshot| {
            let bytes = serde_json::to_vec(snapshot).map_err(|_| TeamError::Persistence)?;
            SessionStore::open(&database)
                .and_then(|mut store| store.save_team(b".", &id, None, &bytes))
                .map_err(|_| TeamError::Persistence)?
                .ok_or(TeamError::Persistence)?;
            Ok(())
        })?;
        Ok(session)
    }

    async fn plan_item(
        &self,
        item: WorkItemSelection,
        checkout: &Path,
        old: &str,
        new: &str,
        token: &CancellationToken,
    ) -> Result<IsolatedWorkItemRun, Box<dyn Error>> {
        let mut options = self.options()?;
        options.checkout = checkout;
        options.source.profile = None;
        let prompt = format!("Update the {} only", item.item.0);
        let model = async {
            let (stream, request) = accept(&self.listener).await?;
            assert!(
                request["messages"][0]["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("configured isolated editor profile"))
            );
            assert!(
                request["messages"][1]["content"]
                    .as_str()
                    .is_some_and(|text| text.contains(&prompt))
            );
            let (stream, request) = self.edit(stream, old, new).await?;
            assert_eq!(tool_result(&request)?["status"], "edited");
            complete(stream, "stop").await
        };
        let (run, model) = timeout(Duration::from_secs(20), async {
            tokio::join!(run_work_item(options, item, token), model)
        })
        .await?;
        model?;
        Ok(run?)
    }

    async fn new() -> Result<Self, Box<dyn Error>> {
        Self::with_repository(true).await
    }

    async fn with_repository(in_git: bool) -> Result<Self, Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("source");
        fs::create_dir(&source)?;
        let (commit, index) = if in_git {
            git(&source, &["init", "--quiet"])?;
            git(&source, &["config", "core.autocrlf", "false"])?;
            fs::write(source.join("file"), INITIAL.replace("working", "commit"))?;
            git(&source, &["add", "--", "file"])?;
            git(&source, &["commit", "--quiet", "-m", "base"])?;
            let commit = git(&source, &["rev-parse", "HEAD"])?.trim().to_owned();
            fs::write(source.join("file"), INITIAL.replace("working", "staged"))?;
            git(&source, &["add", "--", "file"])?;
            (commit, fs::read(source.join(".git/index"))?)
        } else {
            (String::new(), Vec::new())
        };
        fs::write(source.join("file"), INITIAL)?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        fs::write(
            directory.path().join("config.toml"),
            format!(
                r#"
[defaults]
model = 'fixture/default'
[providers.fixture]
type = 'openai-compatible'
base_url = 'http://{}/v1'
discovery = false
api_key = 'fixture'
[providers.fixture.models.default]
id = 'local'
edit_format = 'exact'
[agents.editor]
model = 'fixture/default'
instructions = 'Use the configured isolated editor profile.'
"#,
                listener.local_addr()?
            ),
        )?;
        let checkout = directory.path().join("checkout");
        Ok(Self {
            directory,
            checkout,
            source,
            commit,
            paths: [SnapshotPath::new("file")?],
            listener,
            index,
        })
    }

    fn source(&self) -> &Path {
        &self.source
    }

    fn options(&self) -> Result<IsolatedOptions<'_>, agentor_storage::StorageError> {
        Ok(IsolatedOptions {
            source: BootstrapOptions {
                directory: &self.source,
                home: Some(self.directory.path()),
                config_path: Some(Path::new("../config.toml")),
                profile: Some("editor"),
                policy: PermissionPolicy::new(
                    PermissionMode::ReadWrite,
                    DeletionPolicy::Deny,
                    WorkspaceTrust::Trusted,
                ),
            },
            commit_oid: &self.commit,
            checkout: &self.checkout,
            paths: &self.paths,
            session_id: SessionId::new("isolated")?,
            prompt: "Edit the body".into(),
            mode: SnapshotTransferMode::AutoMerge,
        })
    }

    async fn after_edit(&self) -> io::Result<(TcpStream, Value)> {
        let (stream, request) = accept(&self.listener).await?;
        assert!(
            request["messages"][0]["content"]
                .as_str()
                .is_some_and(|text| text.contains("configured isolated editor profile"))
        );
        self.edit(stream, "old body", "agent body").await
    }

    async fn edit(
        &self,
        stream: TcpStream,
        old: &str,
        new: &str,
    ) -> io::Result<(TcpStream, Value)> {
        tool(stream, "read", json!({"path":"file","for_edit":true})).await?;
        let (stream, request) = accept(&self.listener).await?;
        let read = tool_result(&request)?;
        assert_eq!(
            read["text"],
            fs::read_to_string(self.source().join("file"))?
        );
        tool(
            stream,
            "edit",
            json!({
                "path":"file", "snapshot_id":read["snapshot_id"],
                "changes":[{"old":old,"new":new}]
            }),
        )
        .await?;
        accept(&self.listener).await
    }
}

async fn accept(listener: &TcpListener) -> io::Result<(TcpStream, Value)> {
    let (mut stream, _) = listener.accept().await?;
    let mut reader = BufReader::new(&mut stream);
    let mut length = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).await? == 0 {
            return Err(io::Error::other("fixture request headers ended early"));
        }
        if header == "\r\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = Some(value.trim().parse().map_err(io::Error::other)?);
        }
    }
    let mut body = vec![0; length.ok_or_else(|| io::Error::other("missing content length"))?];
    reader.read_exact(&mut body).await?;
    Ok((stream, serde_json::from_slice(&body)?))
}

fn tool_result(request: &Value) -> io::Result<Value> {
    let content = request["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .and_then(|message| message["content"].as_str())
        .ok_or_else(|| io::Error::other("missing tool result"))?;
    Ok(serde_json::from_str(content)?)
}

async fn tool(stream: TcpStream, name: &str, args: Value) -> io::Result<()> {
    send(
        stream,
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{
        "index":0,"id":format!("call-{name}"),"type":"function",
        "function":{"name":name,"arguments":args.to_string()}
    }]},"finish_reason":"tool_calls"}]}),
    )
    .await
}

async fn complete(stream: TcpStream, reason: &str) -> io::Result<()> {
    send(stream, json!({"choices":[{"index":0,"delta":{"content":"Fixture finished"},"finish_reason":reason}]})).await
}

async fn send(mut stream: TcpStream, chunk: Value) -> io::Result<()> {
    let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await
}

fn git(root: &Path, arguments: &[&str]) -> io::Result<String> {
    let output = Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", root.join("missing-global-config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=Agentor Test",
            "-c",
            "user.email=agentor@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=missing-hooks",
        ])
        .args(arguments)
        .output()?;
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).map_err(io::Error::other)
}
