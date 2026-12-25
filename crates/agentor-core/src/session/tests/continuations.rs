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

/// The provider state of each message, in the order of the history.
fn state(messages: &[Message]) -> Vec<Option<Arc<Continuation>>> {
    messages
        .iter()
        .map(|message| match message {
            Message::Assistant(answer) => answer.continuation.clone(),
            _ => None,
        })
        .collect()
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
    assert_eq!(
        state(session.history_for_save().unwrap()),
        vec![None, stored(1), None]
    );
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
    assert_eq!(state(&requests[0].messages), vec![None]);
    let second = &requests[1];
    assert_eq!(state(&second.messages), vec![None, stored(1), None]);
    // The request itself stays portable: its serialized form has no provider state.
    let portable = serde_json::to_value(second).unwrap();
    assert!(!portable.to_string().contains("step"));
    drop(requests);
    // The final answer brought state of its own.
    let kept = state(session.history_for_save().unwrap());
    assert_eq!(kept.len(), 4);
    assert_eq!(kept[3].as_deref(), entry(2).as_ref());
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
    let messages = session.history_for_save().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(state(messages), vec![None, stored(1), None, stored(2)]);
}

#[test]
fn restored_history_and_a_question_checkpoint_keep_the_state_of_their_messages() {
    let mut session = Session::new("model".into(), String::new(), Vec::new());
    let question = || Message::User {
        content: "question".into(),
    };
    session
        .restore_history(vec![
            question(),
            Message::Assistant(AssistantMessage {
                content: Some("answer".into()),
                tool_calls: vec![],
                continuation: stored(2),
            }),
        ])
        .unwrap();
    assert_eq!(
        state(session.history_for_save().unwrap()),
        vec![None, stored(2)]
    );

    // A question checkpoint keeps the state of the message that asked.
    session
        .restore_at_question(
            vec![
                question(),
                Message::Assistant(AssistantMessage {
                    continuation: stored(4),
                    ..tool_response(&[("call-1", "question")]).message
                }),
            ],
            "call-1",
        )
        .unwrap();
    assert_eq!(
        state(session.history_at_question("call-1").unwrap()),
        vec![None, stored(4)]
    );
}

/// Guidance with an image belongs to the running turn, live and restored: a
/// summary that counts turns must not see one more.
#[tokio::test]
async fn guidance_with_an_image_does_not_open_a_turn() {
    let provider = Remembering::new([
        tool_response(&[("call-1", "read")]),
        done_response(),
        done_response(),
    ]);
    let mut session = Session::new("model".into(), String::new(), Vec::new());
    session.start_turn("first".into()).unwrap();
    answer(&mut session, &provider).await;
    session.submit_result(tool_result("call-1")).unwrap();
    session
        .steer_with_images(
            "like this".into(),
            vec![agentor_model::ImageRef {
                width: 1,
                height: 1,
                mime: "image/png".into(),
                digest: "fixture".into(),
                render_edge: None,
            }],
        )
        .unwrap();
    assert_eq!(session.active_turn_messages().len(), 4);
    answer(&mut session, &provider).await;
    session.start_turn("second".into()).unwrap();
    answer(&mut session, &provider).await;
    assert!(session.prepare_compaction(2).is_ok());
    assert!(session.prepare_compaction(3).is_err());

    let saved = crate::RestoredHistory {
        messages: session.history().unwrap().to_vec(),
    };
    let records: Vec<_> = (1..)
        .zip(saved.records())
        .map(|(position, payload)| super::super::projection_tests::record(position, payload))
        .collect();
    let restored = crate::project(&records).unwrap().history_for_model();
    assert!(restored.messages == saved.messages);
}
