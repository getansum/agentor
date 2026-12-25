use agentor_context::CompactionError;

use super::*;

#[tokio::test]
async fn summarizes_only_the_verified_prefix_and_keeps_new_tool_pairs_and_goal() {
    let prefix = vec![
        user("old"),
        Message::Assistant(tool_response(&[("old-read", "read")]).message),
        Message::Tool(tool_result("old-read")),
        Message::Assistant(done_response().message),
    ];
    for window in [None, NonZeroU32::new(2048)] {
        let provider = Provider::new([
            tool_response(&[("recent-read", "read")]),
            done_response(),
            tool_response(&[("active-read", "read")]),
            done_response(),
        ]);
        let mut session = Session::new("model".into(), "instructions".into(), Vec::new())
            .with_model_limits(window, NonZeroU32::new(64));
        session.restore_history(prefix.clone()).unwrap();
        session.set_goal(Goal::new(GoalId(42), goal("original goal")));
        session.start_turn("recent".into()).unwrap();
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
        session.submit_result(tool_result("recent-read")).unwrap();
        assert!(matches!(
            session.prepare_compaction(2),
            Err(SessionError::Compaction(CompactionError::TooFewGroups {
                required: 2,
                available: 1,
            }))
        ));
        let candidate = session.prepare_compaction(1).unwrap();
        assert!(candidate.groups().eq([prefix.as_slice()]));
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
        let completed = session.history().unwrap().to_vec();
        session
            .goal_mut()
            .unwrap()
            .replace_spec(GoalRevision(1), goal("revised goal"))
            .unwrap();

        assert!(matches!(
            session.install_compaction(candidate, "outdated".into()),
            Err(SessionError::StaleCompactionCandidate)
        ));
        let candidate = session.prepare_compaction(1).unwrap();
        session.start_turn("active".into()).unwrap();
        session
            .install_compaction(candidate, "old work completed".into())
            .unwrap();
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
        session.submit_result(tool_result("active-read")).unwrap();
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();

        let history = session.history().unwrap();
        assert!(history.starts_with(&completed));
        assert_eq!(history.len(), completed.len() + 4);
        let requests = provider.requests.lock().unwrap();
        let request = &requests[3];
        assert!(matches!(
            &request.messages[..3],
            [Message::System { content }, Message::User { .. }, Message::Assistant(summary)]
                if content.contains("revised goal") && !content.contains("original goal")
                    && summary.content.as_deref() == Some("Summary of earlier conversation:\nold work completed")
                    && summary.tool_calls.is_empty()
        ));
        assert!(request.messages[1] == prefix[0]);
        assert!(request.messages[3..] == history[prefix.len()..history.len() - 1]);
        HistoryGroup::new(&request.messages[3..], 0).unwrap();
        let report = session.last_context_report().unwrap();
        assert_eq!(report.included_history_turns, 1);
        assert_eq!(report.omitted_history_turns, 1);
        assert_eq!(report.summarized_history_turns, 1);
        let mut envelope = request.clone();
        envelope.messages.truncate(3);
        assert_eq!(
            report.estimate,
            Some(ContextInputEstimate {
                required_json_bytes: json_bytes(&envelope)
                    + json_bytes(&history[completed.len()..history.len() - 1]),
                selected_history_json_bytes: json_bytes(&completed[prefix.len()..]),
                optional_context_json_bytes: 0,
            })
        );
    }
}

