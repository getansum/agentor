use std::{num::NonZeroU32, sync::Mutex};

use agentor_core::{CompactionSnapshot, SessionError, SessionProgress};
use agentor_model::{
    AssistantMessage, FinishReason, Message, ModelError, ModelEvent, ModelRequest, ModelResponse,
    ModelStream, StreamExt,
};
use futures_util::stream;

use super::*;

struct Fixture {
    requests: Mutex<Vec<ModelRequest>>,
    reply: Result<String, ModelError>,
}

impl Fixture {
    fn new(reply: Result<&'static str, ModelError>) -> Self {
        Self {
            requests: Mutex::default(),
            reply: reply.map(str::to_owned),
        }
    }
}

impl ModelProvider for Fixture {
    fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
        self.requests.lock().unwrap().push(request);
        stream::iter([self.reply.as_deref().map_err(|error| *error).map(|text| {
            ModelEvent::Completed(ModelResponse {
                message: assistant(text),
                finish_reason: FinishReason::Stop,
                usage: Some(agentor_model::TokenUsage {
                    input_tokens: Some(42),
                    ..Default::default()
                }),
            })
        })])
        .boxed()
    }
}

fn assistant(text: &str) -> AssistantMessage {
    AssistantMessage {
        content: Some(text.into()),
        tool_calls: vec![],
        continuation: None,
    }
}

/// Context sizes are estimated with a real tokenizer, where one repeated word
/// is about one token. The repetitions hold the budget boundaries exactly.
fn turn_session(window: u32, old_reps: usize, recent_reps: usize) -> (Session, Vec<Message>) {
    let history = vec![
        Message::User {
            content: "original task".into(),
        },
        Message::Assistant(assistant(&"old ".repeat(old_reps))),
        Message::User {
            content: "clarification".into(),
        },
        Message::Assistant(assistant(&"recent ".repeat(recent_reps))),
    ];
    let mut session = Session::new("fixture".into(), "instructions".into(), vec![])
        .with_model_limits(NonZeroU32::new(window), None);
    session.restore_history(history.clone()).unwrap();
    session.start_turn("current ".repeat(50)).unwrap();
    (session, history)
}

fn refresh_session() -> (Session, Vec<Message>, CompactionSnapshot) {
    let (_, mut history) = turn_session(8192, 5800, 5500);
    history.extend([
        Message::User {
            content: "latest ".repeat(4900),
        },
        Message::Assistant(assistant("latest reply")),
    ]);
    let mut session = Session::new("fixture".into(), "instructions".into(), vec![])
        .with_model_limits(NonZeroU32::new(8192), None)
        // Keep the latest turn next to the summary instead of freeing half of the window.
        .with_context_policy(agentor_protocol::ContextPolicy {
            compact_at: 100,
            compact_to: 99,
            ..Default::default()
        });
    session.restore_history(history.clone()).unwrap();
    let previous = CompactionSnapshot {
        covered_messages: 2,
        summary: "Earlier decision: preserve verified settings.".into(),
    };
    session.restore_compaction(previous.clone()).unwrap();
    session.start_turn("current ".repeat(50)).unwrap();
    (session, history, previous)
}

#[tokio::test]
async fn runtime_attempts_compaction_before_sending_the_turn()
-> Result<(), Box<dyn std::error::Error>> {
    let (_, original) = turn_session(8192, 5800, 230);
    let session = Session::new("fixture".into(), "instructions".into(), vec![])
        .with_model_limits(NonZeroU32::new(8192), None);
    let provider = std::sync::Arc::new(Fixture::new(Ok("summary fixture")));
    let dir = tempfile::tempdir()?;
    crate::test_support::save_dialogue(dir.path(), &original);
    let handle = crate::SessionHandle::from_parts(
        session,
        provider.clone(),
        crate::Workspace::new(dir.path())?,
        crate::read_only_policy(),
        crate::tools::Editing::default(),
        Some(crate::test_support::fixture_tape(dir.path())),
        None,
    )?;
    handle.send_message("current ".repeat(50))?.wait().await?;
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0]
            .instructions
            .as_deref()
            .unwrap()
            .contains("handoff")
    );
    assert!(serde_json::to_string(&requests[1].messages)?.contains("summary fixture"));
    assert_eq!(handle.runtime_usage().input_tokens, Some(84));
    Ok(())
}

