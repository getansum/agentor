//! The environment status reaches the provider with every request and names a
//! change exactly until the model answers under the new value.

use super::*;

struct Recording {
    late: bool,
    requests: Mutex<Vec<ModelRequest>>,
}

impl ModelProvider for Recording {
    fn supports_late_system_messages(&self) -> bool {
        self.late
    }

    fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
        self.requests.lock().unwrap().push(request);
        Box::pin(stream::iter([Ok(ModelEvent::Completed(done_response()))]))
    }
}

fn access(mode: &str) -> Vec<EnvironmentFact> {
    vec![
        EnvironmentFact::new("role", "primary"),
        EnvironmentFact::new("access_mode", mode),
    ]
}

async fn turn(session: &mut Session, provider: &Recording, facts: Vec<EnvironmentFact>) {
    session.set_environment(facts);
    session.start_turn("Go".into()).unwrap();
    session
        .step(provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
}

/// The facts and the change note as the provider received them: one late system
/// message, or the end of the instructions with the note after the last message.
fn status(request: &ModelRequest, late: bool) -> (String, Option<String>) {
    let split = |text: &str| match text.split_once("\n\nChanged since") {
        Some((state, change)) => (state.to_owned(), Some(change.to_owned())),
        None => (text.to_owned(), None),
    };
    if late {
        assert_eq!(request.instructions.as_deref(), Some("Base rules"));
        let Some(Message::System { content }) = request.messages.last() else {
            panic!("a late system message with the status")
        };
        return split(content);
    }
    let instructions = request.instructions.as_deref().unwrap();
    let state = instructions.strip_prefix("Base rules\n\n").unwrap();
    let Some(Message::User { content }) = request.messages.last() else {
        panic!("missing the user message")
    };
    let change = content.strip_prefix("Go").unwrap();
    let change = (!change.is_empty()).then(|| {
        let (_, change) = change.split_once("]\nChanged since").unwrap();
        change.to_owned()
    });
    (state.to_owned(), change)
}

#[tokio::test]
async fn a_changed_fact_is_named_for_one_answer_in_both_placements() {
    for late in [false, true] {
        let provider = Recording {
            late,
            requests: Mutex::default(),
        };
        let mut session = Session::new("model".into(), "Base rules".into(), vec![]);
        turn(&mut session, &provider, access("read_only")).await;
        turn(&mut session, &provider, access("read_write")).await;
        turn(&mut session, &provider, access("read_write")).await;

        let requests = provider.requests.lock().unwrap();
        let seen: Vec<_> = requests.iter().map(|r| status(r, late)).collect();
        for ((state, _), mode) in seen.iter().zip(["read_only", "read_write", "read_write"]) {
            assert_eq!(
                *state,
                format!("Session environment: role=primary; access_mode={mode}.")
            );
        }
        assert!(seen[0].1.is_none());
        let change = seen[1].1.as_ref().unwrap();
        assert!(change.contains("access_mode was read_only, now read_write"));
        assert!(seen[2].1.is_none());
        // The status is request-only: the saved history holds no trace of it.
        assert!(
            !serde_json::to_string(&session.history().unwrap())
                .unwrap()
                .contains("Session environment")
        );
        assert_eq!(
            session.acknowledged_environment(),
            Some(access("read_write").as_slice())
        );
    }
}

#[tokio::test]
async fn a_session_without_facts_sends_no_status() {
    let provider = Recording {
        late: true,
        requests: Mutex::default(),
    };
    let mut session = Session::new("model".into(), "Base rules".into(), vec![]);
    turn(&mut session, &provider, vec![]).await;
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests[0].instructions.as_deref(), Some("Base rules"));
    assert!(
        !requests[0]
            .messages
            .iter()
            .any(|message| matches!(message, Message::System { .. }))
    );
}
