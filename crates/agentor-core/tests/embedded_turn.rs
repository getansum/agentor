use std::{collections::VecDeque, io, sync::Mutex};

use agentor_core::{Session, ToolOutcome, Turn, TurnEvent, TurnHost, TurnOutcome};
use agentor_model::{
    AssistantMessage, CancellationToken, FinishReason, Message, ModelEvent, ModelProvider,
    ModelRequest, ModelResponse, ModelStream, ToolCall, ToolResult,
};
use agentor_protocol::{Question, QuestionId};

struct Provider(Mutex<VecDeque<ModelResponse>>);

impl ModelProvider for Provider {
    fn stream(&self, _: ModelRequest, _: CancellationToken) -> ModelStream {
        let mut responses = self
            .0
            .lock()
            .unwrap_or_else(|error| panic!("provider lock: {error}"));
        let Some(response) = responses.pop_front() else {
            panic!("unexpected model request");
        };
        Box::pin(futures_util::stream::iter([Ok(ModelEvent::Completed(
            response,
        ))]))
    }
}

/// Publishes provider reasoning before the visible text of every response.
struct ReasoningProvider(Mutex<VecDeque<ModelResponse>>);

impl ModelProvider for ReasoningProvider {
    fn stream(&self, _: ModelRequest, _: CancellationToken) -> ModelStream {
        let response = self
            .0
            .lock()
            .unwrap_or_else(|error| panic!("provider lock: {error}"))
            .pop_front()
            .unwrap_or_else(|| panic!("unexpected model request"));
        Box::pin(futures_util::stream::iter([
            Ok(ModelEvent::ReasoningDelta("private ".into())),
            Ok(ModelEvent::ReasoningDelta("thoughts".into())),
            Ok(ModelEvent::TextDelta("visible".into())),
            Ok(ModelEvent::Completed(response)),
        ]))
    }
}

#[derive(Default)]
struct Host {
    started: Vec<String>,
    finished: Vec<String>,
    text: String,
    reasoning: String,
}

impl TurnHost for Host {
    fn event(&mut self, event: TurnEvent<'_>) -> io::Result<()> {
        match event {
            TurnEvent::ToolStarted(call) => self.started.push(call.id.clone()),
            TurnEvent::ToolFinished { call, ok: true } => self.finished.push(call.id.clone()),
            TurnEvent::TextDelta(text) => self.text.push_str(text),
            TurnEvent::ReasoningDelta(text) => self.reasoning.push_str(text),
            _ => {}
        }
        Ok(())
    }

    async fn invoke(&mut self, call: &ToolCall) -> io::Result<ToolOutcome> {
        if call.name == "session_yield" {
            assert_eq!(call.id, "solo");
            return Ok(ToolOutcome::Result {
                content: r#"{"status":"armed"}"#.into(),
                ok: true,
            });
        }
        if call.name == "question" {
            return Ok(ToolOutcome::Question(Question {
                id: QuestionId(0),
                text: "Continue?".into(),
                options: Vec::new(),
                multiple: false,
            }));
        }
        Ok(ToolOutcome::Result {
            content: "fixture data".into(),
            ok: true,
        })
    }
}

#[tokio::test]
async fn only_standalone_yield_stops_and_wakeup_does_not_invent_a_user() {
    let response = |calls: &[(&str, &str)]| ModelResponse {
        message: AssistantMessage {
            content: calls.is_empty().then(|| "done".into()),
            tool_calls: calls
                .iter()
                .map(|&(id, name)| ToolCall {
                    id: id.into(),
                    name: name.into(),
                    arguments: Default::default(),
                })
                .collect(),
            continuation: None,
        },
        finish_reason: if calls.is_empty() {
            FinishReason::Stop
        } else {
            FinishReason::ToolCalls
        },
        usage: None,
    };
    let provider = Provider(Mutex::new(VecDeque::from([
        response(&[
            ("first", "session_yield"),
            ("read", "read"),
            ("last", "session_yield"),
        ]),
        response(&[("solo", "session_yield")]),
    ])));
    let mut session = Session::new("fixture".into(), String::new(), Vec::new());
    let mut host = Host::default();
    session.start_turn("start".into()).unwrap();
    assert!(session.start_wakeup("early".into()).is_err());
    assert!(matches!(
        Turn::default()
            .advance(
                &mut session,
                &provider,
                &mut host,
                &CancellationToken::new()
            )
            .await
            .unwrap(),
        TurnOutcome::Finished(FinishReason::Stop)
    ));
    assert_eq!(host.finished, ["read", "solo"]);
    assert!(
        matches!(session.history().unwrap().last(), Some(Message::Tool(result)) if result.tool_call_id == "solo")
    );
    session.start_wakeup("process finished".into()).unwrap();
    session.abort_turn().unwrap();
    let provider = Provider(Mutex::new(VecDeque::from([response(&[]), response(&[])])));
    session.start_turn("other".into()).unwrap();
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    session.start_wakeup("process finished".into()).unwrap();
    assert_eq!(session.current_user_request(), Some("other"));
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    assert_eq!(
        session
            .history()
            .unwrap()
            .iter()
            .filter(|m| matches!(m, Message::User { .. }))
            .count(),
        2
    );
}