#[tokio::test]
async fn summarizes_only_the_omitted_prefix_and_uses_it_in_the_next_request() {
    let (mut session, original) = turn_session(8192, 5800, 230);
    let provider = Fixture::new(Ok("previous work"));
    let token = CancellationToken::new();
    assert!(
        maybe_generate_and_install(&mut session, &provider, &token)
            .await
            .unwrap()
    );

    let snapshot = session.compaction_snapshot().unwrap();
    assert_eq!(snapshot.covered_messages, 2);
    assert_eq!(snapshot.summary, "previous work");
    assert!(session.last_context_report().is_none());
    let outcome = session.step(&provider, token, |_| Ok(())).await.unwrap();
    assert_eq!(outcome, SessionProgress::Finished(FinishReason::Stop));
    assert!(session.history().unwrap().starts_with(&original));

    let requests = provider.requests.lock().unwrap();
    let [summary, turn] = requests.as_slice() else {
        panic!("expected one summary request and one conversation request");
    };
    assert!(summary.tools.is_empty());
    assert!(summary.model == "fixture");
    let [Message::User { content }] = summary.messages.as_slice() else {
        panic!("expected a single history data message");
    };
    let summarized: Vec<Vec<Message>> = serde_json::from_str(content).unwrap();
    assert!(summarized == vec![original[..2].to_vec()]);
    assert!(
        matches!(turn.messages.get(1), Some(Message::Assistant(reply)) if reply.content.as_deref() == Some("Summary of earlier conversation:\nprevious work"))
    );
    assert!(turn.messages[0] == original[0]);
    assert!(turn.messages[2..].starts_with(&original[2..]));
    assert!(
        matches!(turn.messages.last(), Some(Message::User { content }) if content.starts_with("current "))
    );
}