#[tokio::test]
async fn rejects_foreign_and_superseded_candidates_and_clears_summary_on_restore() {
    let history = vec![user("old"), Message::Assistant(done_response().message)];
    let mut session = Session::new("model".into(), "instructions".into(), Vec::new());
    let mut other = Session::new("model".into(), "instructions".into(), Vec::new());
    for session in [&mut session, &mut other] {
        session.restore_history(history.clone()).unwrap();
    }
    assert!(matches!(
        session.prepare_compaction(0),
        Err(SessionError::Compaction(CompactionError::EmptyPrefix))
    ));
    assert!(matches!(
        other.install_compaction(session.prepare_compaction(1).unwrap(), "foreign".into()),
        Err(SessionError::StaleCompactionCandidate)
    ));

    let superseded = session.prepare_compaction(1).unwrap();
    let chosen = session.prepare_compaction(1).unwrap();
    session
        .install_compaction(chosen, "installed".into())
        .unwrap();
    assert!(matches!(
        session.install_compaction(superseded, "superseded".into()),
        Err(SessionError::StaleCompactionCandidate)
    ));
    assert!(matches!(
        session.install_compaction(session.prepare_compaction(1).unwrap(), " \n ".into()),
        Err(SessionError::EmptyCompactionSummary)
    ));
    let before_restore = session.prepare_compaction(1).unwrap();
    assert!(matches!(
        session.restore_history(vec![Message::Tool(tool_result("unpaired"))]),
        Err(SessionError::InvalidHistory(_))
    ));
    assert!(session.history().unwrap() == history);

    let provider = Provider::with_outcomes([Err(ModelError::Network), Err(ModelError::Network)]);
    let current = user("current");
    for restore in [false, true] {
        if restore {
            session.restore_history(history.clone()).unwrap();
        }
        session.start_turn("current".into()).unwrap();
        assert!(matches!(
            session
                .step(&provider, CancellationToken::new(), |_| Ok(()))
                .await,
            Err(SessionError::Model(ModelError::Network))
        ));
        session.abort_turn().unwrap();
    }
    let requests = provider.requests.lock().unwrap();
    assert!(matches!(
        &requests[0].messages[..],
        [Message::User { .. }, Message::Assistant(summary), message]
            if summary.content.as_deref() == Some("Summary of earlier conversation:\ninstalled")
                && message == &current
    ));
    assert!(requests[1].messages == [history, vec![current]].concat());
    assert!(matches!(
        session.install_compaction(before_restore, "pre-restore".into()),
        Err(SessionError::StaleCompactionCandidate)
    ));
}

#[tokio::test]
async fn restores_original_summary_with_full_history() {
    let history = vec![
        user("old"),
        Message::Assistant(tool_response(&[("read", "read")]).message),
        Message::Tool(tool_result("read")),
        Message::Assistant(done_response().message),
        user("recent"),
        Message::Assistant(done_response().message),
    ];
    let text = "  готово\nnext line  ";
    let mut source = Session::new("model".into(), "instructions".into(), Vec::new());
    source.restore_history(history.clone()).unwrap();
    let candidate = source.prepare_compaction(1).unwrap();
    source.install_compaction(candidate, text.into()).unwrap();
    let snapshot = source.compaction_snapshot().unwrap();
    assert_eq!(snapshot.covered_messages, 4);
    assert_eq!(snapshot.summary, text);

    let mut resumed = Session::new("model".into(), "instructions".into(), Vec::new());
    resumed.restore_history(history.clone()).unwrap();
    let stale = resumed.prepare_compaction(1).unwrap();
    resumed.restore_compaction(snapshot.clone()).unwrap();
    assert_eq!(resumed.compaction_snapshot(), Some(snapshot));
    assert!(resumed.history().unwrap() == history);
    assert!(matches!(
        resumed.install_compaction(stale, "stale".into()),
        Err(SessionError::StaleCompactionCandidate)
    ));

    let provider = Provider::new([done_response()]);
    resumed.start_turn("current".into()).unwrap();
    resumed
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    let requests = provider.requests.lock().unwrap();
    assert!(matches!(
        &requests[0].messages[..],
        [Message::User { .. }, Message::Assistant(summary), recent, reply, current]
            if summary.content.as_deref() == Some("Summary of earlier conversation:\n  готово\nnext line  ")
                && summary.tool_calls.is_empty() && recent == &history[4] && reply == &history[5]
                && current == &user("current")
    ));
    assert_eq!(
        resumed
            .last_context_report()
            .unwrap()
            .summarized_history_turns,
        1
    );
}

