//! A1: the session reports the model that answers and the confirmed reason it
//! was selected, per conversation, without contacting a provider.

use std::{error::Error, fs, path::Path};

use agentor_runtime::{
    AccessMode, BootstrapOptions, ClientKind, ModelSource, PermissionMode, SessionRole,
    application::{EnvironmentRoot, SessionServices, environment_at},
    interactive::{InteractiveSessions, LaunchSession},
    read_only_policy,
};

/// Two connections expose the same alias; one profile names a model and one
/// keeps the current one.
const CONFIG: &str = r#"
[defaults]
model='fixture/base'
[providers.fixture]
type='openai-compatible'
base_url='http://127.0.0.1:1/v1'
api_key='fixture'
[providers.fixture.models.base]
id='base'
[providers.fixture.models.other]
id='other'
[providers.second]
type='openai-compatible'
base_url='http://127.0.0.1:1/v1'
api_key='fixture'
[providers.second.models.base]
id='base'
[agents.pinned]
model='fixture/other'
instructions='Pinned'
[agents.floating]
model='current'
instructions='Floating'
"#;

type Selected = (Option<String>, ModelSource);

fn model(session: &agentor_runtime::SessionHandle) -> Result<Selected, Box<dyn Error>> {
    let projection = session.inspect_session()?;
    Ok((projection.model.key, projection.model.source))
}

#[tokio::test]
async fn the_projection_names_the_running_model_and_why() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(root.join("config.toml"), CONFIG)?;
    let launch = |selection| {
        InteractiveSessions::launch(
            BootstrapOptions {
                directory: root,
                home: Some(home.path()),
                config_path: Some(Path::new("config.toml")),
                profile: None,
                policy: read_only_policy(),
            },
            SessionServices {
                client: ClientKind::Cli,
                environment: environment(home.path()),
                ..Default::default()
            },
            None,
            false,
            selection,
        )
    };

    // The configured default, with the rest of the allow-listed view.
    let (mut sessions, view) = launch(LaunchSession::Default)?;
    let first = sessions.current().number;
    let projection = view.session.inspect_session()?;
    assert_eq!(projection.client, ClientKind::Cli);
    assert_eq!(projection.role, SessionRole::Primary);
    assert_eq!(projection.profile, None);
    assert_eq!(projection.access_mode, AccessMode::ReadOnly);
    assert!(!projection.workspace_trusted);
    assert_eq!(projection.next_model, None);
    assert_eq!(
        model(&view.session)?,
        (Some("fixture/base".into()), ModelSource::Default)
    );
    assert_eq!(sessions.model_source(), ModelSource::Default);

    // An explicit choice; the same alias on another connection stays distinct.
    let view = sessions.change_model(Some("second/base")).await?;
    assert_eq!(
        model(&view.session)?,
        (Some("second/base".into()), ModelSource::Explicit)
    );

    // A manual mode change is visible to the next read of the same session.
    sessions.change_mode(PermissionMode::ReadWrite)?;
    assert_eq!(
        view.session.inspect_session()?.access_mode,
        AccessMode::ReadWrite
    );

    // A second live conversation does not mix with the first: it starts from
    // the remembered preference, which is a default, not its own choice.
    let second = sessions.create("second", false)?;
    assert_eq!(
        model(&second.session)?,
        (Some("second/base".into()), ModelSource::Default)
    );

    // A profile that names a model decides it; one that keeps the current
    // model carries the model and its reason over.
    let pinned = sessions.change_profile(Some("pinned")).await?;
    assert_eq!(
        pinned.session.inspect_session()?.profile.as_deref(),
        Some("pinned")
    );
    assert_eq!(
        model(&pinned.session)?,
        (Some("fixture/other".into()), ModelSource::Profile)
    );
    let floating = sessions.change_profile(Some("floating")).await?;
    assert_eq!(
        model(&floating.session)?,
        (Some("fixture/other".into()), ModelSource::Profile)
    );

    // The first conversation kept its own model and reason.
    let old = sessions.switch(first)?;
    assert_eq!(
        model(&old.session)?,
        (Some("second/base".into()), ModelSource::Explicit)
    );
    drop(sessions);

    // The reason is saved with the conversation and survives a restart.
    let (sessions, view) = launch(LaunchSession::Resume(first))?;
    assert_eq!(sessions.model_source(), ModelSource::Explicit);
    assert_eq!(
        model(&view.session)?,
        (Some("second/base".into()), ModelSource::Explicit)
    );
    Ok(())
}