#[tokio::test]
async fn skips_unknown_window_unpressured_cancelled_and_already_summarized_turns() {
    let provider = Fixture::new(Ok("unexpected"));
    let token = CancellationToken::new();
    for window in [0, 16000] {
        let (mut session, _) = turn_session(window, 5800, 230);
        assert!(
            !maybe_generate_and_install(&mut session, &provider, &token)
                .await
                .unwrap()
        );
    }
    let (mut session, _) = turn_session(8192, 5800, 230);
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(
        !maybe_generate_and_install(&mut session, &provider, &cancelled)
            .await
            .unwrap()
    );

    // The installed summary already covers every turn that would be omitted.
    let (mut session, _) = turn_session(8192, 5800, 230);
    let summary = CompactionSnapshot {
        covered_messages: 2,
        summary: "already installed".into(),
    };
    session.restore_compaction(summary.clone()).unwrap();
    assert!(
        !maybe_generate_and_install(&mut session, &provider, &token)
            .await
            .unwrap()
    );
    assert_eq!(session.compaction_snapshot(), Some(summary));
    assert!(provider.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn refreshes_from_previous_summary_and_newly_omitted_turns_without_losing_history() {
    let (mut session, history, previous) = refresh_session();
    let refreshed = "Earlier decision: preserve verified settings. Recent work verified.";
    let provider = Fixture::new(Ok(refreshed));
    let token = CancellationToken::new();
    assert!(
        maybe_generate_and_install(&mut session, &provider, &token)
            .await
            .unwrap()
    );
    assert_eq!(
        session.compaction_snapshot(),
        Some(CompactionSnapshot {
            covered_messages: 4,
            summary: refreshed.into(),
        })
    );
    assert!(session.last_context_report().is_none());
    session.step(&provider, token, |_| Ok(())).await.unwrap();
    assert!(session.history().unwrap().starts_with(&history));

    let requests = provider.requests.lock().unwrap();
    let [summary, turn] = requests.as_slice() else {
        panic!("expected one refresh request and one conversation request");
    };
    assert!(summary.tools.is_empty());
    let [Message::User { content }] = summary.messages.as_slice() else {
        panic!("expected a single refresh data message");
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(content).unwrap(),
        serde_json::json!({
            "previous_summary": previous.summary,
            "new_turns": [&history[2..4]],
        })
    );
    assert!(matches!(
        &turn.messages[2],
        Message::Assistant(reply) if reply.content == Some(format!("Summary of earlier conversation:\n{refreshed}"))
    ));
    assert!(turn.messages[..2] == [history[0].clone(), history[2].clone()]);
    assert!(turn.messages[3..].starts_with(&history[4..]));
    assert!(matches!(
        turn.messages.last(),
        Some(Message::User { content }) if content == &"current ".repeat(50)
    ));
    let report = session.last_context_report().unwrap();
    assert_eq!(report.summarized_history_turns, 2);
    assert_eq!(report.omitted_history_turns, 2);
    assert_eq!(report.included_history_turns, 1);
}

#[tokio::test]
async fn failed_refresh_preserves_previous_summary_and_recent_context() {
    let oversized = Fixture {
        requests: Mutex::default(),
        reply: Ok("extra details ".repeat(500)),
    };
    let failed = Fixture::new(Err(ModelError::Network));
    let token = CancellationToken::new();
    for (provider, displaces_history) in [(&oversized, true), (&failed, false)] {
        let (mut session, history, previous) = refresh_session();
        let result = maybe_generate_and_install(&mut session, provider, &token).await;
        if displaces_history {
            assert!(matches!(
                result,
                Err(GenerateCompactionError::Session(
                    SessionError::CompactionSummaryTooLarge { .. }
                ))
            ));
        } else {
            assert!(matches!(
                result,
                Err(GenerateCompactionError::Request(
                    super::super::CompactionRequestError::Summary(
                        super::super::SummarizeError::Provider(ModelError::Network)
                    )
                ))
            ));
        }
        assert_eq!(session.compaction_snapshot(), Some(previous.clone()));
        assert!(session.last_context_report().is_none());
        let conversation = Fixture::new(Ok("normal reply"));
        session
            .step(&conversation, token.clone(), |_| Ok(()))
            .await
            .unwrap();
        assert!(session.history().unwrap().starts_with(&history));
        let requests = conversation.requests.lock().unwrap();
        let messages = &requests[0].messages;
        assert!(
            matches!(&messages[0], Message::System { content } if content.contains("omitted without a summary"))
        );
        assert!(matches!(
            &messages[2],
            Message::Assistant(reply) if reply.content == Some(format!("Summary of earlier conversation:\n{}", previous.summary))
        ));
        assert!(messages[3] == history[2]);
        assert!(messages[4..].starts_with(&history[4..]));
    }
}

#[tokio::test]
async fn interrupted_chunked_refresh_keeps_checkpoint_after_reopen_with_smaller_window() {
    struct Interrupted(Fixture);
    impl ModelProvider for Interrupted {
        fn stream(&self, request: ModelRequest, cancellation: CancellationToken) -> ModelStream {
            if self.0.requests.lock().unwrap().is_empty() {
                return self.0.stream(request, cancellation);
            }
            self.0.requests.lock().unwrap().push(request);
            stream::iter([Err(ModelError::Interrupted)]).boxed()
        }
    }
    let (_, mut history, mut previous) = refresh_session();
    history[2] = Message::User {
        content: format!("decision: sqlite {}", "я\\\"\n".repeat(1700)),
    };
    previous.summary = format!("original goal {}", "decision ".repeat(380));
    let open = |window| {
        let mut session = Session::new("fixture".into(), "instructions".into(), vec![])
            .with_model_limits(NonZeroU32::new(window), NonZeroU32::new(128));
        session.restore_history(history.clone()).unwrap();
        session.restore_compaction(previous.clone()).unwrap();
        session.start_turn("continue".into()).unwrap();
        session
    };
    let mut session = open(7200);
    let interrupted = Interrupted(Fixture::new(Ok("partial checkpoint")));
    let token = CancellationToken::new();
    let result = maybe_generate_and_install(&mut session, &interrupted, &token).await;
    assert!(
        matches!(
            result,
            Err(GenerateCompactionError::Request(
                super::super::CompactionRequestError::Summary(
                    super::super::SummarizeError::IncompleteResponse
                )
            ))
        ),
        "{result:?}"
    );
    assert_eq!(interrupted.0.requests.lock().unwrap().len(), 2);
    assert_eq!(session.compaction_snapshot().as_ref(), Some(&previous));
    session.abort_turn().unwrap();
    assert!(session.history().unwrap().starts_with(&history));
    let mut reopened = open(4500);
    let recovered = Fixture::new(Ok("original goal; decision: sqlite"));
    assert!(
        maybe_generate_and_install(&mut reopened, &recovered, &token)
            .await
            .unwrap()
    );
    assert_eq!(
        reopened.compaction_snapshot().unwrap().summary,
        "original goal; decision: sqlite"
    );
    reopened.abort_turn().unwrap();
    assert!(reopened.history().unwrap().starts_with(&history));
    let requests = recovered.requests.lock().unwrap();
    assert!(requests.len() > 2);
    assert!(
        serde_json::to_string(&requests[0].messages)
            .unwrap()
            .contains("original goal")
    );
}

#[test]
fn stale_refresh_cannot_replace_a_newer_summary() {
    let (mut session, _, previous) = refresh_session();
    let (candidate, _) = session.prepare_automatic_compaction().unwrap().unwrap();
    let newer = CompactionSnapshot {
        summary: "Newer independently installed summary".into(),
        ..previous
    };
    session.restore_compaction(newer.clone()).unwrap();
    assert!(matches!(
        session.install_compaction(candidate, "stale refresh".into()),
        Err(SessionError::StaleCompactionCandidate)
    ));
    assert_eq!(session.compaction_snapshot(), Some(newer));
}

#[tokio::test]
async fn preflights_the_standalone_request_and_leaves_failed_candidates_uninstalled() {
    let provider = Fixture::new(Err(ModelError::Network));
    let token = CancellationToken::new();
    // This window fits a regular request but not even the summary envelope
    // plus its response reserve. No provider request may escape preflight.
    let (mut session, _) = turn_session(1150, 5800, 230);
    assert!(matches!(
        maybe_generate_and_install(&mut session, &provider, &token).await,
        Err(GenerateCompactionError::Request(
            super::super::CompactionRequestError::Summary(
                super::super::SummarizeError::RequestOverBudget
            )
        ))
    ));
    assert!(provider.requests.lock().unwrap().is_empty());
    assert!(session.compaction_snapshot().is_none());

    let (mut session, _) = turn_session(8192, 5800, 230);
    assert!(
        maybe_generate_and_install(&mut session, &provider, &token)
            .await
            .is_err()
    );
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
    assert!(session.compaction_snapshot().is_none());
}

#[tokio::test]
async fn falls_back_when_acceptable_summary_response_cannot_fit_regular_request() {
    // A refresh: installing must fit alongside the retained latest turn.
    let (mut session, _, previous) = refresh_session();
    let provider = Fixture {
        requests: Mutex::default(),
        reply: Ok("too long ".repeat(450)),
    };
    let token = CancellationToken::new();
    assert!(matches!(
        maybe_generate_and_install(&mut session, &provider, &token).await,
        Err(GenerateCompactionError::Session(
            SessionError::CompactionSummaryTooLarge { .. }
        ))
    ));
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
    assert_eq!(session.compaction_snapshot(), Some(previous));
    let conversation = Fixture::new(Ok("normal reply"));
    assert_eq!(
        session
            .step(&conversation, token, |_| Ok(()))
            .await
            .unwrap(),
        SessionProgress::Finished(FinishReason::Stop)
    );
    assert_eq!(
        session.last_context_report().unwrap().omitted_history_turns,
        2
    );
}
