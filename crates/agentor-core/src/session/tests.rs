use std::collections::VecDeque;
use std::sync::Mutex;

use agentor_model::{AssistantMessage, ModelResponse, ModelStream};
use futures_util::stream;

use crate::{GoalError, GoalId, GoalRevision, GoalSpec, GoalStatus};

use super::*;

mod automatic_compaction;
mod compaction;
mod continuations;
mod environment;
mod prefix;
mod read_projection;
mod reasoning_loop;

#[tokio::test]
async fn mid_turn_displacement_preserves_questions_even_when_summary_fails() {
    for success in [true, false] {
        let mut answer = tool_result("q");
        answer.content = "keep sqlite".into();
        let original = vec![
            Message::User {
                content: "mission".into(),
            },
            Message::Assistant(tool_response(&[("r", "read"), ("q", "question")]).message),
            Message::Tool(tool_result("r")),
            Message::Tool(answer),
            Message::Assistant(AssistantMessage {
                content: Some(" archived".repeat(1800)),
                tool_calls: vec![],
                continuation: None,
            }),
        ];
        let mut session = Session::new("fixture".into(), "instructions".into(), vec![])
            .with_model_limits(NonZeroU32::new(3200), NonZeroU32::new(128));
        session.restore_history(original.clone()).unwrap();
        session.set_summarizer(if success {
            |_, _, _, _, _| Box::pin(async { Some("checkpoint".into()) })
        } else {
            |_, _, _, _, _| Box::pin(async { None })
        });
        let provider = Provider::new([tool_response(&[("new", "edit")]), done_response()]);
        session.start_turn("continue".into()).unwrap();
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(
            session.last_context_report().unwrap().omitted_history_turns,
            0
        );
        session
            .submit_result(ToolResult {
                images: vec![],
                tool_call_id: "new".into(),
                content: " result".repeat(1100),
            })
            .unwrap();
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(session.compaction_snapshot().is_some(), success);
        let requests = provider.requests.lock().unwrap();
        let sent = &requests[1].messages;
        let report = session.last_context_report().unwrap();
        assert_eq!(report.automatic_summary_failed, !success);
        assert_eq!(report.unsummarized_history_turns(), usize::from(!success));
        let sent = if success {
            sent.as_slice()
        } else {
            assert!(
                matches!(&sent[0], Message::System { content } if content.contains("omitted without a summary"))
            );
            &sent[1..]
        };
        assert!(sent[0] == original[0] && sent[2] == original[3]);
        assert!(
            matches!(&sent[1], Message::Assistant(a) if a.tool_calls.len() == 1 && a.tool_calls[0].id == "q")
        );
        assert!(sent.ends_with(&session.history().unwrap()[5..8]));
        assert!(session.history().unwrap().starts_with(&original));
    }
}

#[tokio::test]
async fn long_tool_turn_keeps_original_history_and_recent_results() {
    let provider = Provider::new([
        tool_response(&[("a", "read_batch")]),
        tool_response(&[("b", "grep")]),
        done_response(),
    ]);
    let mut session = Session::new("gpt-6.2-sol".into(), "instructions".into(), vec![])
        .with_model_limits(NonZeroU32::new(4096), NonZeroU32::new(512));
    session.start_turn("Проверить реализацию".into()).unwrap();
    let lines: Vec<_> = (1..=250)
        .map(|number| serde_json::json!({"number": number, "text": "fn check() { test(); }"}))
        .collect();
    let large = serde_json::json!({
        "results": [{"path": "src/check.rs", "result": {"lines": lines}}]
    })
    .to_string();
    let recent = "result of focused recent search\n".repeat(250);
    for (id, content) in [("a", &large), ("b", &recent)] {
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
        session
            .submit_result(ToolResult {
                images: vec![],
                tool_call_id: id.into(),
                content: content.clone(),
            })
            .unwrap();
    }
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    let requests = provider.requests.lock().unwrap();
    assert!(
        matches!(&requests[1].messages[2], Message::Tool(r) if r.content.matches("fn check()").count() == 250)
    );
    assert!(
        matches!(&requests[2].messages[..], [Message::User{..},Message::Assistant(_),Message::Tool(a),Message::Assistant(_),Message::Tool(b)] if a.content.contains("output_omitted") && a.tool_call_id == "a" && b.content == recent)
    );
    assert!(matches!(&session.history().unwrap()[2], Message::Tool(r) if r.content == large));
}