/// The fixture's Agentor Environment, outside its project.
fn environment(home: &Path) -> Option<EnvironmentRoot> {
    environment_at(EnvironmentRoot::at(home.join("environment"))).ok()
}

#[tokio::test]
async fn a_conversation_saved_without_a_reason_reports_unknown() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(root.join("config.toml"), CONFIG)?;
    let launch = |selection| {
        InteractiveSessions::launch(
            BootstrapOptions {
                directory: root,
                home: Some(home.path()),
                config_path: Some(Path::new("config.toml")),
                profile: None,
                policy: read_only_policy(),
            },
            SessionServices {
                environment: environment(home.path()),
                ..Default::default()
            },
            None,
            false,
            selection,
        )
    };
    let (mut sessions, _) = launch(LaunchSession::Default)?;
    let number = sessions.current().number;
    sessions.change_model(Some("fixture/other")).await?;
    drop(sessions);

    // Settings written before the reason was recorded carry no `model_source`.
    let connection =
        rusqlite::Connection::open(home.path().join("environment/environment.sqlite3"))?;
    let changed = connection.execute(
        "UPDATE session_state SET payload = json_remove(payload, '$.payload.settings.model_source') WHERE kind = 'settings'",
        [],
    )?;
    assert_eq!(changed, 1);
    drop(connection);

    let (sessions, view) = launch(LaunchSession::Resume(number))?;
    assert_eq!(sessions.model(), Some("fixture/other"));
    assert_eq!(
        model(&view.session)?,
        (Some("fixture/other".into()), ModelSource::Unknown)
    );
    // An unidentified embedding application is reported as such, not guessed.
    assert_eq!(view.session.inspect_session()?.client, ClientKind::Unknown);
    Ok(())
}

mod provider {
    //! A local Chat Completions endpoint that answers one request at a time.

    use std::io;

    use serde_json::{Value, json};
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpStream},
        time::{Duration, timeout},
    };

    pub async fn accept(listener: &TcpListener) -> io::Result<(TcpStream, Value)> {
        let (mut stream, _) = timeout(Duration::from_secs(10), listener.accept()).await??;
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

    pub async fn tool(stream: TcpStream, name: &str, args: Value) -> io::Result<()> {
        send(
            stream,
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                "index":0,"id":format!("call-{name}"),"type":"function",
                "function":{"name":name,"arguments":args.to_string()}
            }]},"finish_reason":"tool_calls"}]}),
        )
        .await
    }

    pub async fn complete(stream: TcpStream) -> io::Result<()> {
        send(
            stream,
            json!({"choices":[{"index":0,"delta":{"content":"Done"},"finish_reason":"stop"}]}),
        )
        .await
    }

    /// A refusal the adapter does not retry.
    pub async fn refuse(mut stream: TcpStream) -> io::Result<()> {
        stream
            .write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            )
            .await
    }

    async fn send(mut stream: TcpStream, chunk: Value) -> io::Result<()> {
        let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await
    }
}

/// The system message of a Chat Completions request.
fn system(request: &serde_json::Value) -> Result<&str, Box<dyn Error>> {
    Ok(request["messages"][0]["content"]
        .as_str()
        .ok_or("missing system message")?)
}

/// The `Session environment` status of a request, up to the end of its block.
fn status(request: &serde_json::Value) -> Result<&str, Box<dyn Error>> {
    let system = system(request)?;
    let start = system
        .find("Session environment: ")
        .ok_or("missing environment status")?;
    Ok(system[start..].split("\n\n").next().unwrap_or_default())
}