#[tokio::test]
async fn clears_summary_without_changing_the_active_turn_or_other_session_state() {
    let original = vec![
        user("old"),
        Message::Assistant(tool_response(&[("old-read", "read")]).message),
        Message::Tool(tool_result("old-read")),
        Message::Assistant(done_response().message),
    ];
    let active_batch = tool_response(&[("first", "read"), ("ask", "question"), ("last", "read")]);
    let mut expected_history = original.clone();
    expected_history.extend([
        user("active"),
        Message::Assistant(active_batch.message.clone()),
        Message::Tool(tool_result("first")),
    ]);
    let provider = Provider::new([active_batch, done_response()]);
    let mut session = Session::new("model".into(), "instructions".into(), Vec::new())
        .with_model_limits(NonZeroU32::new(2048), NonZeroU32::new(64));
    session.restore_history(original).unwrap();
    session.set_goal(Goal::new(GoalId(42), goal("original goal")));
    let goal_before = session.goal().unwrap().snapshot();
    let candidate = session.prepare_compaction(1).unwrap();
    session
        .install_compaction(candidate, "summary".into())
        .unwrap();
    let stale = session.prepare_compaction(1).unwrap();
    session.start_turn("active".into()).unwrap();
    assert_eq!(
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap(),
        SessionProgress::ToolsRequested,
    );
    session.submit_result(tool_result("first")).unwrap();
    let report_before = *session.last_context_report().unwrap();
    assert_eq!(report_before.summarized_history_turns, 1);

    assert_eq!(session.clear_compaction(), CompactionClearOutcome::Cleared);
    assert!(session.compaction_snapshot().is_none());
    assert_eq!(session.goal().unwrap().snapshot(), goal_before);
    assert_eq!(session.last_context_report(), Some(&report_before));
    assert!(session.history_at_question("ask").unwrap() == expected_history);
    assert!(matches!(
        session.install_compaction(stale, "stale".into()),
        Err(SessionError::StaleCompactionCandidate)
    ));
    session.submit_result(tool_result("ask")).unwrap();
    session.submit_result(tool_result("last")).unwrap();
    expected_history.extend([
        Message::Tool(tool_result("ask")),
        Message::Tool(tool_result("last")),
    ]);
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();

    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let request = &requests[1];
    assert!(matches!(
        request.messages.split_first(),
        Some((Message::System { content }, history))
            if content.contains("original goal") && history == expected_history
    ));
    assert_eq!(request.generation.max_output_tokens, Some(64));
    expected_history.push(Message::Assistant(done_response().message));
    assert!(session.history().unwrap() == expected_history);
    let report = session.last_context_report().unwrap();
    assert_eq!(report.summarized_history_turns, 0);
    assert_eq!(report.included_history_turns, 1);
}

#[test]
fn clearing_without_a_summary_keeps_candidates_current() {
    let mut session = Session::new("model".into(), "instructions".into(), Vec::new());
    session.restore_history(vec![user("old")]).unwrap();
    let candidate = session.prepare_compaction(1).unwrap();

    assert_eq!(
        session.clear_compaction(),
        CompactionClearOutcome::NoSummary
    );
    assert!(session.compaction_snapshot().is_none());
    session
        .install_compaction(candidate, "still current".into())
        .unwrap();
}

#[test]
fn invalid_compaction_snapshot_preserves_summary_and_candidates() {
    let mut session = Session::new("model".into(), "instructions".into(), Vec::new());
    session.restore_history(vec![user("old")]).unwrap();
    let installed = CompactionSnapshot {
        covered_messages: 1,
        summary: "installed".into(),
    };
    session.restore_compaction(installed.clone()).unwrap();
    let candidate = session.prepare_compaction(1).unwrap();

    assert!(matches!(
        session.restore_compaction(CompactionSnapshot {
            covered_messages: 1,
            summary: " \n\t".into(),
        }),
        Err(SessionError::EmptyCompactionSummary)
    ));
    assert!(matches!(
        session.restore_compaction(CompactionSnapshot {
            covered_messages: 0,
            summary: "zero".into(),
        }),
        Err(SessionError::Compaction(CompactionError::EmptyPrefix))
    ));
    assert!(matches!(
        session.restore_compaction(CompactionSnapshot {
            covered_messages: usize::MAX,
            summary: "oversized".into(),
        }),
        Err(SessionError::Compaction(CompactionError::BeyondHistory {
            messages: usize::MAX,
            available: 1,
        }))
    ));
    assert_eq!(session.compaction_snapshot(), Some(installed));
    session
        .install_compaction(candidate, "replacement".into())
        .unwrap();
}