#[tokio::test]
async fn unknown_window_is_learned_and_large_output_cap_shrinks_without_losing_history() {
    struct Limited(Mutex<Vec<ModelRequest>>);
    impl ModelProvider for Limited {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            let mut requests = self.0.lock().unwrap();
            requests.push(request);
            let event = if requests.len() == 1 {
                Err(ModelError::ContextWindow(NonZeroU32::new(32000).unwrap()))
            } else {
                Ok(ModelEvent::Completed(done_response()))
            };
            Box::pin(stream::iter([event]))
        }
    }
    let provider = Limited(Mutex::default());
    let mut session = Session::new("model".into(), String::new(), vec![])
        .with_model_limits(None, NonZeroU32::new(24000));
    for text in ["hello".into(), " detail".repeat(18000)] {
        session.start_turn(text).unwrap();
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
    }
    assert_eq!(session.context_window_tokens(), Some(32000));
    let requests = provider.0.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].generation.max_output_tokens, Some(24000));
    let report = session.last_context_report().unwrap();
    assert_eq!(report.omitted_history_turns, 0);
    let cap = requests[2].generation.max_output_tokens.unwrap();
    assert!((8000..24000).contains(&cap));
    assert_eq!(
        report.estimated_input_tokens.unwrap()
            + u64::from(cap)
            + report.budget.unwrap().protocol_reserve_tokens,
        32000
    );
}

/// The estimate uses one tokenizer for every model. Once a provider reports that it
/// counted more, later requests leave room for its count instead of overflowing.
#[tokio::test]
async fn provider_token_count_scales_the_budget_of_later_requests() {
    struct Counting(Mutex<Vec<ModelRequest>>);
    impl ModelProvider for Counting {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            self.0.lock().unwrap().push(request);
            let mut response = done_response();
            // Far more than any estimate of these requests: the ratio is capped at two.
            response.usage = Some(agentor_model::TokenUsage {
                input_tokens: Some(1_000_000),
                ..Default::default()
            });
            Box::pin(stream::iter([Ok(ModelEvent::Completed(response))]))
        }
    }
    let provider = Counting(Mutex::default());
    let mut session = Session::new("model".into(), String::new(), vec![])
        .with_model_limits(NonZeroU32::new(32000), NonZeroU32::new(24000));
    for _ in 0..2 {
        session.start_turn(" detail".repeat(1000)).unwrap();
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
    }
    let requests = provider.0.lock().unwrap();
    let report = session.last_context_report().unwrap();
    let budget = report.budget.unwrap();
    assert_eq!(budget.window_tokens, 16000);
    let cap = requests[1].generation.max_output_tokens.unwrap();
    assert_eq!(
        report.estimated_input_tokens.unwrap() + u64::from(cap) + budget.protocol_reserve_tokens,
        16000
    );
    // The configured window itself is unchanged.
    assert_eq!(session.context_window_tokens(), Some(32000));
}

