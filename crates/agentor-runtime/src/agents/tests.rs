use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    time::Duration,
};

use agentor_agents::{AgentProfileId, TeamId, WorkItemSpec, WorkStatus};
use agentor_model::ToolCall;
use agentor_protocol::{AnswerQuestion, QuestionAnswer, SessionPhase};
use serde_json::{Value, json};

use super::*;
use crate::{BootstrapOptions, tools::read_only_policy};

const TIMEOUT: Duration = Duration::from_secs(5);

fn member(id: &str) -> Member {
    Member {
        instance_id: AgentInstanceId(id.into()),
        profile_id: AgentProfileId("default".into()),
        identity_id: None,
    }
}

fn team() -> Arc<Team> {
    Arc::new(Team::new(
        TeamId("test".into()),
        "Verify workspace".into(),
        member("coordinator"),
    ))
}

#[test]
fn coordination_tools_cannot_impersonate_or_finish_another_agents_work() {
    let team = team();
    let reader = member("reader");
    team.add_member(reader.clone()).unwrap();
    let item = WorkItemId("check".into());
    team.add_work_item(WorkItemSpec {
        id: item.clone(),
        expected_result: "Verify the file".into(),
        dependencies: Default::default(),
    })
    .unwrap();
    team.claim_work_item(team.coordinator(), &item).unwrap();

    let mailbox = AgentMailbox {
        team: Arc::clone(&team),
        instance_id: reader.instance_id.clone(),
    };
    let invoke = |name: &str, args: Value| {
        mailbox.invoke_tool(&ToolCall {
            id: "call".into(),
            name: name.into(),
            arguments: args.as_object().unwrap().clone(),
        })
    };
    assert!(matches!(
        invoke(
            "team_send",
            json!({"from":"coordinator", "to":"coordinator", "body":"forged"})
        ),
        Err(CoordinationToolError::Arguments(_))
    ));
    assert!(team.peek_direct(team.coordinator()).unwrap().is_none());
    invoke("team_send", json!({"to":"coordinator", "body":"heard"})).unwrap();
    assert_eq!(
        team.receive_direct(team.coordinator())
            .unwrap()
            .unwrap()
            .from,
        reader.instance_id
    );
    assert!(matches!(
        invoke(
            "team_finish",
            json!({"item":"check", "outcome":"completed"})
        ),
        Err(CoordinationToolError::Team(TeamError::NotAssignee { .. }))
    ));
    assert_eq!(
        team.work_item(&item).unwrap().status,
        WorkStatus::Assigned(team.coordinator().clone())
    );
    assert!(matches!(
        invoke("team_send", json!({"to":"outside", "body":"unrouted"})),
        Err(CoordinationToolError::Team(TeamError::UnknownMember(_)))
    ));
    team.send_direct(DirectMessage {
        from: team.coordinator().clone(),
        to: reader.instance_id.clone(),
        body: "Check the board".into(),
    })
    .unwrap();
    assert_eq!(
        invoke("team_receive", json!({})).unwrap().unwrap()["message"]["body"],
        "Check the board"
    );
    assert_eq!(
        invoke("team_receive", json!({})).unwrap().unwrap()["message"],
        Value::Null
    );
    team.unassign_work_item(team.coordinator(), &item).unwrap();
    invoke("team_claim", json!({"item":"check"})).unwrap();
    invoke(
        "team_finish",
        json!({"item":"check", "outcome":"completed"}),
    )
    .unwrap();
    assert_eq!(
        team.work_item(&item).unwrap().status,
        WorkStatus::Completed(reader.instance_id)
    );
    assert_eq!(invoke("read", json!({})).unwrap(), None);
}