/// The last message, which carries the note about a change.
fn last(request: &serde_json::Value) -> Result<&str, Box<dyn Error>> {
    Ok(request["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .and_then(|message| message["content"].as_str())
        .ok_or("missing last message")?)
}

/// The model learns where it is from the start block, from the status of
/// every request, from the note about a change, and on demand from
/// `session_inspect`; all of them agree with the client's own reading.
#[tokio::test]
async fn the_model_is_told_where_it_is_and_what_changed() -> Result<(), Box<dyn Error>> {
    use provider::{accept, complete, tool};

    let dir = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let root = dir.path();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    fs::write(
        root.join("config.toml"),
        format!(
            r#"
[defaults]
model = 'fixture/base'
[providers.fixture]
type = 'openai-compatible'
base_url = 'http://{}/v1'
discovery = false
api_key = 'fixture'
[providers.fixture.models.base]
id = 'base'
[providers.fixture.models.other]
id = 'other'
"#,
            listener.local_addr()?
        ),
    )?;
    let (mut sessions, view) = InteractiveSessions::launch(
        BootstrapOptions {
            directory: root,
            home: Some(home.path()),
            config_path: Some(Path::new("config.toml")),
            profile: None,
            policy: read_only_policy(),
        },
        SessionServices {
            client: ClientKind::Cli,
            environment: environment(home.path()),
            ..Default::default()
        },
        None,
        false,
        LaunchSession::Default,
    )?;

    // First request: the start block and the status, with nothing to compare.
    let turn = view.session.send_message("Where are you?".into())?;
    let (stream, request) = accept(&listener).await?;
    // It closes the configured text, which every checkout shares.
    assert!(system(&request)?.contains(&format!(
        "\n\nSession workspace: {:?}\nHost: {} {}\n\nSession environment: ",
        root.canonicalize()?,
        std::env::consts::OS,
        std::env::consts::ARCH
    )));
    let first = status(&request)?;
    let (facts, date) = first.rsplit_once("; date_utc=").ok_or("missing date")?;
    assert_eq!(
        facts,
        "Session environment: client=cli; role=primary; \
         model=\"fixture/base\" (selected by: default); profile=none; \
         access_mode=read_only; workspace_trusted=no"
    );
    assert_eq!(date.len(), "2026-01-02.".len());
    assert!(!last(&request)?.contains("Changed since"));
    // The schema is deferred: it costs nothing until the model asks for it.
    let advertised = |request: &serde_json::Value| {
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "session_inspect")
    };
    assert!(!advertised(&request));
    tool(
        stream,
        "tool_search",
        serde_json::json!({"names":["session_inspect"]}),
    )
    .await?;

    let (stream, request) = accept(&listener).await?;
    assert!(advertised(&request));
    tool(stream, "session_inspect", serde_json::json!({})).await?;

    // The tool answers with the conditions of the request that called it.
    let (stream, request) = accept(&listener).await?;
    let answer = request["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .and_then(|message| message["content"].as_str())
        .ok_or("missing tool result")?;
    let inspected: agentor_runtime::SessionProjection = serde_json::from_str(answer)?;
    complete(stream).await?;
    turn.wait().await?;
    assert_eq!(inspected, view.session.inspect_session()?);
    assert_eq!(inspected.model.key.as_deref(), Some("fixture/base"));
    assert_eq!(inspected.model.source, ModelSource::Default);
    assert!(!answer.contains(&root.canonicalize()?.display().to_string()));

    // The operator widens access between turns: the next request says so once.
    sessions.change_mode(PermissionMode::ReadWrite)?;
    let turn = view.session.send_message("Continue".into())?;
    let (stream, request) = accept(&listener).await?;
    assert!(status(&request)?.contains("access_mode=read_write"));
    let changed = last(&request)?;
    assert!(changed.contains(
        "Changed since your previous response: access_mode was read_only, now read_write."
    ));
    complete(stream).await?;
    turn.wait().await?;

    let turn = view.session.send_message("Again".into())?;
    let (stream, request) = accept(&listener).await?;
    assert!(status(&request)?.contains("access_mode=read_write"));
    assert!(!last(&request)?.contains("Changed since"));
    complete(stream).await?;
    turn.wait().await?;

    // An explicit model switch replaces the session; the replacement still
    // knows what the model was told and names the change. The request itself
    // goes to the new model.
    let switched = sessions.change_model(Some("fixture/other")).await?;
    let turn = switched.session.send_message("And now?".into())?;
    let (stream, request) = accept(&listener).await?;
    assert_eq!(request["model"], "other");
    let changed = last(&request)?;
    assert!(changed.contains(
        "model was \"fixture/base\" (selected by: default), \
         now \"fixture/other\" (selected by: explicit)"
    ));
    assert!(!changed.contains("access_mode was"));
    complete(stream).await?;
    turn.wait().await?;
    Ok(())
}

/// A CLI conversation on `fixture/base` with a local provider. `fixture/other`
/// is on the same connection, `second/base` on another one.
async fn launch_with_control(root: &Path, home: &Path, mode: &str) -> Launched {
    launch_with_other(root, home, mode, "").await
}

type Launched = Result<
    (
        tokio::net::TcpListener,
        InteractiveSessions,
        agentor_runtime::SessionHandle,
    ),
    Box<dyn Error>,
>;

/// [`launch_with_control`] with more settings of the model `fixture/other`.
async fn launch_with_other(root: &Path, home: &Path, mode: &str, other: &str) -> Launched {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    fs::write(
        root.join("config.toml"),
        format!(
            r#"
[defaults]
model = 'fixture/base'
[environment_control]
mode = '{mode}'
[providers.fixture]
type = 'openai-compatible'
base_url = 'http://{address}/v1'
discovery = false
api_key = 'fixture'
[providers.fixture.models.base]
id = 'base'
[providers.fixture.models.other]
id = 'other'
{other}
[providers.second]
type = 'openai-compatible'
base_url = 'http://{address}/v1'
discovery = false
api_key = 'fixture'
[providers.second.models.base]
id = 'second-base'
"#
        ),
    )?;
    let (sessions, view) = InteractiveSessions::launch(
        BootstrapOptions {
            directory: root,
            home: Some(home),
            config_path: Some(Path::new("config.toml")),
            profile: None,
            policy: read_only_policy(),
        },
        SessionServices {
            client: ClientKind::Cli,
            environment: environment(home),
            ..Default::default()
        },
        None,
        false,
        LaunchSession::Default,
    )?;
    Ok((listener, sessions, view.session))
}

/// The result of the last tool call of a request.
fn tool_answer(request: &serde_json::Value) -> Result<&str, Box<dyn Error>> {
    Ok(request["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .and_then(|message| message["content"].as_str())
        .ok_or("missing tool result")?)
}

const CHOICE_TOOLS: [&str; 3] = [
    "session_models",
    "session_propose_model",
    "session_proposal_status",
];

/// B1: the model proposes a model of its connection, only the operator
/// decides, and no decision reaches a provider: every request of the fixture
/// is still served by the model the conversation runs on.
#[tokio::test]
async fn the_model_proposes_a_model_and_only_the_operator_decides() -> Result<(), Box<dyn Error>> {
    use agentor_runtime::{ProposalDecision, ProposalStatus, StaleReason};
    use provider::{accept, complete, tool};
    use serde_json::json;

    let dir = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let (listener, mut sessions, session) =
        launch_with_control(dir.path(), home.path(), "once").await?;
    assert_eq!(session.model_proposal(), None);

    let turn = session.send_message("Use the other model once".into())?;
    let (stream, request) = accept(&listener).await?;
    assert_eq!(request["model"], "base");
    tool(stream, "tool_search", json!({"names": CHOICE_TOOLS})).await?;
    let (stream, request) = accept(&listener).await?;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(tool_answer(&request)?)?["unavailable"],
        json!([])
    );
    tool(stream, "session_models", json!({})).await?;

    // Only the models of the running connection are listed.
    let (stream, request) = accept(&listener).await?;
    let listed: serde_json::Value = serde_json::from_str(tool_answer(&request)?)?;
    assert_eq!(
        listed["models"],
        json!([
            {"key":"fixture/base", "label":"base", "current":true},
            {"key":"fixture/other", "label":"other", "current":false}
        ])
    );
    tool(
        stream,
        "session_propose_model",
        json!({"model_key":"second/base"}),
    )
    .await?;

    // Another connection is refused the same way as a missing model.
    let (stream, request) = accept(&listener).await?;
    assert!(tool_answer(&request)?.contains("not_found:"), "{request}");
    assert_eq!(session.model_proposal(), None);
    tool(
        stream,
        "session_propose_model",
        json!({"model_key":"fixture/other"}),
    )
    .await?;

    // The tool returned at once. The turn is still running, and the operator
    // decides without waiting for it.
    let (stream, request) = accept(&listener).await?;
    let receipt: agentor_runtime::ModelProposal = serde_json::from_str(tool_answer(&request)?)?;
    assert_eq!(receipt.status, ProposalStatus::Pending);
    let shown = session.model_proposal().ok_or("no proposal to show")?;
    assert_eq!(shown.proposal_id, receipt.proposal_id);
    assert_eq!(shown.status, ProposalStatus::Pending);
    assert_eq!(
        (shown.from.as_str(), shown.to.as_str()),
        ("fixture/base", "fixture/other")
    );
    assert!(!status(&request)?.contains("next_model="));
    let accepted = session.resolve_proposal(&shown.proposal_id, ProposalDecision::Accept)?;
    assert_eq!(accepted.status, ProposalStatus::Accepted);
    // A second decision has no second effect.
    let again = session.resolve_proposal(&shown.proposal_id, ProposalDecision::Reject)?;
    assert_eq!(again.status, ProposalStatus::Accepted);
    tool(
        stream,
        "session_proposal_status",
        json!({"proposal_id": shown.proposal_id}),
    )
    .await?;

    // The model reads the decision and sees it in the status of its request.
    let (stream, request) = accept(&listener).await?;
    assert_eq!(request["model"], "base");
    let read: agentor_runtime::ModelProposal = serde_json::from_str(tool_answer(&request)?)?;
    assert_eq!(read.status, ProposalStatus::Accepted);
    assert!(
        status(&request)?.contains("next_model=\"fixture/other\" (accepted for one message)"),
        "{}",
        status(&request)?
    );
    complete(stream).await?;
    turn.wait().await?;
    assert_eq!(
        session.inspect_session()?.next_model.as_deref(),
        Some("fixture/other")
    );

    // The operator withdraws the choice before any message used it.
    let cancelled = session.cancel_proposal(&shown.proposal_id)?;
    assert_eq!(cancelled.status, ProposalStatus::Cancelled);
    assert_eq!(session.inspect_session()?.next_model, None);

    // A new proposal, and a message sent before deciding it: stale.
    let turn = session.send_message("Propose again".into())?;
    let (stream, request) = accept(&listener).await?;
    assert_eq!(request["model"], "base");
    assert!(!status(&request)?.contains("next_model="));
    tool(
        stream,
        "session_propose_model",
        json!({"model_key":"fixture/other"}),
    )
    .await?;
    let (stream, _) = accept(&listener).await?;
    complete(stream).await?;
    turn.wait().await?;
    let second = session.model_proposal().ok_or("no second proposal")?;
    assert_ne!(second.proposal_id, shown.proposal_id);
    assert_eq!(second.status, ProposalStatus::Pending);
    let turn = session.send_message("Never mind".into())?;
    let (stream, request) = accept(&listener).await?;
    assert_eq!(request["model"], "base");
    complete(stream).await?;
    turn.wait().await?;
    let stale = session.resolve_proposal(&second.proposal_id, ProposalDecision::Accept)?;
    assert_eq!(
        (stale.status, stale.reason),
        (ProposalStatus::Stale, Some(StaleReason::NewMessage))
    );

    // A third one is accepted, then the operator selects a model by hand:
    // the manual choice wins and the replacement still answers for the id.
    let turn = session.send_message("Once more".into())?;
    let (stream, _) = accept(&listener).await?;
    tool(
        stream,
        "session_propose_model",
        json!({"model_key":"fixture/other"}),
    )
    .await?;
    let (stream, _) = accept(&listener).await?;
    complete(stream).await?;
    turn.wait().await?;
    let third = session.model_proposal().ok_or("no third proposal")?;
    session.resolve_proposal(&third.proposal_id, ProposalDecision::Accept)?;
    let switched = sessions.change_model(Some("fixture/other")).await?;
    let superseded = switched
        .session
        .model_proposal()
        .ok_or("the proposal was lost")?;
    assert_eq!(superseded.proposal_id, third.proposal_id);
    assert_eq!(
        (superseded.status, superseded.reason),
        (ProposalStatus::Stale, Some(StaleReason::ModelChanged))
    );
    assert_eq!(switched.session.inspect_session()?.next_model, None);
    Ok(())
}

/// The launch configuration decides how much the model learns: `off` is the
/// baseline request, `inspect` adds reading and no proposals.
#[tokio::test]
async fn the_launch_configuration_limits_environment_control() -> Result<(), Box<dyn Error>> {
    use provider::{accept, complete, tool};
    use serde_json::json;

    for (mode, informed) in [("off", false), ("inspect", true)] {
        let dir = tempfile::tempdir()?;
        let home = tempfile::tempdir()?;
        let (listener, _sessions, session) =
            launch_with_control(dir.path(), home.path(), mode).await?;
        let turn = session.send_message("Hello".into())?;
        let (stream, request) = accept(&listener).await?;
        assert_eq!(
            system(&request)?.contains("Session environment: "),
            informed,
            "{mode}"
        );
        let mut names = vec!["session_inspect"];
        names.extend(CHOICE_TOOLS);
        tool(stream, "tool_search", json!({"names": names})).await?;
        let (stream, request) = accept(&listener).await?;
        let found: serde_json::Value = serde_json::from_str(tool_answer(&request)?)?;
        let hidden = if informed { &names[1..] } else { &names[..] };
        assert_eq!(found["unavailable"], json!(hidden), "{mode}");
        // A schema the model knows by name is refused on a direct call too.
        tool(
            stream,
            "session_propose_model",
            json!({"model_key":"fixture/other"}),
        )
        .await?;
        let (stream, request) = accept(&listener).await?;
        assert!(tool_answer(&request)?.contains("unavailable:"), "{request}");
        complete(stream).await?;
        turn.wait().await?;
        assert_eq!(session.model_proposal(), None);
    }
    Ok(())
}

/// Runs a turn in which the model proposes `fixture/other`, and accepts it.
async fn accept_other(
    listener: &tokio::net::TcpListener,
    session: &agentor_runtime::SessionHandle,
    text: &str,
) -> Result<agentor_runtime::ProposalId, Box<dyn Error>> {
    use agentor_runtime::{ProposalDecision, ProposalStatus};
    use provider::{accept, complete, tool};

    let turn = session.send_message(text.into())?;
    let (stream, request) = accept(listener).await?;
    assert_eq!(request["model"], "base");
    tool(
        stream,
        "session_propose_model",
        serde_json::json!({"model_key":"fixture/other"}),
    )
    .await?;
    let (stream, _) = accept(listener).await?;
    complete(stream).await?;
    turn.wait().await?;
    let id = session.model_proposal().ok_or("no proposal")?.proposal_id;
    let accepted = session.resolve_proposal(&id, ProposalDecision::Accept)?;
    assert_eq!(accepted.status, ProposalStatus::Accepted);
    Ok(id)
}

/// Every saved setting of the environment's conversations.
fn saved_settings(home: &Path) -> Result<Vec<Vec<u8>>, Box<dyn Error>> {
    let connection = rusqlite::Connection::open(home.join("environment/environment.sqlite3"))?;
    let mut statement = connection.prepare(
        "SELECT CAST(payload AS BLOB) FROM session_state WHERE kind = 'settings'
         ORDER BY conversation_id",
    )?;
    let rows = statement.query_map([], |row| row.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// B2: by turns X, Y, X. Every request of the chosen turn, its tools and the
/// answer to its question stay on Y; no setting is written.
#[tokio::test]
async fn an_accepted_choice_answers_exactly_one_message() -> Result<(), Box<dyn Error>> {
    use agentor_protocol::{AnswerQuestion, CommandResult, QuestionAnswer, SessionCommand};
    use agentor_runtime::{ProposalDecision, ProposalStatus, RuntimeError};
    use provider::{accept, complete, tool};
    use serde_json::json;

    let dir = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let (listener, sessions, session) =
        launch_with_control(dir.path(), home.path(), "once").await?;
    let id = accept_other(&listener, &session, "Propose").await?;
    let settings = saved_settings(home.path())?;

    let turn = session.send_message("Answer on the other model".into())?;
    let (stream, request) = accept(&listener).await?;
    assert_eq!(request["model"], "other");
    let told = status(&request)?;
    assert!(
        told.contains("model=\"fixture/other\" (selected by: once)"),
        "{told}"
    );
    let changed = last(&request)?;
    assert!(changed.contains("model was \"fixture/base\""), "{changed}");
    assert_eq!(
        session.model_proposal().ok_or("lost")?.status,
        ProposalStatus::Applied
    );
    // Consent cannot be reused from inside the turn it applies to.
    tool(
        stream,
        "session_propose_model",
        json!({"model_key":"fixture/base"}),
    )
    .await?;
    let (stream, request) = accept(&listener).await?;
    assert_eq!(request["model"], "other");
    assert!(tool_answer(&request)?.contains("busy:"), "{request}");
    tool(stream, "question", json!({"question":"Continue?"})).await?;
    let CommandResult::WaitingForAnswer(question) = turn.wait().await? else {
        return Err("expected a question".into());
    };

    // The answer continues the same turn on the same model.
    let turn = session.answer_question(AnswerQuestion {
        question_id: question.id,
        answer: QuestionAnswer::Text("yes".into()),
    })?;
    let (stream, request) = accept(&listener).await?;
    assert_eq!(request["model"], "other");
    complete(stream).await?;
    turn.wait().await?;

    // The next message returns to the conversation's model and its reason.
    assert_eq!(
        model(&session)?,
        (Some("fixture/base".into()), ModelSource::Default)
    );
    assert_eq!(saved_settings(home.path())?, settings);
    assert_eq!(sessions.model(), Some("fixture/base"));
    let turn = session.send_message("And now?".into())?;
    let (stream, request) = accept(&listener).await?;
    assert_eq!(request["model"], "base");
    assert!(last(&request)?.contains("now \"fixture/base\" (selected by: default)"));
    let used = session.resolve_proposal(&id, ProposalDecision::Accept)?;
    assert_eq!(used.status, ProposalStatus::Applied);

    // While a turn runs, a message for an accepted choice is not queued, and
    // consent is not taken behind a message that already waits.
    tool(
        stream,
        "session_propose_model",
        json!({"model_key":"fixture/other"}),
    )
    .await?;
    let (stream, _) = accept(&listener).await?;
    let open = session.model_proposal().ok_or("no proposal")?.proposal_id;
    session.resolve_proposal(&open, ProposalDecision::Accept)?;
    let busy = session.submit(SessionCommand::Send("Too early".into()));
    assert!(matches!(busy, Err(RuntimeError::Busy)));
    complete(stream).await?;
    turn.wait().await?;
    let turn = session.send_message("Now".into())?;
    let (stream, request) = accept(&listener).await?;
    assert_eq!(request["model"], "other");
    complete(stream).await?;
    turn.wait().await?;
    assert_eq!(saved_settings(home.path())?, settings);
    Ok(())
}

/// A failure on the chosen model is reported, not retried on another one,
/// and still consumes the choice.
#[tokio::test]
async fn a_failed_or_cancelled_choice_is_neither_repeated_nor_replaced()
-> Result<(), Box<dyn Error>> {
    use provider::{accept, complete, refuse};

    let dir = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let (listener, _sessions, session) =
        launch_with_control(dir.path(), home.path(), "once").await?;
    for cancel in [false, true] {
        accept_other(&listener, &session, "Propose").await?;
        let turn = session.send_message("Fail".into())?;
        let (stream, request) = accept(&listener).await?;
        assert_eq!(request["model"], "other");
        if cancel {
            turn.cancel();
            assert!(turn.wait().await.is_err());
            drop(stream);
        } else {
            refuse(stream).await?;
            assert!(turn.wait().await.is_err());
        }
        // The first request after the failure is the operator's next message.
        let turn = session.send_message("Next".into())?;
        let (stream, request) = accept(&listener).await?;
        assert_eq!(request["model"], "base");
        assert!(request.to_string().contains("Next"));
        complete(stream).await?;
        turn.wait().await?;
    }
    Ok(())
}

/// A model that cannot take the conversation gets none of it; the message is
/// returned to the operator, and only repeating it uses the current model.
#[tokio::test]
async fn an_incompatible_choice_sends_nothing() -> Result<(), Box<dyn Error>> {
    use agentor_protocol::{ImageRef, SessionCommand};
    use agentor_runtime::{ProposalStatus, RuntimeError};
    use provider::{accept, complete};

    for (other, history, image) in [
        ("vision = false", String::new(), true),
        ("context_window = 24000", "word ".repeat(40_000), false),
    ] {
        let dir = tempfile::tempdir()?;
        let home = tempfile::tempdir()?;
        let (listener, _sessions, session) =
            launch_with_other(dir.path(), home.path(), "once", other).await?;
        accept_other(&listener, &session, &format!("Propose {history}")).await?;
        let command = if image {
            SessionCommand::SendImages {
                text: "Look".into(),
                images: vec![ImageRef {
                    render_edge: None,
                    digest: "0".repeat(64),
                    mime: "image/png".into(),
                    width: 1,
                    height: 1,
                }],
            }
        } else {
            SessionCommand::Send("Short".into())
        };
        let refused = session.submit(command)?.wait().await;
        assert!(
            matches!(&refused, Err(RuntimeError::NextModel(_))),
            "{other}: {refused:?}"
        );
        assert_eq!(
            session.model_proposal().ok_or("lost")?.status,
            ProposalStatus::Failed
        );
        assert_eq!(
            model(&session)?,
            (Some("fixture/base".into()), ModelSource::Default)
        );
        // Had anything been sent, the listener would accept it first.
        let turn = session.send_message("Again".into())?;
        let (stream, request) = accept(&listener).await?;
        assert_eq!(request["model"], "base");
        assert!(!request.to_string().contains("Short"));
        complete(stream).await?;
        turn.wait().await?;
    }
    Ok(())
}

/// The chosen turn cannot be reconfigured from outside, and a model selected
/// by hand after consent wins over the choice.
#[tokio::test]
async fn a_manual_choice_wins_over_an_accepted_one() -> Result<(), Box<dyn Error>> {
    use provider::{accept, complete};

    let dir = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let (listener, mut sessions, session) =
        launch_with_control(dir.path(), home.path(), "once").await?;
    accept_other(&listener, &session, "Propose").await?;
    let turn = session.send_message("Once".into())?;
    let (stream, request) = accept(&listener).await?;
    assert_eq!(request["model"], "other");
    assert!(sessions.change_model(Some("second/base")).await.is_err());
    complete(stream).await?;
    turn.wait().await?;
    assert_eq!(
        model(&session)?,
        (Some("fixture/base".into()), ModelSource::Default)
    );

    accept_other(&listener, &session, "Propose again").await?;
    let session = sessions.change_model(Some("second/base")).await?.session;
    for text in ["Next", "After"] {
        let turn = session.send_message(text.into())?;
        let (stream, request) = accept(&listener).await?;
        assert_eq!(request["model"], "second-base");
        complete(stream).await?;
        turn.wait().await?;
    }
    assert_eq!(
        model(&session)?,
        (Some("second/base".into()), ModelSource::Explicit)
    );
    Ok(())
}

/// A change of access while the session is idle ends the choice at once: the
/// next message goes to the conversation's model instead of being refused.
#[tokio::test]
async fn a_mode_change_ends_an_accepted_choice_before_the_next_message()
-> Result<(), Box<dyn Error>> {
    use agentor_runtime::{ProposalStatus, StaleReason};
    use provider::{accept, complete};

    let dir = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let (listener, mut sessions, session) =
        launch_with_control(dir.path(), home.path(), "once").await?;
    accept_other(&listener, &session, "Propose").await?;
    let mut changes = session.subscribe_model_proposal();
    changes.borrow_and_update();
    sessions.change_mode(PermissionMode::ReadWrite)?;
    assert!(changes.has_changed()?);
    let ended = session.model_proposal().ok_or("no proposal")?;
    assert_eq!(
        (ended.status, ended.reason),
        (ProposalStatus::Stale, Some(StaleReason::ConditionsChanged))
    );
    let turn = session.send_message("Next".into())?;
    let (stream, request) = accept(&listener).await?;
    assert_eq!(request["model"], "base");
    complete(stream).await?;
    turn.wait().await?;
    Ok(())
}

/// S: the model proposes a permanent default, only the operator saves it, and
/// neither the proposal nor the saved value moves the open conversation.
#[tokio::test]
async fn the_model_proposes_a_project_default_and_the_operator_saves_it()
-> Result<(), Box<dyn Error>> {
    use agentor_runtime::{ProposalDecision, ProposalStatus, SettingKey};
    use provider::{accept, complete, tool};
    use serde_json::json;

    let key = SettingKey::ConversationDefaultModel;
    let dir = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let (listener, mut sessions, session) =
        launch_with_control(dir.path(), home.path(), "settings").await?;
    let turn = session.send_message("Use the other model for new chats".into())?;
    let (stream, _) = accept(&listener).await?;
    tool(
        stream,
        "tool_search",
        json!({"names": ["setting_read", "setting_propose"]}),
    )
    .await?;
    let (stream, request) = accept(&listener).await?;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(tool_answer(&request)?)?["unavailable"],
        json!([])
    );
    tool(
        stream,
        "setting_propose",
        json!({"key":key, "operation":"set", "value":"fixture/other"}),
    )
    .await?;
    let (stream, request) = accept(&listener).await?;
    let proposed: serde_json::Value = serde_json::from_str(tool_answer(&request)?)?;
    assert_eq!(proposed["status"], "pending");

    // The decision does not wait for the turn that proposed.
    assert_eq!(session.setting(key)?.stored, None);
    let id = session.setting_proposal().unwrap().proposal_id;
    let saved = session.resolve_setting(&id, ProposalDecision::Accept)?;
    assert_eq!(saved.status, ProposalStatus::Applied);
    tool(stream, "setting_read", json!({"key":key})).await?;
    let (stream, request) = accept(&listener).await?;
    assert_eq!(request["model"], "base");
    let read: serde_json::Value = serde_json::from_str(tool_answer(&request)?)?;
    assert_eq!(read["state"]["stored"], "fixture/other");
    assert_eq!(read["proposal"]["status"], "applied");
    complete(stream).await?;
    turn.wait().await?;
    assert!(
        session
            .setting(key)?
            .last_change
            .is_some_and(|change| change.proposed_by_model)
    );
    assert_eq!(
        model(&session)?,
        (Some("fixture/base".into()), ModelSource::Default)
    );

    // The next conversation runs on it and is told why.
    let created = sessions.create("", false)?;
    let turn = created.session.send_message("Hello".into())?;
    let (stream, request) = accept(&listener).await?;
    assert_eq!(request["model"], "other");
    assert!(
        status(&request)?.contains("model=\"fixture/other\" (selected by: project)"),
        "{}",
        status(&request)?
    );
    complete(stream).await?;
    turn.wait().await?;
    Ok(())
}