/// A rejected request is retried with less input. When the active turn alone is
/// larger than that, the retry gives up output room rather than fail locally with
/// a budget error the provider never raised.
#[tokio::test]
async fn overflow_retry_keeps_a_required_turn_and_gives_up_output_room() {
    struct RejectOnce(Mutex<Vec<ModelRequest>>);
    impl ModelProvider for RejectOnce {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            let mut requests = self.0.lock().unwrap();
            requests.push(request);
            let event = if requests.len() == 1 {
                Err(ModelError::ContextLengthExceeded)
            } else {
                Ok(ModelEvent::Completed(done_response()))
            };
            Box::pin(stream::iter([event]))
        }
    }
    let provider = RejectOnce(Mutex::default());
    let mut session = Session::new("model".into(), String::new(), vec![])
        .with_model_limits(NonZeroU32::new(32000), NonZeroU32::new(24000));
    let turn = " detail".repeat(12000);
    session.start_turn(turn.clone()).unwrap();
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    let requests = provider.0.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(matches!(&requests[1].messages[..], [Message::User { content }] if *content == turn));
    assert!(requests[0].generation.max_output_tokens.unwrap() > 8192);
    assert_eq!(requests[1].generation.max_output_tokens, Some(8000));
}

#[tokio::test]
async fn pre_stream_overflow_retries_once_without_reexecuting_a_command() {
    struct RejectOnce(Mutex<Vec<ModelRequest>>);
    impl ModelProvider for RejectOnce {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            let mut requests = self.0.lock().unwrap();
            requests.push(request);
            let event = match requests.len() {
                1 => Ok(ModelEvent::Completed(tool_response(&[("run", "shell")]))),
                2 => Err(ModelError::ContextLengthExceeded),
                3 => Ok(ModelEvent::Completed(done_response())),
                _ => panic!("unexpected retry"),
            };
            Box::pin(stream::iter([event]))
        }
    }
    let provider = RejectOnce(Mutex::default());
    let mut session = Session::new("model".into(), String::new(), vec![])
        .with_model_limits(NonZeroU32::new(8192), None);
    session.start_turn("test".into()).unwrap();
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    session
        .submit_result(ToolResult {
            images: vec![],
            tool_call_id: "run".into(),
            content: serde_json::json!({
                "exit_code": 7,
                "success": false,
                "stdout": {"text": "x".repeat(4096), "truncated": false, "reached_eof": true},
                "stderr": {"text": "", "truncated": false, "reached_eof": true},
                "diagnostics": {"attempt_id": 1, "stdout": {"bytes": 4096}},
            })
            .to_string(),
        })
        .unwrap();
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    let requests = provider.0.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(
        matches!(&requests[2].messages[2],Message::Tool(r) if r.content.contains("\"exit_code\":7") && r.content.len()<512)
    );
}

/// A provider that accepts less output than requested names its cap; the session
/// adopts it and repeats the same input once.
#[tokio::test]
async fn rejected_output_cap_is_adopted_and_the_request_repeated() {
    struct Capped(Mutex<Vec<ModelRequest>>);
    impl ModelProvider for Capped {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            let mut requests = self.0.lock().unwrap();
            let over = request
                .generation
                .max_output_tokens
                .is_none_or(|cap| cap > 512);
            requests.push(request);
            let event = if over {
                Err(ModelError::OutputLimit(NonZeroU32::new(512).unwrap()))
            } else {
                Ok(ModelEvent::Completed(done_response()))
            };
            Box::pin(stream::iter([event]))
        }
    }
    let provider = Capped(Mutex::default());
    // Only the window is known, so the cap starts at a quarter of it.
    let mut session = Session::new("model".into(), String::new(), vec![])
        .with_model_limits(NonZeroU32::new(8192), None);
    for turn in ["first", "second"] {
        session.start_turn(turn.into()).unwrap();
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
    }
    let requests = provider.0.lock().unwrap();
    // One rejection, then the cap holds for the rest of the session.
    assert_eq!(requests.len(), 3);
    assert!(requests[0].messages == requests[1].messages);
    assert!(
        requests[1..]
            .iter()
            .all(|r| r.generation.max_output_tokens.is_some_and(|cap| cap <= 512))
    );
}