#[tokio::test]
async fn background_agents_use_independent_sessions_and_mailboxes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    fs::write(path.join("example.txt"), "sample content\n").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    fs::write(path.join("config.toml"), format!(
        "[defaults]\nmodel = 'fixture/default'\n[providers.fixture]\ntype = 'openai-compatible'\n\
         base_url = 'http://{address}/v1'\ndiscovery=false\napi_key = 'fixture'\n[providers.fixture.models.default]\nid = 'test'\n"
    )).unwrap();
    let (started, stall_ready) = tokio::sync::oneshot::channel();
    let (release, stalled) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut waiting, _) = listener.accept().unwrap();
        let request = request_body(&mut waiting);
        assert_eq!(
            request["messages"].as_array().unwrap().last().unwrap()["content"],
            "Wait"
        );
        started.send(()).unwrap();

        let (mut reader, _) = listener.accept().unwrap();
        let request = request_body(&mut reader);
        let tools = request["tools"].as_array().unwrap();
        for name in ["read", "team_receive", "team_send"] {
            assert!(tools.iter().any(|tool| tool["function"]["name"] == name));
        }
        assert!(!tools.iter().any(|tool| tool["function"]["name"] == "write"));
        assert!(
            request["messages"]
                .to_string()
                .contains("Team inbox: 1 unread")
        );
        assert!(!request["messages"].to_string().contains("I am waiting"));
        model_reply(
            reader,
            tool_call("recv1", "team_receive", json!({"batch":true})),
        );

        let (mut reader, _) = listener.accept().unwrap();
        let request = request_body(&mut reader);
        assert_tool_result(&request, "recv1", "I am waiting");
        assert!(!request["messages"].to_string().contains("Team inbox:"));
        model_reply(
            reader,
            tool_call("read1", "read", json!({"path": "example.txt"})),
        );

        let (mut reader, _) = listener.accept().unwrap();
        let request = request_body(&mut reader);
        assert!(
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| {
                    message["role"] == "tool"
                        && message["content"]
                            .as_str()
                            .unwrap()
                            .contains("sample content")
                })
        );
        model_reply(
            reader,
            tool_call("ask1", "question", json!({"question": "Continue?"})),
        );

        let (mut reader, _) = listener.accept().unwrap();
        let request = request_body(&mut reader);
        assert!(
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| {
                    message["role"] == "tool"
                        && message["content"].as_str().unwrap().contains("yes")
                })
        );
        assert!(
            request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == "team_send")
        );
        model_reply(
            reader,
            tool_call(
                "send1",
                "team_send",
                json!({"to": "waiter", "body": "Read complete"}),
            ),
        );

        let (mut reader, _) = listener.accept().unwrap();
        assert_tool_result(&request_body(&mut reader), "send1", "\"sent\":true");
        model_reply(
            reader,
            json!({"delta": {"content": "Done"}, "finish_reason": "stop"}),
        );
        stalled.recv_timeout(TIMEOUT).unwrap();
        drop(waiting);
    });

    let runtime = Arc::new(Runtime::default());
    let team = team();
    let mut agents = BackgroundAgents::new(runtime.clone(), Arc::clone(&team));
    let waiter = agents
        .open(member("waiter"), options(path, "waiter"))
        .unwrap();
    let reader_options = || SessionOptions {
        journal_path: Some("sessions.sqlite".into()),
        ..options(path, "reader")
    };
    let root = agentor_workspace::WorkspaceRoot::new(path).unwrap();
    let reader_id = SessionId::new("reader").unwrap();
    let existing_member = member("waiter");
    let rejected =
        runtime.open_session_with_mailbox(reader_options(), waiter.mailbox().clone(), || {
            team.add_member(existing_member)
        });
    assert!(matches!(
        rejected,
        Err(AgentError::Team(TeamError::MemberExists(_)))
    ));
    assert!(runtime.session(root.as_path(), &reader_id).is_none());

    let reader = agents.open(member("reader"), reader_options()).unwrap();
    let session = runtime
        .session(root.as_path(), reader.session_id())
        .unwrap();
    assert!(matches!(
        session.set_permission_mode(crate::PermissionMode::ReadWrite),
        Err(RuntimeError::PermissionMode(
            crate::tools::SetPermissionModeError::LocalOnly
        ))
    ));
    session
        .set_permission_mode(crate::PermissionMode::ReadOnly)
        .unwrap();
    assert!(matches!(
        agents.open(member("duplicate"), options(path, "reader")),
        Err(AgentError::Runtime(RuntimeError::AlreadyOpen))
    ));
    assert_eq!(agents.list().count(), 2);

    let waiting = waiter.start(SessionCommand::Send("Wait".into())).unwrap();
    tokio::time::timeout(TIMEOUT, stall_ready)
        .await
        .unwrap()
        .unwrap();
    waiter
        .mailbox()
        .send(reader.member().instance_id.clone(), "I am waiting".into())
        .unwrap();
    let CommandResult::WaitingForAnswer(question) =
        wait(reader.start(SessionCommand::Send("Read".into())).unwrap())
            .await
            .unwrap()
    else {
        panic!("expected a question");
    };
    assert!(matches!(waiter.snapshot().phase, SessionPhase::Running));
    assert!(reader.mailbox().peek().unwrap().is_none());
    assert!(waiter.mailbox().receive().unwrap().is_none());
    assert!(matches!(
        reader.start(SessionCommand::Send("Skip".into())),
        Err(RuntimeError::WaitingForAnswer)
    ));

    waiting.cancel();
    assert!(matches!(wait(waiting).await, Err(RuntimeError::Cancelled)));
    agents.close(&reader.member().instance_id).unwrap();
    assert!(matches!(
        reader.start(SessionCommand::Send("Closed".into())),
        Err(RuntimeError::Closed)
    ));
    let reader = agents
        .open(member("reader-restored"), reader_options())
        .unwrap();
    assert_eq!(
        reader.snapshot().phase,
        SessionPhase::WaitingForAnswer(question.clone())
    );
    let answer = AnswerQuestion {
        question_id: question.id,
        answer: QuestionAnswer::Text("yes".into()),
    };
    assert_eq!(
        wait(reader.start(SessionCommand::Answer(answer)).unwrap())
            .await
            .unwrap(),
        CommandResult::Completed {
            text: Some("Done".into()),
            finish_reason: agentor_protocol::FinishReason::Stop
        }
    );
    assert_eq!(reader.snapshot().messages.len(), 2);
    assert_ne!(reader.snapshot().messages, waiter.snapshot().messages);
    assert_eq!(
        waiter.mailbox().receive().unwrap(),
        Some(DirectMessage {
            from: reader.member().instance_id.clone(),
            to: waiter.member().instance_id.clone(),
            body: "Read complete".into(),
        })
    );
    release.send(()).unwrap();
    server.join().unwrap();
}

