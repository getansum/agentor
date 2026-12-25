//! When a step summarizes, how much it covers and what the next requests contain.
use agentor_protocol::ContextPolicy;

use super::*;

/// Answers summary requests by its own script and conversation requests with tool
/// calls that never end. Summary requests are the ones without tools.
struct Harness {
    conversation: Mutex<Vec<ModelRequest>>,
    summaries: Mutex<Vec<Option<String>>>,
    attempts: Mutex<usize>,
}

impl Harness {
    /// `summaries` are used from the end; the last one is repeated.
    fn new(summaries: impl Into<Vec<Option<String>>>) -> Self {
        Self {
            conversation: Mutex::default(),
            summaries: Mutex::new(summaries.into()),
            attempts: Mutex::default(),
        }
    }

    fn attempts(&self) -> usize {
        *self.attempts.lock().unwrap()
    }
}

impl ModelProvider for Harness {
    fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
        let event = if request.instructions.as_deref() == Some("summarize") {
            *self.attempts.lock().unwrap() += 1;
            let mut summaries = self.summaries.lock().unwrap();
            let summary = if summaries.len() > 1 {
                summaries.pop().unwrap()
            } else {
                summaries[0].clone()
            };
            summary.ok_or(ModelError::Network).map(|text| {
                ModelEvent::Completed(ModelResponse {
                    message: AssistantMessage {
                        content: Some(text),
                        tool_calls: vec![],
                        continuation: None,
                    },
                    ..done_response()
                })
            })
        } else {
            let mut requests = self.conversation.lock().unwrap();
            requests.push(request);
            Ok(ModelEvent::Completed(tool_response(&[(
                &format!("call{}", requests.len()),
                "read",
            )])))
        };
        Box::pin(stream::iter([event]))
    }
}

fn summarize<'a>(
    provider: &'a dyn ModelProvider,
    model: &'a str,
    _: &'a CompactionCandidate,
    _: NonZeroU32,
    cancellation: &'a CancellationToken,
) -> std::pin::Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>> {
    Box::pin(async move {
        let mut request = Session::new(model.into(), "summarize".into(), vec![]).request;
        request.messages.push(Message::User {
            content: "history".into(),
        });
        let mut stream = provider.stream(request, cancellation.clone());
        match stream.next().await {
            Some(Ok(ModelEvent::Completed(response))) => response.message.content,
            _ => None,
        }
    })
}

fn session(window: u32) -> Session {
    let mut session = Session::new("model".into(), "Base rules".into(), vec![])
        .with_model_limits(NonZeroU32::new(window), NonZeroU32::new(128));
    session.set_summarizer(summarize);
    session
}