#[tokio::test]
async fn deferred_schema_order_is_independent_of_search_recency() {
    let provider = Provider::new([done_response(), done_response()]);
    let tool = |name: &str| ToolDefinition {
        name: name.into(),
        description: None,
        parameters: Default::default(),
    };
    let mut session = Session::new("model".into(), "instructions".into(), vec![]);
    session
        .replace_tool_catalog(vec![tool("z")], vec![tool("b"), tool("a")])
        .unwrap();
    for last in ["a", "b"] {
        session.start_turn("test".into()).unwrap();
        session.select_tools(vec!["a".into(), "b".into()]);
        session.select_tools(vec![last.into()]);
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
    }
    let requests = provider.requests.lock().unwrap();
    for request in requests.iter() {
        assert_eq!(
            request
                .tools
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            ["z", "a", "b"]
        );
    }
}

#[tokio::test]
async fn deferred_schemas_yield_to_the_required_context_budget() {
    let provider = Provider::new([done_response(), done_response()]);
    let mut session = Session::new("model".into(), "instructions".into(), Vec::new())
        .with_model_limits(NonZeroU32::new(1024), NonZeroU32::new(64));
    let definition = |name: &str, description: String| ToolDefinition {
        name: name.into(),
        description: Some(description),
        parameters: [("type".into(), "object".into())].into_iter().collect(),
    };
    session
        .replace_tool_catalog(
            Vec::new(),
            vec![
                definition("large", " detail".repeat(2048)),
                definition("small", "Small.".into()),
            ],
        )
        .unwrap();
    session.start_turn("first".into()).unwrap();
    session.select_tools(vec!["large".into()]);
    session.select_tools(vec!["small".into()]);
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    session.start_turn("next".into()).unwrap();
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests[0].tools.len(), 1);
    assert_eq!(requests[0].tools[0].name, "small");
    // A selected schema stays advertised in later turns.
    assert_eq!(requests[1].tools.len(), 1);
    assert_eq!(requests[1].tools[0].name, "small");
}

#[tokio::test]
async fn rejects_duplicate_tool_ids_before_exposing_any_calls() {
    let call = ToolCall {
        id: "duplicate".into(),
        name: "read".into(),
        arguments: Default::default(),
    };
    let provider = Provider::new([ModelResponse {
        message: AssistantMessage {
            content: None,
            tool_calls: vec![call.clone(), call],
            continuation: None,
        },
        finish_reason: FinishReason::ToolCalls,
        usage: None,
    }]);
    let mut session = Session::new("model".into(), "instructions".into(), Vec::new());
    session.start_turn("start".into()).unwrap();
    let result = session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await;
    assert!(matches!(result, Err(SessionError::InvalidResponse)));
    assert!(session.next_tool().is_none());
}

struct Provider {
    requests: Mutex<Vec<ModelRequest>>,
    responses: Mutex<VecDeque<Result<ModelResponse, ModelError>>>,
}

impl Provider {
    fn new(responses: impl IntoIterator<Item = ModelResponse>) -> Self {
        Self::with_outcomes(responses.into_iter().map(Ok))
    }

    fn with_outcomes(
        responses: impl IntoIterator<Item = Result<ModelResponse, ModelError>>,
    ) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(responses.into_iter().collect()),
        }
    }
}

impl ModelProvider for Provider {
    fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
        self.requests.lock().unwrap().push(request);
        let response = self.responses.lock().unwrap().pop_front().unwrap();
        Box::pin(stream::iter([
            Ok(ModelEvent::TextDelta("text".into())),
            response.map(ModelEvent::Completed),
        ]))
    }
}

