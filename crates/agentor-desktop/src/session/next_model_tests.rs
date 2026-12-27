//! The adapter's side of a one-time model: decisions, the tab that owns them
//! and the messages they apply to, against a local provider.
use super::*;
use next_model::{Choice, Decision, Offer};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

const WAIT: std::time::Duration = std::time::Duration::from_secs(10);

async fn accept(listener: &TcpListener) -> Result<(TcpStream, Value)> {
    let (mut stream, _) = tokio::time::timeout(WAIT, listener.accept()).await??;
    let mut reader = BufReader::new(&mut stream);
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        if line.trim().is_empty() {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse()?;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await?;
    Ok((stream, serde_json::from_slice(&body)?))
}

async fn reply(mut stream: TcpStream, choice: Value) -> Result<()> {
    let body = format!("data: {}\n\ndata: [DONE]\n\n", json!({"choices":[choice]}));
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all((head + &body).as_bytes()).await?;
    Ok(())
}

async fn done(stream: TcpStream) -> Result<()> {
    reply(
        stream,
        json!({"index":0,"delta":{"content":"Done"},"finish_reason":"stop"}),
    )
    .await
}

async fn propose(stream: TcpStream) -> Result<()> {
    call(
        stream,
        "session_propose_model",
        json!({"model_key":"fixture/other"}),
    )
    .await
}

async fn call(stream: TcpStream, tool: &str, arguments: Value) -> Result<()> {
    reply(
        stream,
        json!({"index":0,"delta":{"tool_calls":[{"index":0,"id":"call","type":"function",
            "function":{"name":tool,"arguments":arguments.to_string()}}]},"finish_reason":"tool_calls"}),
    )
    .await
}

struct Client {
    listener: TcpListener,
    actions: mpsc::Sender<Action>,
    modes: mpsc::UnboundedSender<ModeSelection>,
    state: watch::Receiver<State>,
}

impl Client {
    async fn until(&mut self, ready: impl FnMut(&State) -> bool) -> Result<State> {
        Ok(tokio::time::timeout(WAIT, self.state.wait_for(ready))
            .await??
            .clone())
    }

    /// Sends one action and returns the state that acknowledged it.
    async fn act(&mut self, action: Action) -> Result<State> {
        let ack = self.state.borrow().ack + 1;
        self.actions.send(action).await?;
        self.until(|state| state.ack >= ack).await
    }

    async fn send(&mut self, text: &str) -> Result<State> {
        self.act(Action::Send(text.into(), vec![])).await
    }

    async fn decide(&mut self, offer: &Offer, choice: Choice) -> Result<State> {
        let decision = offer.decide(choice).ok_or("the card does not offer it")?;
        self.act(Action::NextModel(decision)).await
    }

    /// A turn in which the model offers `fixture/other`.
    async fn offered(&mut self) -> Result<Offer> {
        self.send("Offer the other model").await?;
        let (stream, request) = accept(&self.listener).await?;
        assert_eq!(request["model"], "local");
        propose(stream).await?;
        let (stream, _) = accept(&self.listener).await?;
        done(stream).await?;
        let state = self
            .until(|state| {
                !state.busy
                    && state
                        .offer
                        .as_ref()
                        .is_some_and(|offer| offer.status == ProposalStatus::Pending)
            })
            .await?;
        assert!(state.entries.iter().any(|entry| entry.waiting));
        state.offer.ok_or_else(|| "no offer".into())
    }

    /// One message answered by `model`.
    async fn answered_by(&mut self, text: &str, model: &str) -> Result<State> {
        let sent = self.send(text).await?;
        assert_eq!(sent.error, None);
        let (stream, request) = accept(&self.listener).await?;
        assert_eq!(request["model"], model);
        done(stream).await?;
        self.until(|state| !state.busy).await
    }
}

/// Runs `client` against a Desktop adapter whose second model has `other`
/// as extra settings.
async fn with_client<F>(other: &str, client: impl FnOnce(Client) -> F) -> Result<()>
where
    F: Future<Output = Result<()>>,
{
    with_control("once", other, client).await
}

async fn with_control<F>(mode: &str, other: &str, client: impl FnOnce(Client) -> F) -> Result<()>
where
    F: Future<Output = Result<()>>,
{
    let project = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let config = home.path().join(".config/agentor");
    std::fs::create_dir_all(&config)?;
    std::fs::write(
        config.join("config.toml"),
        format!(
            "[defaults]\nmodel='fixture/default'\n[environment_control]\nmode='{mode}'\n[providers.fixture]\ntype='openai-compatible'\nbase_url='http://{}/v1'\ndiscovery=false\napi_key='fixture'\n[providers.fixture.models.default]\nid='local'\n[providers.fixture.models.other]\nid='other'\n{other}",
            listener.local_addr()?
        ),
    )?;
    let environment = test_environment(home.path())?;
    let desktop = Project::launch(
        project.path(),
        Some(home.path()),
        environment,
        LaunchSession::Default,
    )?;
    let (actions, receiver) = mpsc::channel(1);
    let (modes, selections) = mpsc::unbounded_channel();
    let (updates, state) = watch::channel(State::default());
    let client = client(Client {
        listener,
        actions,
        modes,
        state,
    });
    // The client owns the sender: the adapter finishes once it is dropped.
    let (served, finished) = tokio::join!(
        desktop.serve_with_modes(receiver, Some(selections), &updates),
        client
    );
    finished?;
    served
}

#[tokio::test]
async fn desktop_rewind_sends_only_the_prefix_and_edited_message() -> Result<()> {
    with_client("", |mut client| async move {
        client.answered_by("keep this prefix", "local").await?;
        let gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff\x21\xf9\x04\x01\x00\x00\x00\x00\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00\x3b";
        let sent = client
            .act(Action::Send("obsolete prompt".into(), vec![Attachment::Clipboard(gif.as_slice().into())]))
            .await?;
        assert_eq!(sent.error, None);
        let (stream, _) = accept(&client.listener).await?;
        done(stream).await?;
        client.until(|state| !state.busy).await?;
        let original = client.answered_by("discard this suffix", "local").await?;
        let source = original.current.unwrap();
        let original = original.view.unwrap();
        let (anchor, images) = original
            .transcript
            .entries()
            .iter()
            .find_map(|entry| match &entry.item {
                TranscriptItem::User { text, images } if text == "obsolete prompt" => {
                    Some((entry.seq, images.clone()))
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(images.len(), 1);
        let before = client.act(Action::Rewind(source, anchor, Rewind::Before)).await?;
        assert_eq!(before.error, None);
        assert_eq!(before.rewind_source, Some(source));
        assert!(!before.busy);
        assert_eq!(before.view.unwrap().transcript.messages(), original.transcript.messages()[..2]);
        client.act(Action::OpenRewindSource(before.current.unwrap(), source)).await?;
        let through = client.act(Action::Rewind(source, anchor, Rewind::Through)).await?;
        assert_eq!(through.error, None);
        assert_eq!(through.rewind_source, Some(source));
        assert!(!through.busy);
        assert_eq!(through.view.unwrap().transcript.messages(), original.transcript.messages()[..3]);
        assert!(tokio::time::timeout(std::time::Duration::from_millis(100), client.listener.accept()).await.is_err());
        let restored = client.act(Action::OpenRewindSource(through.current.unwrap(), source)).await?;
        assert_eq!(restored.current, Some(source));
        assert_eq!(restored.view.unwrap().transcript.messages(), original.transcript.messages());
        let invalid = client.act(Action::Rewind(source, anchor, Rewind::Edit {
            text: "replacement".into(), images: vec![],
        })).await?;
        assert!(invalid.error.is_some());
        assert_eq!(invalid.current, Some(source));
        let edited = client.act(Action::Rewind(source, anchor, Rewind::Edit {
            text: "replacement".into(), images,
        })).await?;
        assert_eq!(edited.error, None);
        assert_ne!(edited.current, Some(source));
        assert_eq!(edited.rewind_source, Some(source));
        let (stream, request) = accept(&client.listener).await?;
        let messages = request["messages"].to_string();
        assert!(messages.contains("keep this prefix"));
        assert!(messages.contains("replacement"));
        assert!(messages.contains("data:image/gif;base64,"));
        assert!(!messages.contains("obsolete prompt"));
        assert!(!messages.contains("discard this suffix"));
        done(stream).await?;
        client.until(|state| !state.busy).await?;
        Ok(())
    }).await
}

#[tokio::test]
async fn desktop_rewind_edit_reply_waits_for_new_input() -> Result<()> {
    with_client("", |mut client| async move {
        client.send("question to keep").await?;
        let (stream, _) = accept(&client.listener).await?;
        reply(stream, json!({"index":0,"delta":{"content":"original reply to replace"},"finish_reason":"stop"})).await?;
        client.until(|state| !state.busy).await?;
        let original = client.answered_by("discarded follow-up", "local").await?;
        let source = original.current.unwrap();
        let original = original.view.unwrap().transcript;
        let anchor = original.entries().iter().find(|entry| matches!(&entry.item,
            TranscriptItem::Agent { text, .. } if text == "original reply to replace"
        )).unwrap().seq;
        let branch = client.act(Action::Rewind(source, anchor, Rewind::EditReply {
            text: "corrected reply".into(),
        })).await?;
        assert_eq!(branch.error, None);
        assert!(!branch.busy);
        assert_eq!(branch.rewind_source, Some(source));
        let number = branch.current.unwrap();
        let branch = branch.view.unwrap().transcript;
        assert_eq!(branch.messages().len(), 2);
        assert!(branch.entries().iter().any(|entry| matches!(&entry.item,
            TranscriptItem::Agent { text, edited_by_user: true, .. } if text == "corrected reply"
        )));
        assert!(tokio::time::timeout(std::time::Duration::from_millis(100), client.listener.accept()).await.is_err());
        client.send("new question").await?;
        let (stream, request) = accept(&client.listener).await?;
        let messages = request["messages"].as_array().unwrap();
        assert!(messages.iter().any(|message| message["role"] == "assistant"
            && message["content"].as_str().is_some_and(|text| text.contains("corrected reply") && text.contains("edited by the user"))));
        let request = request.to_string();
        assert!(request.contains("question to keep"));
        assert!(!request.contains("original reply to replace"));
        assert!(!request.contains("discarded follow-up"));
        done(stream).await?;
        client.until(|state| !state.busy).await?;
        let restored = client.act(Action::OpenRewindSource(number, source)).await?;
        assert_eq!(restored.view.unwrap().transcript.messages(), original.messages());
        Ok(())
    }).await
}

#[tokio::test]
async fn desktop_startup_continues_saved_turns_without_selecting_them() -> Result<()> {
    for background in [false, true] {
        let project = tempfile::tempdir()?;
        let home = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let config = home.path().join(".config/agentor");
        std::fs::create_dir_all(&config)?;
        std::fs::write(
            config.join("config.toml"),
            format!(
                "[defaults]\nmodel='fixture/default'\n[providers.fixture]\ntype='openai-compatible'\nbase_url='http://{}/v1'\ndiscovery=false\napi_key='fixture'\n[providers.fixture.models.default]\nid='local'",
                listener.local_addr()?
            ),
        )?;
        let environment = test_environment(home.path())?;
        let launch = |selection| {
            Project::launch(
                project.path(),
                Some(home.path()),
                environment.clone(),
                selection,
            )
        };
        let desktop = launch(LaunchSession::New(String::new()))?;
        let number = desktop.sessions.current().number;
        let (actions, receiver) = mpsc::channel(1);
        let (updates, _) = watch::channel(State::default());
        let (served, open_request) = tokio::join!(desktop.serve(receiver, &updates), async {
            let actions = actions;
            actions
                .send(Action::Send("resume me".into(), vec![]))
                .await?;
            let (stream, _) = accept(&listener).await?;
            // Closing Desktop suspends rather than explicitly stopping the turn.
            drop(actions);
            Ok::<_, Box<dyn std::error::Error>>(stream)
        });
        served?;
        drop(open_request?);
        let root = agentor_runtime::WorkspaceRoot::new(project.path())?;
        assert_eq!(
            InteractiveSessions::recovery_seed(&environment, &root)?.map(|entry| entry.number),
            Some(number)
        );

        let desktop = launch(if background {
            LaunchSession::New(String::new())
        } else {
            LaunchSession::Resume(number)
        })?;
        let focused = desktop.sessions.current().number;
        let (actions, receiver) = mpsc::channel(1);
        let (updates, mut state) = watch::channel(State::default());
        let (served, checked) = tokio::join!(desktop.serve(receiver, &updates), async {
            let actions = actions;
            let (stream, request) = accept(&listener).await?;
            tokio::time::timeout(
                WAIT,
                state.wait_for(|s| {
                    s.current == Some(focused)
                        && s.entries
                            .iter()
                            .any(|entry| entry.number == number && entry.busy)
                }),
            )
            .await??;
            assert_eq!(
                request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|message| message["role"] == "user")
                    .count(),
                1
            );
            assert!(request.to_string().contains("resume me"));
            done(stream).await?;
            if background {
                tokio::time::timeout(
                    WAIT,
                    state.wait_for(|s| {
                        s.current == Some(focused)
                            && s.entries
                                .iter()
                                .any(|entry| entry.number == number && !entry.busy)
                    }),
                )
                .await??;
                actions.send(Action::Switch(number)).await?;
            }
            tokio::time::timeout(
                WAIT,
                state.wait_for(|s| {
                    s.current == Some(number)
                        && !s.busy
                        && s.view
                            .as_ref()
                            .and_then(|view| view.transcript.last_reply())
                            == Some("Done")
                }),
            )
            .await??;
            drop(actions);
            Ok::<_, Box<dyn std::error::Error>>(())
        });
        checked?;
        served?;
        assert!(InteractiveSessions::recovery_seed(&environment, &root)?.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn an_accepted_model_takes_one_message_and_follows_its_tab() -> Result<()> {
    with_client("", |mut client| async move {
        let offer = client.offered().await?;
        let number = client.state.borrow().current.ok_or("no session")?;

        // The other tab shows no card, and a late decision from the first one
        // does not reach it.
        let other = client.act(Action::Create(String::new())).await?;
        assert_eq!(other.offer, None);
        let waiting = |state: &State| {
            state
                .entries
                .iter()
                .any(|entry| entry.number == number && entry.waiting)
        };
        assert!(waiting(&other), "the first session still asks");
        let refused = client.decide(&offer, Choice::Use).await?;
        assert!(refused.error.is_some());
        let back = client.act(Action::Switch(number)).await?;
        assert_eq!(back.offer.as_ref(), Some(&offer));

        let accepted = client.decide(&offer, Choice::Use).await?;
        let shown = accepted.offer.ok_or("the accepted choice is not shown")?;
        assert_eq!(shown.status, ProposalStatus::Accepted);

        let applied = client.answered_by("On the other model", "other").await?;
        assert_eq!(applied.model.as_deref(), Some("fixture/default"));
        assert_eq!(
            applied.offer.map(|offer| offer.status),
            Some(ProposalStatus::Applied)
        );
        // The next message returns to the session's model and clears the card.
        let after = client.answered_by("Back", "local").await?;
        assert_eq!(after.offer, None);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_message_during_the_answer_neither_steers_nor_queues() -> Result<()> {
    with_client("", |mut client| async move {
        client.send("Offer the other model").await?;
        let (stream, _) = accept(&client.listener).await?;
        propose(stream).await?;
        let (stream, _) = accept(&client.listener).await?;
        let offer = client
            .until(|state| state.offer.is_some())
            .await?
            .offer
            .ok_or("no offer")?;
        client.decide(&offer, Choice::Use).await?;
        // The error keeps the draft in the editor.
        let early = client.send("Too early").await?;
        assert!(
            early
                .error
                .is_some_and(|error| error.contains("fixture/other"))
        );
        assert!(early.activity.queued.is_empty());
        done(stream).await?;
        client.until(|state| !state.busy).await?;
        client.answered_by("Now", "other").await?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_busy_session_switches_mode_without_a_notice() -> Result<()> {
    use agentor_runtime::PermissionMode::ReadOnly;

    with_client("", |mut client| async move {
        let active = client.send("First").await?;
        let (stream, _) = accept(&client.listener).await?;
        assert_eq!(active.mode, "ReadWrite");
        let number = active.current.ok_or("no active session")?;
        for mode in [
            ReadOnly,
            agentor_runtime::PermissionMode::ReadWrite,
            ReadOnly,
        ] {
            client
                .modes
                .send(ModeSelection { number, mode })
                .map_err(|_| "mode channel closed")?;
        }
        let switched = client.until(|state| state.mode == "ReadOnly").await?;
        assert!(switched.busy);
        assert_eq!(switched.ack, active.ack);
        assert_eq!(switched.error, None);
        assert_eq!(switched.notice, None);
        call(
            stream,
            "write",
            json!({"path":"must-not-write.txt","text":"blocked"}),
        )
        .await?;
        let (stream, request) = accept(&client.listener).await?;
        assert!(
            !request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == "write")
        );
        let messages = request["messages"].as_array().ok_or("no messages")?;
        let result = messages
            .iter()
            .find(|msg| msg["role"] == "tool")
            .ok_or("no tool result")?;
        assert!(
            result["content"]
                .as_str()
                .is_some_and(|text| text.contains("error")),
            "{result}"
        );
        done(stream).await?;
        let idle = client.until(|state| !state.busy).await?;
        assert_eq!(idle.mode, "ReadOnly");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_manual_selection_ends_the_offer_before_the_next_message() -> Result<()> {
    with_client("", |mut client| async move {
        let offer = client.offered().await?;
        client.decide(&offer, Choice::Use).await?;
        let selected = client
            .act(Action::Mode(agentor_runtime::PermissionMode::ReadOnly))
            .await?;
        assert_eq!(selected.error, None);
        assert_eq!(selected.mode, "ReadOnly");
        let ended = selected.offer.ok_or("the end is not shown")?;
        assert_eq!(
            (ended.status, ended.reason),
            (ProposalStatus::Stale, Some(StaleReason::ConditionsChanged))
        );
        client.answered_by("Next", "local").await?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_message_the_model_cannot_take_returns_unsent() -> Result<()> {
    // The conversation cannot fit such a window.
    with_client(
        "context_window=2000\nmax_output_tokens=1000\n",
        |mut client| async move {
            let offer = client.offered().await?;
            client.decide(&offer, Choice::Use).await?;
            client.send("Keep this text").await?;
            let state = client.until(|state| state.unsent.is_some()).await?;
            let unsent = state.unsent.ok_or("no draft")?;
            assert_eq!(unsent.text, "Keep this text");
            assert!(state.error.is_some());
            assert_eq!(
                state.offer.map(|offer| offer.status),
                Some(ProposalStatus::Failed)
            );
            client.answered_by("Keep this text", "local").await?;
            Ok(())
        },
    )
    .await
}

#[tokio::test]
async fn a_dismissed_end_does_not_return() -> Result<()> {
    with_client("", |mut client| async move {
        let offer = client.offered().await?;
        client.decide(&offer, Choice::Keep).await?;
        assert_eq!(
            client.state.borrow().offer.as_ref().and_then(Offer::card),
            None,
            "a refusal needs no notice"
        );
        let offer = client.offered().await?;
        client
            .act(Action::Model(ModelSelection {
                model: Some("fixture/other".into()),
                effort: None,
            }))
            .await?;
        let state = client.state.borrow().clone();
        let ended = state.offer.ok_or("the end is not shown")?;
        assert_eq!(ended.reason, Some(StaleReason::ModelChanged));
        assert_eq!(ended.target, offer.target);
        let hidden = client
            .act(Action::NextModel(Decision {
                target: ended.target,
                choice: Choice::Dismiss,
            }))
            .await?;
        assert_eq!(hidden.offer, None);
        Ok(())
    })
    .await
}

/// The menu saves, a new chat uses the value, and removing it lets the next
/// one inherit again; the open chat never moves.
#[tokio::test]
async fn the_menu_default_applies_to_new_chats_only() -> Result<()> {
    use default_model::Change;
    // The menu is the operator's own command: it needs no pilot mode.
    with_control("off", "", |mut client| async move {
        let shown = client.until(|state| state.default_model.is_some()).await?;
        let first = shown.current.ok_or("no session")?;
        let props = shown.default_model.ok_or("no setting")?;
        assert_eq!(
            (props.saved, props.candidate.as_deref()),
            (None, Some("fixture/default"))
        );
        let saved = client
            .act(Action::ChangeDefaultModel(Change::Set(
                "fixture/other".into(),
            )))
            .await?;
        assert_eq!(saved.error, None);
        assert!(
            saved
                .notice
                .is_some_and(|text| text.contains("fixture/other"))
        );
        assert_eq!(saved.model.as_deref(), Some("fixture/default"));
        let props = saved.default_model.ok_or("no setting")?;
        assert_eq!(props.saved.as_deref(), Some("fixture/other"));

        let created = client.act(Action::Create(String::new())).await?;
        assert_eq!(created.model.as_deref(), Some("fixture/other"));
        client.answered_by("Hello", "other").await?;
        let back = client.act(Action::Switch(first)).await?;
        assert_eq!(back.model.as_deref(), Some("fixture/default"));

        let reset = client
            .act(Action::ChangeDefaultModel(Change::Reset))
            .await?;
        assert_eq!(reset.default_model.and_then(|props| props.saved), None);
        let created = client.act(Action::Create(String::new())).await?;
        assert_eq!(created.model.as_deref(), Some("fixture/default"));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn an_offered_default_is_saved_only_from_its_own_card() -> Result<()> {
    with_control("settings", "", |mut client| async move {
        client.send("Use the other model for new chats").await?;
        let (stream, _) = accept(&client.listener).await?;
        call(
            stream,
            "setting_propose",
            json!({"key":"conversation.default_model","operation":"set","value":"fixture/other"}),
        )
        .await?;
        let (stream, _) = accept(&client.listener).await?;
        done(stream).await?;
        let state = client
            .until(|state| !state.busy && state.default_model_offer.is_some())
            .await?;
        assert!(state.entries.iter().any(|entry| entry.waiting));
        let first = state.current.ok_or("no session")?;
        let offer = state.default_model_offer.ok_or("no offer")?;
        let decide = |choice| {
            offer
                .decide(choice)
                .map(Action::DecideDefaultModel)
                .ok_or("the card does not offer it")
        };

        // Another chat neither shows the card nor accepts its decision.
        let other = client.act(Action::Create(String::new())).await?;
        assert_eq!(other.default_model_offer, None);
        let refused = client.act(decide(Choice::Save)?).await?;
        assert!(refused.error.is_some());
        assert_eq!(refused.default_model.and_then(|props| props.saved), None);

        client.act(Action::Switch(first)).await?;
        let saved = client.act(decide(Choice::Save)?).await?;
        assert_eq!(saved.error, None);
        assert_eq!(
            saved.default_model.and_then(|props| props.saved).as_deref(),
            Some("fixture/other")
        );
        let ended = saved.default_model_offer.ok_or("the end is not shown")?;
        assert_eq!(ended.proposal.status, ProposalStatus::Applied);
        let dismiss = ended.decide(Choice::Dismiss).ok_or("cannot be closed")?;
        let hidden = client.act(Action::DecideDefaultModel(dismiss)).await?;
        assert_eq!(hidden.default_model_offer, None);
        // This chat still answers on its own model.
        client.answered_by("Hello", "local").await?;
        Ok(())
    })
    .await
}