#[tokio::test]
async fn question_restore_excludes_the_active_turn_and_invalidates_the_previous_revision() {
    let completed = vec![user("old"), Message::Assistant(done_response().message)];
    let mut session = Session::new("model".into(), "instructions".into(), Vec::new());
    session.restore_history(completed.clone()).unwrap();
    let chosen = session.prepare_compaction(1).unwrap();
    session
        .install_compaction(chosen, "installed".into())
        .unwrap();
    let snapshot = session.compaction_snapshot().unwrap();
    let stale = session.prepare_compaction(1).unwrap();
    let mut checkpoint = completed.clone();
    checkpoint.extend([
        user("active"),
        Message::Assistant(tool_response(&[("first", "read"), ("ask", "question")]).message),
        Message::Tool(tool_result("first")),
    ]);
    session
        .restore_at_question(checkpoint.clone(), "ask")
        .unwrap();
    assert!(session.compaction_snapshot().is_none());
    assert!(matches!(
        session.install_compaction(stale, "stale".into()),
        Err(SessionError::StaleCompactionCandidate)
    ));
    assert!(
        session
            .prepare_compaction(1)
            .unwrap()
            .groups()
            .eq([completed.as_slice()])
    );
    assert!(matches!(
        session.restore_compaction(CompactionSnapshot {
            covered_messages: 3,
            summary: "would cover the active turn".into(),
        }),
        Err(SessionError::Compaction(CompactionError::BeyondHistory {
            messages: 3,
            available: 2,
        }))
    ));
    session.restore_compaction(snapshot).unwrap();
    assert!(session.history_at_question("ask").unwrap() == checkpoint);
    session.submit_result(tool_result("ask")).unwrap();
    checkpoint.push(Message::Tool(tool_result("ask")));
    let provider = Provider::new([done_response()]);
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    let requests = provider.requests.lock().unwrap();
    assert!(matches!(
        requests[0].messages[1..].split_first(),
        Some((Message::Assistant(summary), tail))
            if summary.content.as_deref() == Some("Summary of earlier conversation:\ninstalled")
                && tail == &checkpoint[completed.len()..]
    ));
}

#[tokio::test]
async fn an_oversized_saved_summary_restores_and_can_be_replaced_before_retrying() {
    let original = vec![
        user("old"),
        user("tail"),
        Message::Assistant(AssistantMessage {
            content: Some("large tail".repeat(1000)),
            tool_calls: vec![],
            continuation: None,
        }),
        user("recent"),
    ];
    let mut session = Session::new("model".into(), "instructions".into(), Vec::new())
        .with_model_limits(NonZeroU32::new(1024), NonZeroU32::new(64));
    session.restore_history(original.clone()).unwrap();
    session
        .restore_compaction(CompactionSnapshot {
            covered_messages: 1,
            summary: "large summary".repeat(1000),
        })
        .unwrap();
    let provider = Provider::new([done_response()]);
    session.start_turn("current".into()).unwrap();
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

    let candidate = session.prepare_compaction(1).unwrap();
    session
        .install_compaction(candidate, "short summary".into())
        .unwrap();
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    assert!(session.history().unwrap().starts_with(&original));
    assert!(matches!(
        &provider.requests.lock().unwrap()[0].messages[..],
        [Message::System { content }, Message::User { .. }, Message::Assistant(summary), Message::User { .. }, recent, current]
            if content.contains("omitted without a summary") && summary.content.as_deref() == Some("Summary of earlier conversation:\nshort summary")
                && recent == &user("recent") && current == &user("current")
    ));
    let report = session.last_context_report().unwrap();
    assert_eq!(report.included_history_turns, 1);
    assert_eq!(report.omitted_history_turns, 2);
    assert_eq!(report.summarized_history_turns, 1);
}