#[tokio::test]
async fn abort_after_api_error_drops_the_unanswered_request_and_streamed_text() {
    let provider = Provider::with_outcomes([
        Ok(done_response()),
        Err(ModelError::Network),
        Ok(done_response()),
    ]);
    let cancel = CancellationToken::new();
    let mut session = Session::new("model".into(), "instructions".into(), Vec::new());
    session.start_turn("first".into()).unwrap();
    session
        .step(&provider, cancel.clone(), |_| Ok(()))
        .await
        .unwrap();
    let previous = session.history().unwrap().to_vec();
    assert!(matches!(session.abort_turn(), Err(SessionError::NoTurn)));
    session.start_turn("interrupted".into()).unwrap();
    let mut displayed = String::new();
    assert!(matches!(
        session
            .step(&provider, cancel.clone(), |text| {
                displayed.push_str(text);
                Ok(())
            })
            .await,
        Err(SessionError::Model(ModelError::Network))
    ));
    assert_eq!(displayed, "text");
    assert!(matches!(session.history(), Err(SessionError::TurnActive)));
    session.abort_turn().unwrap();
    assert!(session.history().unwrap() == previous);

    session.start_turn("next".into()).unwrap();
    session.step(&provider, cancel, |_| Ok(())).await.unwrap();
    let mut expected = previous;
    expected.push(Message::User {
        content: "next".into(),
    });
    assert!(provider.requests.lock().unwrap()[2].messages == expected);
}

#[tokio::test]
async fn abort_preserves_only_closed_batches_in_live_and_restored_sessions() {
    let provider = Provider::with_outcomes([
        Ok(tool_response(&[("closed", "read")])),
        Ok(tool_response(&[
            ("partial", "read"),
            ("ask", "question"),
            ("later", "read"),
        ])),
        Err(ModelError::Cancelled),
        Ok(done_response()),
    ]);
    let cancel = CancellationToken::new();
    let mut live = Session::new("model".into(), "instructions".into(), Vec::new());
    live.start_turn("first".into()).unwrap();
    live.step(&provider, cancel.clone(), |_| Ok(()))
        .await
        .unwrap();
    live.submit_result(tool_result("closed")).unwrap();
    live.step(&provider, cancel.clone(), |_| Ok(()))
        .await
        .unwrap();
    live.submit_result(tool_result("partial")).unwrap();
    let checkpoint = live.history_at_question("ask").unwrap().to_vec();
    let mut restored = Session::new("model".into(), "instructions".into(), Vec::new());
    restored
        .restore_at_question(checkpoint.clone(), "ask")
        .unwrap();

    for mut session in [live, restored] {
        session.abort_turn().unwrap();
        assert!(session.history().unwrap() == &checkpoint[..3]);
        HistoryGroup::new(session.history().unwrap(), 0).unwrap();
        assert!(session.next_tool().is_none());
        assert!(matches!(
            session.submit_result(tool_result("ask")),
            Err(SessionError::UnexpectedResult)
        ));
    }

    // After restoring again and completing the batch, a later cancellation retains it all.
    let mut session = Session::new("model".into(), "instructions".into(), Vec::new());
    session
        .restore_at_question(checkpoint.clone(), "ask")
        .unwrap();
    session.submit_result(tool_result("ask")).unwrap();
    session.submit_result(tool_result("later")).unwrap();
    assert!(matches!(
        session.step(&provider, cancel.clone(), |_| Ok(())).await,
        Err(SessionError::Model(ModelError::Cancelled))
    ));
    session.abort_turn().unwrap();
    let mut expected = checkpoint;
    expected.extend([
        Message::Tool(tool_result("ask")),
        Message::Tool(tool_result("later")),
    ]);
    assert!(session.history().unwrap() == expected);
    session.start_turn("next".into()).unwrap();
    session.step(&provider, cancel, |_| Ok(())).await.unwrap();
    expected.push(Message::User {
        content: "next".into(),
    });
    assert!(provider.requests.lock().unwrap()[3].messages == expected);
}

#[test]
fn abort_at_the_first_restored_question_removes_the_unanswered_user_message() {
    let checkpoint = vec![
        Message::User {
            content: "first".into(),
        },
        Message::Assistant(tool_response(&[("ask", "question")]).message),
    ];
    let mut session = Session::new("model".into(), "instructions".into(), Vec::new());
    session.restore_at_question(checkpoint, "ask").unwrap();
    session.abort_turn().unwrap();
    assert!(session.history().unwrap().is_empty());
    assert!(session.next_tool().is_none());
}