#[tokio::test]
async fn managed_turns_survive_views_and_cancel_from_another_session() {
    use crate::{PermissionMode, coordination::CoordinationError};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    fs::write(path.join("config.toml"), format!(
        "[defaults]\nmodel = 'fixture/default'\n[providers.fixture]\ntype = 'openai-compatible'\n\
         base_url = 'http://{address}/v1'\ndiscovery=false\napi_key = 'fixture'\n[providers.fixture.models.default]\nid = 'test'\n"
    )).unwrap();
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, stalled) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = request_body(&mut stream);
        assert!(
            !request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == "write")
        );
        model_reply(
            stream,
            tool_call("ask", "question", json!({"question":"Continue?"})),
        );
        let (mut stream, _) = listener.accept().unwrap();
        assert_tool_result(&request_body(&mut stream), "ask", "yes");
        started.send(()).unwrap();
        stalled.recv_timeout(TIMEOUT).unwrap();
    });

    let runtime = Arc::new(Runtime::default());
    let weak = Arc::downgrade(&runtime.coordination);
    let id = AgentInstanceId("reader".into());
    let team = runtime.coordination().team();
    team.create("Inspect").unwrap();
    let mut bootstrap = options(path, "unused").bootstrap;
    bootstrap.policy = bootstrap.policy.with_mode(PermissionMode::ReadWrite);
    runtime
        .coordination()
        .open(id.clone(), bootstrap, None)
        .unwrap();
    let root = agentor_workspace::WorkspaceRoot::new(path).unwrap();
    let key = SessionId::new("background-agent/reader").unwrap();
    let session = runtime.session(root.as_path(), &key).unwrap();
    assert_eq!(
        session.permission_policy().unwrap().mode(),
        PermissionMode::ReadOnly
    );
    let other = session.runtime().coordination();
    assert_eq!(other.list().unwrap().len(), 1);
    runtime
        .coordination()
        .start(&id, SessionCommand::Send("Read".into()))
        .unwrap();
    let status = tokio::time::timeout(TIMEOUT, other.wait(&id))
        .await
        .unwrap()
        .unwrap();
    let SessionPhase::WaitingForAnswer(question) = status.snapshot.phase else {
        panic!("wait returned before the question");
    };
    assert!(matches!(
        other.answer(&id, agentor_protocol::QuestionId(question.id.0 + 1), "yes"),
        Err(CoordinationError::WrongQuestion(..))
    ));
    other.answer(&id, question.id, "yes").unwrap();
    tokio::time::timeout(TIMEOUT, ready).await.unwrap().unwrap();
    assert!(matches!(
        other.start(&id, SessionCommand::Send("busy".into())),
        Err(CoordinationError::Runtime(RuntimeError::Busy))
    ));
    assert!(matches!(
        other.close(&id),
        Err(CoordinationError::Agent(AgentError::Runtime(
            RuntimeError::Busy
        )))
    ));
    tokio::time::timeout(TIMEOUT, runtime.coordination().cancel(&id))
        .await
        .unwrap()
        .unwrap();
    Arc::new(runtime.foreground_scope())
        .coordination()
        .close(&id)
        .unwrap();
    assert!(runtime.session(root.as_path(), &key).is_none());
    release.send(()).unwrap();
    server.join().unwrap();
    other
        .open(
            AgentInstanceId("remaining".into()),
            options(path, "unused").bootstrap,
            None,
        )
        .unwrap();
    drop((runtime, session, other));
    assert!(
        weak.upgrade().is_none(),
        "managed sessions must not retain the runtime"
    );
}