async fn step(session: &mut Session, provider: &Harness) {
    session
        .step(provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    let id = session.next_tool().unwrap().id.clone();
    session
        .submit_result(ToolResult {
            tool_call_id: id.clone(),
            content: format!("{id} {}", "output ".repeat(400)),
            images: vec![],
        })
        .unwrap();
}

fn text(message: &Message) -> String {
    serde_json::to_string(message).unwrap()
}

#[tokio::test]
async fn a_long_turn_is_summarized_in_large_pieces_at_closed_steps() {
    const STEPS: usize = 120;
    let provider = Harness::new([Some("steps recorded".into())]);
    let mut session = session(16_384);
    session.start_turn("Fix every report".into()).unwrap();
    for index in 0..STEPS {
        if index == 5 {
            session.steer("Keep the logs".into()).unwrap();
        }
        step(&mut session, &provider).await;
    }
    assert!(session.active_turn_messages().len() > 2 * STEPS);
    let attempts = provider.attempts();
    // Each summary frees about 40% of the window, so it pays for many steps.
    assert!((1..=STEPS / 8).contains(&attempts), "{attempts} summaries");

    let requests = std::mem::take(&mut *provider.conversation.lock().unwrap());
    for (index, request) in requests.iter().enumerate() {
        let request = Message::User {
            content: serde_json::to_string(&request.messages).unwrap(),
        };
        let request = text(&request);
        assert_eq!(request.matches("Fix every report").count(), 1);
        if index > 0 {
            assert!(request.contains(&format!("call{index} output")), "{index}");
        }
    }
    let last = &requests[STEPS - 1].messages;
    assert!(
        text(&last[0]).contains("steps recorded") && text(&last[0]).contains("still in progress")
    );
    assert!(last[1] == user("Fix every report"));
    assert!(
        matches!(&last[2], Message::Steering { content, .. } if content.starts_with("Keep the logs\n\n[Agentor status"))
    );
    HistoryGroup::new(last, 0).unwrap();
    let report = session.last_context_report().unwrap();
    assert_eq!(report.summarized_history_turns, 0);
    assert!(report.summarized_messages > STEPS);
    assert!(report.breakdown.is_some());

    // The saved position restores the same request, also after the turn has ended.
    let snapshot = session.compaction_snapshot().unwrap();
    session.abort_turn().unwrap();
    let history = session.history().unwrap().to_vec();
    let mut restored = self::session(16_384);
    restored.restore_history(history).unwrap();
    restored.restore_compaction(snapshot.clone()).unwrap();
    let resumed = Harness::new([None]);
    for session in [&mut session, &mut restored] {
        session.start_turn("Next".into()).unwrap();
        session
            .step(&resumed, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
    }
    let requests = resumed.conversation.lock().unwrap();
    assert!(requests[0].messages == requests[1].messages);
    assert!(matches!(
        restored.restore_compaction(CompactionSnapshot {
            covered_messages: snapshot.covered_messages + 1,
            ..snapshot
        }),
        Err(SessionError::InvalidHistory(_))
    ));
}

#[tokio::test]
async fn a_failed_summary_waits_for_growth_and_loses_nothing_below_the_limit() {
    let provider = Harness::new([None]);
    let mut session = session(16_384);
    let old = "word ".repeat(6000);
    let history: Vec<_> = (0..2)
        .flat_map(|_| [user(&old), Message::Assistant(done_response().message)])
        .collect();
    session.restore_history(history.clone()).unwrap();
    session.start_turn("Go on".into()).unwrap();
    // Above the 90% threshold, but everything still fits.
    session.steer("more ".repeat(2000)).unwrap();
    step(&mut session, &provider).await;
    assert_eq!(provider.attempts(), 1);
    let report = *session.last_context_report().unwrap();
    assert_eq!(report.included_history_turns, 2);
    assert!(!report.automatic_summary_failed);
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    assert_eq!(provider.attempts(), 1, "one small step is not growth");
    session.abort_turn().unwrap();

    // A provider failure is worth another try in the next turn.
    session.start_turn("Again".into()).unwrap();
    step(&mut session, &provider).await;
    assert_eq!(provider.attempts(), 2);
}

#[tokio::test]
async fn a_summary_that_does_not_fit_is_not_bought_again_in_the_next_turn() {
    let provider = Harness::new([Some("detail ".repeat(20_000))]);
    let mut session = session(16_384);
    session
        .restore_history(vec![
            user(&"word ".repeat(14_000)),
            Message::Assistant(done_response().message),
        ])
        .unwrap();
    for turn in ["one", "two", "three"] {
        session.start_turn(turn.into()).unwrap();
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
        session.abort_turn().unwrap();
        assert!(session.compaction_snapshot().is_none());
    }
    assert_eq!(provider.attempts(), 1);
}

#[tokio::test]
async fn a_working_limit_applies_to_large_and_unknown_windows_without_capping_the_answer() {
    for window in [None, NonZeroU32::new(1_000_000)] {
        let provider = Harness::new([Some("recorded".into())]);
        let mut session = Session::new("model".into(), "Base rules".into(), vec![])
            .with_model_limits(window, NonZeroU32::new(64_000))
            .with_context_policy(ContextPolicy {
                max_input_tokens: NonZeroU32::new(8000),
                ..ContextPolicy::default()
            });
        session.set_summarizer(summarize);
        session.start_turn("Long task".into()).unwrap();
        for _ in 0..40 {
            step(&mut session, &provider).await;
            let report = session.last_context_report().unwrap();
            assert!(report.estimated_input_tokens.unwrap() <= 8000);
            assert_eq!(report.max_output_tokens, Some(64_000));
        }
        assert!(provider.attempts() > 0);
    }
}

#[tokio::test]
async fn replayed_reasoning_takes_room_and_leaves_with_the_summarized_steps() {
    let provider = Harness::new([Some("recorded".into())]);
    let mut session = session(16_384);
    // 2500 tokens of hidden reasoning with every answer: 15000 in total.
    let state = std::sync::Arc::new(Continuation {
        kind: "openai-chat/reasoning/v1".into(),
        state: serde_json::json!({"model": "model", "reasoning": "r".repeat(10_000)}),
    });
    let history: Vec<_> = (0..6)
        .flat_map(|n| {
            [
                user(&format!("task {n}")),
                Message::Assistant(AssistantMessage {
                    content: Some(format!("answer {n}")),
                    tool_calls: vec![],
                    continuation: Some(state.clone()),
                }),
            ]
        })
        .collect();
    session.restore_history(history).unwrap();
    session.start_turn("Go on".into()).unwrap();
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    assert_eq!(provider.attempts(), 1);
    let requests = provider.conversation.lock().unwrap();
    let kept = requests[0]
        .messages
        .iter()
        .filter(|message| matches!(message, Message::Assistant(a) if a.continuation.is_some()))
        .count() as u64;
    assert!((1..=3).contains(&kept), "{kept}");
    let estimated = session
        .last_context_report()
        .unwrap()
        .estimated_input_tokens
        .unwrap();
    assert!(estimated > kept * 2500 && estimated < 16_384 / 2);
}

fn user(content: &str) -> Message {
    Message::User {
        content: content.into(),
    }
}