#[tokio::test]
async fn tool_result_links_to_the_original_call_before_the_next_request() {
    let provider = Provider::new([
        ModelResponse {
            message: AssistantMessage {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "call-1".into(),
                    name: "question".into(),
                    arguments: Default::default(),
                }],
                continuation: None,
            },
            finish_reason: FinishReason::ToolCalls,
            usage: None,
        },
        done_response(),
    ]);
    let mut session = Session::new("model".into(), "instructions".into(), Vec::new());
    session.start_turn("start".into()).unwrap();
    let mut displayed = String::new();
    let result = session
        .step(&provider, CancellationToken::new(), |text| {
            displayed.push_str(text);
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(displayed, "text");
    assert_eq!(result, SessionProgress::ToolsRequested);
    let checkpoint = session.history_at_question("call-1").unwrap().to_vec();
    let mut restored = Session::new("model".into(), "instructions".into(), Vec::new());
    assert!(matches!(
        restored.restore_at_question(checkpoint.clone(), "wrong"),
        Err(SessionError::InvalidQuestionCheckpoint)
    ));
    assert!(restored.history().unwrap().is_empty());
    restored.restore_at_question(checkpoint, "call-1").unwrap();
    let mut session = restored;
    assert!(matches!(
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await,
        Err(SessionError::PendingTools)
    ));
    assert!(matches!(
        session.submit_result(ToolResult {
            images: vec![],
            tool_call_id: "wrong".into(),
            content: "answer".into()
        }),
        Err(SessionError::UnexpectedResult)
    ));
    session
        .submit_result(ToolResult {
            images: vec![],
            tool_call_id: "call-1".into(),
            content: "answer".into(),
        })
        .unwrap();
    assert_eq!(
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap(),
        SessionProgress::Finished(FinishReason::Stop)
    );
    assert!(matches!(
        &provider.requests.lock().unwrap()[1].messages[..],
        [Message::User { .. }, Message::Assistant(_), Message::Tool(result)] if result.tool_call_id == "call-1"
    ));
}

#[tokio::test]
async fn sends_the_latest_active_goal_even_when_history_is_shortened() {
    let provider = Provider::new([done_response(), done_response(), done_response()]);
    let mut session = Session::new("model".into(), "instructions".into(), Vec::new())
        .with_model_limits(NonZeroU32::new(880), NonZeroU32::new(64));
    let first_user = "first request".to_owned();
    let initial_spec = GoalSpec {
        outcome: "Restore the conversation".into(),
        constraints: vec!["Use SQLite".into()],
    };
    assert!(
        session
            .set_goal(Goal::new(GoalId(42), initial_spec.clone()))
            .is_none()
    );
    session.start_turn(first_user.clone()).unwrap();
    assert_eq!(
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap(),
        SessionProgress::Finished(FinishReason::Stop)
    );
    assert_eq!(session.goal().unwrap().status(), GoalStatus::Active);
    let before_update = session.history().unwrap().to_vec();
    let refined_spec = GoalSpec {
        outcome: "Restore the conversation after a crash".into(),
        constraints: vec!["Do not rerun unknown commands. ".repeat(12)],
    };
    let second_user = "continue".to_owned();
    session.start_turn(second_user.clone()).unwrap();
    let goal = session.goal_mut().unwrap();
    assert_eq!(
        goal.replace_spec(GoalRevision(1), refined_spec.clone()),
        Ok(GoalRevision(2))
    );
    assert_eq!(
        goal.replace_spec(GoalRevision(1), initial_spec.clone()),
        Err(GoalError::StaleRevision {
            expected: GoalRevision(1),
            actual: GoalRevision(2)
        })
    );
    goal.record_plan_progress(
        GoalRevision(2),
        crate::CriterionProgress {
            criterion_id: 1,
            status: crate::CriterionStatus::InProgress,
            evidence: String::new(),
            check_ids: vec![],
            sources: vec![],
        },
    )
    .unwrap();
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    let history = session.history().unwrap();
    assert_eq!(history.len(), 4);
    assert!(history.starts_with(&before_update));
    assert!(matches!(&history[2], Message::User { content } if content == &second_user));

    session
        .goal_mut()
        .unwrap()
        .complete(GoalRevision(2))
        .unwrap();
    session.start_turn("another request".into()).unwrap();
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();

    let requests = provider.requests.lock().unwrap();
    for (request, revision, spec, user) in [
        (&requests[0], 1, initial_spec, first_user),
        (&requests[1], 2, refined_spec, second_user),
    ] {
        assert_eq!(request.instructions.as_deref(), Some("instructions"));
        let [
            Message::System { content },
            ..,
            Message::User {
                content: request_user,
            },
        ] = &request.messages[..]
        else {
            panic!("expected the goal and the current user message");
        };
        // Progress changes as work proceeds, so it follows the last message.
        let progress = if revision == 2 {
            "\n\n[Agentor status at this point, not part of the content above]\nCurrent goal progress: {\"plan_progress\":[[1,\"in_progress\"]]}"
        } else {
            ""
        };
        assert_eq!(request_user, &format!("{user}{progress}"));
        let details: serde_json::Value =
            serde_json::from_str(content.strip_prefix("Current user goal:\n").unwrap()).unwrap();
        assert_eq!(details["id"], 42);
        assert_eq!(details["revision"], revision);
        assert_eq!(details["outcome"], spec.outcome);
        assert_eq!(details["constraints"], serde_json::json!(spec.constraints));
        assert!(details.get("plan_progress").is_none());
    }
    assert!(
        matches!(&requests[2].messages[..], [Message::User { content }, ..] if content == "first request")
    );
}

#[tokio::test]
async fn refuses_to_send_a_request_when_the_active_goal_cannot_fit() {
    let provider = Provider::new([done_response()]);
    let mut session = Session::new("model".into(), "instructions".into(), Vec::new())
        .with_model_limits(NonZeroU32::new(512), NonZeroU32::new(64));
    session.set_goal(Goal::new(
        GoalId(42),
        GoalSpec {
            outcome: " goal".repeat(1000),
            constraints: Vec::new(),
        },
    ));
    session.start_turn("start".into()).unwrap();
    assert!(matches!(
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await,
        Err(SessionError::Context(
            agentor_context::BudgetError::RequiredContextTooLarge { .. }
        ))
    ));
    assert!(provider.requests.lock().unwrap().is_empty());
    assert!(session.last_context_report().is_none());

    session.goal_mut().unwrap().cancel(GoalRevision(1)).unwrap();
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
    assert_eq!(session.history().unwrap().len(), 2);
}

#[tokio::test]
async fn context_report_accounts_for_the_request_received_by_the_provider() {
    let old_turn = [
        Message::User {
            content: "old".into(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("old".repeat(1000)),
            tool_calls: vec![],
            continuation: None,
        }),
    ];
    let recent_turn = [
        Message::User {
            content: "recent".into(),
        },
        Message::Assistant(tool_response(&[("closed", "read")]).message),
        Message::Tool(tool_result("closed")),
    ];
    let current_text = "текущий\n\"запрос\"";
    let current = [Message::User {
        content: current_text.into(),
    }];
    let tools = vec![ToolDefinition {
        name: "read".into(),
        description: Some("Read a file".into()),
        parameters: Default::default(),
    }];

    for window in [NonZeroU32::new(1024), None] {
        let provider = Provider::with_outcomes([Err(ModelError::Network)]);
        let mut session = Session::new("model".into(), "instructions".into(), tools.clone())
            .with_model_limits(window, NonZeroU32::new(64));
        session
            .restore_history(old_turn.iter().chain(&recent_turn).cloned().collect())
            .unwrap();
        session.set_goal(Goal::new(
            GoalId(42),
            GoalSpec {
                outcome: "Restore the conversation".into(),
                constraints: Vec::new(),
            },
        ));
        session.start_turn(current_text.into()).unwrap();
        assert!(session.last_context_report().is_none());
        assert!(matches!(
            session
                .step(&provider, CancellationToken::new(), |_| Ok(()))
                .await,
            Err(SessionError::Model(ModelError::Network))
        ));

        let report = *session.last_context_report().unwrap();
        {
            let requests = provider.requests.lock().unwrap();
            let request = &requests[0];
            assert_eq!(
                report.max_output_tokens,
                request.generation.max_output_tokens
            );
            assert_eq!(report.max_output_tokens, Some(64));
            assert!(matches!(&request.messages[0], Message::System { .. }));
            assert!(request.messages.ends_with(&current));
            let mut envelope = request.clone();
            let reserved = request.messages.len()
                - current.len()
                - if window.is_some() {
                    recent_turn.len()
                } else {
                    old_turn.len() + recent_turn.len()
                };
            if window.is_some() {
                assert_eq!(report.unsummarized_history_turns(), 1);
                assert!(
                    matches!(&request.messages[1], Message::System { content } if content.contains("omitted without a summary"))
                );
            }
            envelope.messages.truncate(reserved);
            let required_json_bytes = json_bytes(&envelope) + json_bytes(&current);
            let history = &request.messages[reserved..request.messages.len() - current.len()];
            let selected_history_json_bytes = if window.is_some() {
                assert!(history == recent_turn);
                assert_eq!(report.included_history_turns, 1);
                assert_eq!(report.omitted_history_turns, 1);
                assert_eq!(
                    report.budget,
                    Some(ContextReportBudget {
                        window_tokens: 1024,
                        response_reserve_tokens: 64,
                        protocol_reserve_tokens: 60,
                        available_input_tokens: 900,
                    })
                );
                json_bytes(history)
            } else {
                let (old, recent) = history.split_at(old_turn.len());
                assert!(old == old_turn);
                assert!(recent == recent_turn);
                assert_eq!(report.included_history_turns, 2);
                assert_eq!(report.omitted_history_turns, 0);
                assert_eq!(report.budget, None);
                json_bytes(old) + json_bytes(recent)
            };
            assert_eq!(
                report.estimate,
                Some(ContextInputEstimate {
                    required_json_bytes,
                    selected_history_json_bytes,
                    optional_context_json_bytes: 0,
                })
            );
        }

        if window.is_some() {
            session
                .goal_mut()
                .unwrap()
                .replace_spec(
                    GoalRevision(1),
                    GoalSpec {
                        outcome: "too large".repeat(1000),
                        constraints: Vec::new(),
                    },
                )
                .unwrap();
            assert!(matches!(
                session
                    .step(&provider, CancellationToken::new(), |_| Ok(()))
                    .await,
                Err(SessionError::Context(_))
            ));
            assert_eq!(provider.requests.lock().unwrap().len(), 1);
            assert_eq!(session.last_context_report(), Some(&report));
        }
    }
}

fn json_bytes(value: &(impl serde::Serialize + ?Sized)) -> u64 {
    serde_json::to_vec(value).unwrap().len() as u64
}

fn done_response() -> ModelResponse {
    ModelResponse {
        message: AssistantMessage {
            content: Some("done".into()),
            tool_calls: Vec::new(),
            continuation: None,
        },
        finish_reason: FinishReason::Stop,
        usage: None,
    }
}

fn tool_response(calls: &[(&str, &str)]) -> ModelResponse {
    ModelResponse {
        message: AssistantMessage {
            content: None,
            tool_calls: calls
                .iter()
                .map(|(id, name)| ToolCall {
                    id: (*id).into(),
                    name: (*name).into(),
                    arguments: Default::default(),
                })
                .collect(),
            continuation: None,
        },
        finish_reason: FinishReason::ToolCalls,
        usage: None,
    }
}

fn tool_result(id: &str) -> ToolResult {
    ToolResult {
        images: vec![],
        tool_call_id: id.into(),
        content: "result".into(),
    }
}
