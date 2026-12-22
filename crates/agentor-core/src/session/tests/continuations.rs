//! Provider state belongs to the session: it is kept with the message it was produced
//! with, travels with the next request and is cut together with the history.
use std::sync::Arc;

use super::*;

/// Answers with canned responses and, like an adapter that keeps no memory of its
/// own, returns provider state with each of them. Requests are recorded.
struct Remembering {
    requests: Mutex<Vec<ModelRequest>>,
    responses: Mutex<VecDeque<ModelResponse>>,
}

impl Remembering {
    fn new(responses: impl IntoIterator<Item = ModelResponse>) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(responses.into_iter().collect()),
        }
    }
}

impl ModelProvider for Remembering {
    fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
        let mut requests = self.requests.lock().unwrap();
        requests.push(request);
        let step = requests.len();
        drop(requests);
        let response = self.responses.lock().unwrap().pop_front().unwrap();
        Box::pin(stream::iter([
            Ok(ModelEvent::Continuation(Continuation {
                kind: "fixture".into(),
                state: serde_json::json!({ "step": step }),
            })),
            Ok(ModelEvent::Completed(response)),
        ]))
    }
}

fn entry(step: u64) -> Option<Continuation> {
    Some(Continuation {
        kind: "fixture".into(),
        state: serde_json::json!({ "step": step }),
    })
}

fn stored(step: u64) -> Option<Arc<Continuation>> {
    entry(step).map(Arc::new)
}

async fn answer(session: &mut Session, provider: &Remembering) -> SessionProgress {
    session
        .step(provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap()
}

#[tokio::test]
async fn provider_state_is_kept_with_its_message_and_sent_with_the_next_request() {
    let provider = Remembering::new([tool_response(&[("call-1", "read")]), done_response()]);
    let mut session = Session::new("model".into(), "instructions".into(), Vec::new());
    session.start_turn("start".into()).unwrap();
    assert_eq!(
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap(),
        SessionProgress::ToolsRequested
    );
    session.submit_result(tool_result("call-1")).unwrap();
    // A submitted batch is a safe checkpoint; the answer that requested it keeps its state.
    let History {
        continuations: state,
        ..
    } = session.history_for_save_with_continuations().unwrap();
    assert_eq!(state, vec![None, stored(1), None]);
    assert_eq!(
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap(),
        SessionProgress::Finished(FinishReason::Stop)
    );

    let requests = provider.requests.lock().unwrap();
    // The first request had nothing to send. The second carries the state of the
    // message it was produced with, and nothing anywhere else.
    assert!(requests[0].continuations.iter().all(Option::is_none));
    let second = &requests[1];
    assert_eq!(second.continuations.len(), second.messages.len());
    assert_eq!(second.continuations[1].as_deref(), entry(1).as_ref());
    assert!(second.continuations[0].is_none() && second.continuations[2].is_none());
    // The request itself stays portable: its serialized form has no provider state.
    let portable = serde_json::to_value(second).unwrap();
    assert!(portable.get("continuations").is_none());
    assert!(!portable.to_string().contains("step"));
    drop(requests);
    // The final answer brought state of its own.
    let History {
        continuations: state,
        ..
    } = session.history_for_save_with_continuations().unwrap();
    assert_eq!(state.len(), 4);
    assert_eq!(state[3].as_deref(), entry(2).as_ref());
}

#[tokio::test]
async fn aborting_a_turn_cuts_provider_state_with_its_messages() {
    let provider = Remembering::new([
        tool_response(&[("call-1", "read")]),
        done_response(),
        tool_response(&[("call-2", "read")]),
    ]);
    let mut session = Session::new("model".into(), "instructions".into(), Vec::new());
    session.start_turn("first".into()).unwrap();
    answer(&mut session, &provider).await;
    session.submit_result(tool_result("call-1")).unwrap();
    answer(&mut session, &provider).await;
    session.start_turn("aborted".into()).unwrap();
    answer(&mut session, &provider).await;
    session.abort_turn().unwrap();
    // The unanswered request and the answer it prompted are gone with their state.
    let History {
        messages,
        continuations: state,
    } = session.history_for_save_with_continuations().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(state, vec![None, stored(1), None, stored(2)]);
}

#[tokio::test]
async fn restored_history_keeps_state_only_where_the_provider_wrote_it() {
    let mut session = Session::new("model".into(), String::new(), Vec::new());
    let answer = || {
        Message::Assistant(AssistantMessage {
            content: Some("answer".into()),
            tool_calls: vec![],
        })
    };
    // One entry sits on a user message and one past the end of the history.
    session
        .restore_history_with(
            vec![
                Message::User {
                    content: "question".into(),
                },
                answer(),
            ],
            vec![entry(1), entry(2), entry(3)],
        )
        .unwrap();
    let History {
        continuations: state,
        ..
    } = session.history_for_save_with_continuations().unwrap();
    assert_eq!(state, vec![None, stored(2)]);

    // A question checkpoint keeps the state of the message that asked.
    let checkpoint = vec![
        Message::User {
            content: "question".into(),
        },
        Message::Assistant(tool_response(&[("call-1", "question")]).message),
    ];
    session
        .restore_at_question_with(checkpoint, vec![None, entry(4)], "call-1")
        .unwrap();
    let History {
        continuations: state,
        ..
    } = session
        .history_at_question_with_continuations("call-1")
        .unwrap();
    assert_eq!(state, vec![None, stored(4)]);
    session.abort_turn().unwrap();

    // Portable history alone restores none.
    session
        .restore_history(vec![Message::User {
            content: "again".into(),
        }])
        .unwrap();
    let History {
        continuations: state,
        ..
    } = session.history_for_save_with_continuations().unwrap();
    assert_eq!(state, vec![None]);
}