#[tokio::test]
async fn managed_named_memory_reopens_and_uses_only_the_exact_identity_scope() {
    use crate::{
        coordination::AutomaticDelegation,
        journal::Journal,
        memory::{MemoryId, MemoryScope, ScopeId},
    };

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let root = WorkspaceRoot::new(path).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let config_path = path.join("config.toml");
    fs::write(&config_path, format!(
        "[defaults]\nmodel = 'fixture/default'\n[providers.fixture]\ntype = 'openai-compatible'\n\
         base_url = 'http://{address}/v1'\ndiscovery=false\napi_key = 'fixture'\n[providers.fixture.models.default]\nid = 'test'\n\
         [providers.fixture.models.alternate]\nid = 'alternate'\n[agents.default]\nmodel = 'fixture/alternate'\ninstructions = 'Check changes.'\n\
         [agents.researcher]\nmodel = 'current'\ninstructions = 'Trace the Rust source.'\n"
    )).unwrap();
    let shared = path.join(".agentor/memory");
    fs::create_dir_all(&shared).unwrap();
    fs::write(
        shared.join("shared.md"),
        "---\nid: shared\ntype: decision\nstatus: active\nsource: user\n---\nneedle shared-note\n",
    )
    .unwrap();
    let identity = AgentIdentityId("Reviewer".into());
    fs::write(
        shared.join("z.md"),
        "---\nid: second\ntype: decision\nstatus: active\nsource: code\n---\nneedle second-shared\n",
    )
    .unwrap();
    let neighbor = AgentIdentityId("reviewer".into());
    let database = crate::project_data::prepare_project_memory_database(&root).unwrap();
    let MemoryScope::Agent { project, .. } = named_memory_scope(&root, &identity).unwrap() else {
        unreachable!();
    };
    for (scope, text) in [
        (
            MemoryScope::Project(project.clone()),
            "needle project-private",
        ),
        (MemoryScope::User, "needle user-private"),
        (
            named_memory_scope(&root, &neighbor).unwrap(),
            "needle neighbor-private",
        ),
        (
            MemoryScope::Agent {
                project: ScopeId::new("other-workspace").unwrap(),
                agent: ScopeId::new(&identity.0).unwrap(),
            },
            "needle workspace-private",
        ),
    ] {
        LocalMemory::open(&database, scope)
            .unwrap()
            .add(MemoryId::new("note").unwrap(), text.into())
            .unwrap();
    }

    let server = std::thread::spawn(move || {
        let next = || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = request_body(&mut stream);
            (stream, request)
        };
        let stop = || json!({"delta":{"content":"Done"},"finish_reason":"stop"});
        let (stream, _) = next();
        model_reply(
            stream,
            tool_call("discover", "tool_search", json!({"names":["memory_add"]})),
        );
        let (stream, _) = next();
        model_reply(
            stream,
            tool_call(
                "save",
                "memory_add",
                json!({"id":"note","text":"needle named-private","source":"code"}),
            ),
        );
        let (stream, request) = next();
        assert_tool_result(&request, "save", "\"status\":\"saved\"");
        assert_tool_result(&request, "save", "\"scope\":\"agent\"");
        model_reply(stream, stop());

        for (model, expected) in [
            ("test", "named-private"),
            ("alternate", "named-private"),
            ("test", "neighbor-private"),
        ] {
            let (stream, request) = next();
            assert_eq!(request["model"], model);
            let messages = request["messages"].to_string();
            assert!(messages.contains("shared-note"));
            // A restored session also contains the earlier memory_add call.
            let local = messages.rfind(expected).unwrap();
            assert!(messages.find("shared-note").unwrap() < local);
            assert!(local < messages.find("second-shared").unwrap());
            assert!(!messages.contains("project-private"));
            assert!(!messages.contains("user-private"));
            assert!(!messages.contains("workspace-private"));
            assert_eq!(
                messages.contains("neighbor-private"),
                expected == "neighbor-private"
            );
            assert_eq!(
                messages.contains("named-private"),
                expected == "named-private"
            );
            model_reply(stream, stop());
        }
        let (stream, request) = next();
        let messages = request["messages"].to_string();
        assert_eq!(request["model"], "test");
        assert!(messages.contains("Check changes."));
        assert!(messages.contains("shared-note"));
        assert!(!messages.contains("-private"));
        model_reply(
            stream,
            tool_call(
                "discover-auto",
                "tool_search",
                json!({"names":["memory_search","memory_add"]}),
            ),
        );
        let (stream, request) = next();
        assert!(
            !request["tools"]
                .to_string()
                .contains("\"name\":\"memory_search\"")
        );
        assert!(
            !request["tools"]
                .to_string()
                .contains("\"name\":\"memory_add\"")
        );
        model_reply(stream, stop());
        for (model, instructions) in [
            ("alternate", "Check changes."),
            ("test", "Trace the Rust source."),
        ] {
            let (stream, request) = next();
            assert_eq!(request["model"], model);
            assert!(
                request["messages"][0]["content"]
                    .as_str()
                    .unwrap()
                    .contains(instructions)
            );
            assert!(
                !request["tools"]
                    .to_string()
                    .contains("\"name\":\"agent_start\"")
            );
            model_reply(stream, stop());
        }
    });

    let journal_path = path.join("sessions.sqlite");
    let owner = agentor_storage::SessionStore::open(&journal_path)
        .unwrap()
        .register_session(root.as_path().to_str().unwrap(), None)
        .unwrap();
    let journal = Journal::open(journal_path, owner.id.as_str(), root).unwrap();
    let bootstrap = || options(path, "unused").bootstrap;
    let id = |name: &str| AgentInstanceId(name.into());
    let runtime = Arc::new(Runtime::default());
    let coord = runtime
        .coordination()
        .with_journal(Some(journal.operation_scope()));
    journal.bind_team(&coord.team()).unwrap();
    coord.team().create("Inspect").unwrap();
    coord
        .open_named(id("first"), bootstrap(), None, identity.clone())
        .unwrap();
    coord
        .start(
            &id("first"),
            SessionCommand::Send("Save an observation".into()),
        )
        .unwrap();
    tokio::time::timeout(TIMEOUT, coord.wait(&id("first")))
        .await
        .unwrap()
        .unwrap();
    drop((coord, runtime));

    let runtime = Arc::new(Runtime::default());
    let coord = runtime
        .coordination()
        .with_journal(Some(journal.operation_scope()));
    journal.bind_team(&coord.team()).unwrap();
    assert!(matches!(
        coord.open_named(id("first"), bootstrap(), None, neighbor.clone()),
        Err(crate::coordination::CoordinationError::Agent(
            AgentError::Team(TeamError::MemberExists(_))
        ))
    ));
    let restored = coord.open(id("first"), bootstrap(), None).unwrap();
    assert_eq!(restored.member.identity_id, Some(identity.clone()));
    coord
        .open_named(id("second"), bootstrap(), Some("default"), identity)
        .unwrap();
    coord
        .open_named(id("other"), bootstrap(), None, neighbor)
        .unwrap();
    for name in ["first", "second", "other"] {
        coord
            .start(&id(name), SessionCommand::Send("needle".into()))
            .unwrap();
        tokio::time::timeout(TIMEOUT, coord.wait(&id(name)))
            .await
            .unwrap()
            .unwrap();
    }
    let delegate = coord.clone().automatic_delegate(AutomaticDelegation {
        project_journal: false,
        config: Arc::new(agentor_config::Config::load(config_path).unwrap()),
        instructions: Arc::default(),
        profile: Some("default".into()),
        model: "fixture/default".into(),
    });
    let result = delegate.start(
        &agentor_tools::Workspace::new(path).unwrap(),
        read_only_policy(),
        agentor_tools::builtin::delegation::Start {
            include_images: false,
            images: vec![],
            id: "wrong-profile".into(),
            prompt: "needle".into(),
            profile: Some("other".into()),
            item: None,
            paths: Vec::new(),
        },
        None,
    );
    assert!(matches!(
        result,
        Err(crate::coordination::CoordinationError::UnknownWorkerProfile(name)) if name == "other"
    ));
    delegate
        .start(
            &agentor_tools::Workspace::new(path).unwrap(),
            read_only_policy(),
            agentor_tools::builtin::delegation::Start {
                include_images: false,
                images: vec![],
                id: "Reviewer".into(),
                prompt: "needle".into(),
                profile: Some(String::new()),
                item: None,
                paths: Vec::new(),
            },
            None,
        )
        .unwrap();
    let status = tokio::time::timeout(TIMEOUT, coord.wait(&id("Reviewer")))
        .await
        .unwrap()
        .unwrap();
    assert!(status.member.identity_id.is_none());
    for (worker, profile) in [("explicit", "default"), ("dynamic", "researcher")] {
        delegate
            .start(
                &agentor_tools::Workspace::new(path).unwrap(),
                read_only_policy(),
                agentor_tools::builtin::delegation::Start {
                    include_images: false,
                    images: vec![],
                    id: worker.into(),
                    prompt: "needle".into(),
                    profile: Some(profile.into()),
                    item: None,
                    paths: vec![],
                },
                None,
            )
            .unwrap();
        let status = tokio::time::timeout(TIMEOUT, coord.wait(&id(worker)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.member.profile_id.0, profile);
    }
    server.join().unwrap();
}

