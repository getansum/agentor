//! A model may repeat one thought until the output limit of its server.

use super::*;

/// Plays one list of events per request.
struct Script {
    requests: Mutex<Vec<ModelRequest>>,
    answers: Mutex<VecDeque<Vec<ModelEvent>>>,
}

impl Script {
    fn new(answers: impl IntoIterator<Item = Vec<ModelEvent>>) -> Self {
        Self {
            requests: Mutex::default(),
            answers: Mutex::new(answers.into_iter().collect()),
        }
    }
}

impl ModelProvider for Script {
    fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
        self.requests.lock().unwrap().push(request);
        let events = self.answers.lock().unwrap().pop_front().unwrap();
        Box::pin(stream::iter(events.into_iter().map(Ok)))
    }
}

fn looping() -> Vec<ModelEvent> {
    let passage = "Now I am ready to start. First I will verify the API, then wire up the module. ";
    (0..1000)
        .map(|_| ModelEvent::ReasoningDelta(passage.into()))
        .chain([ModelEvent::Completed(done_response())])
        .collect()
}

async fn step(session: &mut Session, provider: &Script) -> Result<SessionProgress, SessionError> {
    session
        .step(provider, CancellationToken::new(), |_| Ok(()))
        .await
}

#[tokio::test]
async fn looped_reasoning_is_discarded_and_the_model_is_told_to_act() {
    let provider = Script::new([
        looping(),
        vec![ModelEvent::Completed(tool_response(&[("a", "read")]))],
        vec![ModelEvent::Completed(done_response())],
    ]);
    let mut session = Session::new("model".into(), String::new(), vec![]);
    session.start_turn("Go".into()).unwrap();
    let progress = step(&mut session, &provider).await.unwrap();
    assert_eq!(progress, SessionProgress::ReasoningLooped);
    let progress = step(&mut session, &provider).await.unwrap();
    assert_eq!(progress, SessionProgress::ToolsRequested);
    session.submit_result(tool_result("a")).unwrap();
    step(&mut session, &provider).await.unwrap();

    let requests = provider.requests.lock().unwrap();
    let told: Vec<_> = requests
        .iter()
        .map(|request| {
            serde_json::to_string(&request.messages)
                .unwrap()
                .contains("repeated the same passage")
        })
        .collect();
    assert_eq!(told, [false, true, false]);
    // The discarded answer left no message behind.
    assert_eq!(requests[1].messages.len(), 1);
}

#[tokio::test]
async fn repeated_loops_and_loops_after_visible_text_pause_the_turn() {
    let mut after_text = looping();
    after_text.insert(0, ModelEvent::TextDelta("Done: ".into()));
    for (answers, discarded) in [
        (vec![looping(), looping(), looping()], 2),
        (vec![after_text], 0),
    ] {
        let provider = Script::new(answers);
        let mut session = Session::new("model".into(), String::new(), vec![]);
        session.start_turn("Go".into()).unwrap();
        for _ in 0..discarded {
            let progress = step(&mut session, &provider).await.unwrap();
            assert_eq!(progress, SessionProgress::ReasoningLooped);
        }
        assert!(matches!(
            step(&mut session, &provider).await,
            Err(SessionError::NoProgress(_))
        ));
    }
}