#[tokio::test]
async fn installation_checks_required_context_without_promising_room_for_the_next_turn() {
    let mut session = Session::new("model".into(), " instruction".repeat(130), Vec::new())
        .with_model_limits(NonZeroU32::new(1024), NonZeroU32::new(64));
    let history = vec![user("old"), user(&"recent".repeat(1000))];
    session.restore_history(history.clone()).unwrap();
    session.set_goal(Goal::new(GoalId(42), goal(&" goal".repeat(130))));
    session
        .install_compaction(session.prepare_compaction(1).unwrap(), "short".into())
        .unwrap();
    let installed = session.compaction_snapshot();
    let retry = session.prepare_compaction(1).unwrap();
    let summary = " summary".repeat(260);
    let current = " detail".repeat(300);
    session.start_turn(current.clone()).unwrap();

    let Err(SessionError::CompactionSummaryTooLarge {
        required_tokens,
        available_input_tokens: 900,
    }) = session.install_compaction(session.prepare_compaction(1).unwrap(), summary.clone())
    else {
        panic!("the summary, instructions, goal and active turn must exceed the budget together");
    };
    assert_eq!(session.compaction_snapshot(), installed);
    session.abort_turn().unwrap();
    assert!(session.history().unwrap() == history);

    // The same summary fits between turns, and the rejected installation did not stale `retry`.
    session.install_compaction(retry, summary).unwrap();
    session.start_turn(current).unwrap();
    let provider = Provider::new([]);
    assert!(matches!(
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await,
        Err(SessionError::Context(
            agentor_context::BudgetError::RequiredContextTooLarge {
                required,
                available: 900,
            }
        )) if required == required_tokens
    ));
    assert!(provider.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn resumed_summary_bounds_covered_history_without_losing_recent_corrections() {
    let old = vec![user(&"obsolete transcript ".repeat(500)); 8];
    let recent = [
        user("  Исправление: оставь \"report.txt\".\n"),
        Message::Assistant(tool_response(&[("read-before", "read"), ("ask", "question")]).message),
        Message::Tool(tool_result("read-before")),
        Message::Tool(ToolResult {
            images: vec![],
            tool_call_id: "ask".into(),
            content: "Да.\n  Не запускай снова. ".into(),
        }),
        Message::Assistant(done_response().message),
        user("  Сохрани результат, не меняй файлы.\n"),
    ];
    let history = [old.clone(), recent.to_vec()].concat();
    let new_session = || {
        Session::new("model".into(), "instructions".into(), Vec::new())
            .with_model_limits(NonZeroU32::new(2048), NonZeroU32::new(64))
    };
    let mut original = new_session();
    original.restore_history(history.clone()).unwrap();
    let candidate = original.prepare_compaction(10).unwrap();
    original
        .install_compaction(
            candidate,
            "Older work already finished; verify before any repeat.".into(),
        )
        .unwrap();
    let snapshot = original.compaction_snapshot().unwrap();

    let mut resumed = new_session();
    resumed.restore_history(history.clone()).unwrap();
    resumed.restore_compaction(snapshot).unwrap();
    resumed.set_goal(Goal::new(GoalId(42), goal("authoritative revised goal")));
    resumed
        .start_turn("Continue with the report.".into())
        .unwrap();
    let provider = Provider::new([done_response()]);
    resumed
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();

    assert!(resumed.history().unwrap().starts_with(&history));
    let requests = provider.requests.lock().unwrap();
    let [request] = requests.as_slice() else {
        panic!("expected one conversation request")
    };
    let [
        Message::System { content },
        first,
        Message::Assistant(question),
        answer,
        second,
        Message::Assistant(summary),
        current,
    ] = request.messages.as_slice()
    else {
        panic!("expected the goal, verbatim human overlap, summary, and current turn")
    };
    assert!(content.contains("authoritative revised goal"));
    assert!(first == &recent[0] && answer == &recent[3] && second == &recent[5]);
    assert_eq!(question.tool_calls.len(), 1);
    assert_eq!(question.tool_calls[0].id, "ask");
    assert!(question.content.is_none());
    assert!(
        summary
            .content
            .as_deref()
            .unwrap()
            .contains("verify before any repeat")
    );
    assert!(current == &user("Continue with the report."));
    let report = resumed.last_context_report().unwrap();
    assert_eq!(report.summarized_history_turns, 10);
    assert!(
        report.estimated_input_tokens.unwrap() <= report.budget.unwrap().available_input_tokens
    );
}

fn user(content: &str) -> Message {
    Message::User {
        content: content.into(),
    }
}

fn goal(outcome: &str) -> GoalSpec {
    GoalSpec {
        outcome: outcome.into(),
        constraints: Vec::new(),
    }
}