fn assert_tool_result(request: &Value, call: &str, expected: &str) {
    assert!(
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| {
                message["role"] == "tool"
                    && message["tool_call_id"] == call
                    && message["content"].as_str().unwrap().contains(expected)
            }),
        "missing result for {call} in {request}"
    );
}

fn options<'a>(path: &'a Path, id: &str) -> SessionOptions<'a> {
    SessionOptions {
        bootstrap: BootstrapOptions {
            directory: path,
            home: None,
            config_path: Some(Path::new("config.toml")),
            profile: None,
            policy: read_only_policy(),
        },
        id: SessionId::new(id).unwrap(),
        journal_path: None,
        history: None,
    }
}

async fn wait(turn: AgentTurn) -> Result<CommandResult, RuntimeError> {
    tokio::time::timeout(TIMEOUT, turn.wait()).await.unwrap()
}

fn request_body(stream: &mut TcpStream) -> Value {
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let mut reader = BufReader::new(stream);
    let mut length = None;
    loop {
        let mut header = String::new();
        assert!(reader.read_line(&mut header).unwrap() > 0);
        if header == "\r\n" {
            break;
        }
        if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
            length = Some(value.trim().parse().unwrap());
        }
    }
    let mut body = vec![0; length.unwrap()];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

fn tool_call(id: &str, name: &str, args: Value) -> Value {
    json!({"delta": {"tool_calls": [{"index": 0, "id": id, "type": "function",
        "function": {"name": name, "arguments": args.to_string()}}]}, "finish_reason": "tool_calls"})
}

fn model_reply(mut stream: TcpStream, mut choice: Value) {
    choice["index"] = json!(0);
    let body = format!("data: {}\n\ndata: [DONE]\n\n", json!({"choices": [choice]}));
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
}