#[tokio::test]
async fn embeds_a_turn_and_resumes_the_tool_batch_after_an_answer() {
    let provider = Provider(Mutex::new(VecDeque::from([
        ModelResponse {
            message: AssistantMessage {
                content: None,
                tool_calls: [("first", "read"), ("ask", "question"), ("last", "read")]
                    .map(|(id, name)| ToolCall {
                        id: id.into(),
                        name: name.into(),
                        arguments: Default::default(),
                    })
                    .into(),
                continuation: None,
            },
            finish_reason: FinishReason::ToolCalls,
            usage: None,
        },
        ModelResponse {
            message: AssistantMessage {
                content: Some("done".into()),
                tool_calls: Vec::new(),
                continuation: None,
            },
            finish_reason: FinishReason::Stop,
            usage: None,
        },
    ])));
    let mut host = Host::default();
    let mut session = Session::new("fixture".into(), String::new(), Vec::new());
    let mut turn = Turn::default();
    let cancellation = CancellationToken::new();
    session.start_turn("start".into()).unwrap();

    let TurnOutcome::NeedsInput { call_id, question } = turn
        .advance(&mut session, &provider, &mut host, &cancellation)
        .await
        .unwrap()
    else {
        panic!("expected a question");
    };
    assert_eq!(call_id, "ask");
    assert_eq!(question.text, "Continue?");
    assert_eq!(host.started, ["first", "ask"]);
    assert_eq!(host.finished, ["first"]);

    session
        .submit_result(ToolResult {
            images: vec![],
            tool_call_id: call_id,
            content: "yes".into(),
        })
        .unwrap();
    assert!(matches!(
        turn.advance(&mut session, &provider, &mut host, &cancellation)
            .await
            .unwrap(),
        TurnOutcome::Finished(FinishReason::Stop)
    ));
    assert_eq!(host.started, ["first", "ask", "last"]);
    assert_eq!(host.finished, ["first", "last"]);
    assert!(
        matches!(session.history().unwrap().last(), Some(Message::Assistant(message)) if message.content.as_deref() == Some("done"))
    );
}

#[tokio::test]
async fn reasoning_reaches_the_host_but_never_the_history() {
    let done = ModelResponse {
        message: AssistantMessage {
            content: Some("done".into()),
            tool_calls: Vec::new(),
            continuation: None,
        },
        finish_reason: FinishReason::Stop,
        usage: None,
    };
    let provider = ReasoningProvider(Mutex::new(VecDeque::from([done])));
    let mut session = Session::new("fixture".into(), String::new(), Vec::new());
    let mut host = Host::default();
    session.start_turn("start".into()).unwrap();
    assert!(matches!(
        Turn::default()
            .advance(
                &mut session,
                &provider,
                &mut host,
                &CancellationToken::new()
            )
            .await
            .unwrap(),
        TurnOutcome::Finished(FinishReason::Stop)
    ));
    assert_eq!(host.reasoning, "private thoughts");
    assert_eq!(host.text, "visible");
    let history = session.history().unwrap();
    assert!(
        matches!(history.last(), Some(Message::Assistant(message)) if message.content.as_deref() == Some("done"))
    );
    assert!(
        !serde_json::to_string(&history).unwrap().contains("private"),
        "reasoning must stay out of the portable transcript"
    );
}
