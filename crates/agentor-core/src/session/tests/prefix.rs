//! Providers cache a request up to the first changed byte. Consecutive requests
//! must therefore share everything before the last message.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

struct Recording {
    late: bool,
    provider: Provider,
}

impl ModelProvider for Recording {
    fn supports_late_system_messages(&self) -> bool {
        self.late
    }

    fn stream(&self, request: ModelRequest, cancel: CancellationToken) -> ModelStream {
        self.provider.stream(request, cancel)
    }
}

/// How many messages of `earlier` the next request repeats, when it also repeats
/// the instructions and the tools.
fn shared(earlier: &ModelRequest, later: &ModelRequest) -> usize {
    if earlier.instructions != later.instructions || earlier.tools != later.tools {
        return 0;
    }
    earlier
        .messages
        .iter()
        .zip(&later.messages)
        .take_while(|(a, b)| a == b)
        .count()
}

async fn step(session: &mut Session, provider: &Recording, unread: usize) {
    session.set_unread_messages(unread);
    session.set_control_notice(Some(format!("attempt {unread}")));
    session
        .step(provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
}

#[tokio::test]
async fn changing_status_leaves_everything_before_the_last_message_unchanged() {
    for late in [false, true] {
        let provider = Recording {
            late,
            provider: Provider::new([
                tool_response(&[("a", "read")]),
                tool_response(&[("b", "read")]),
                done_response(),
                done_response(),
            ]),
        };
        let mut session = Session::new("model".into(), "Base rules".into(), vec![]);
        session.set_goal(Goal::new(
            GoalId(1),
            GoalSpec {
                outcome: "Finish".into(),
                constraints: vec![],
            },
        ));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        session.set_live_notes_source(move || {
            vec![format!(
                "process running {}",
                seen.fetch_add(1, Ordering::Relaxed)
            )]
        });
        session.set_skill_context("Skills".into());
        session.start_turn("Go".into()).unwrap();
        step(&mut session, &provider, 1).await;
        session.submit_result(tool_result("a")).unwrap();
        session.steer("Also check the tests".into()).unwrap();
        step(&mut session, &provider, 2).await;
        session.submit_result(tool_result("b")).unwrap();
        step(&mut session, &provider, 3).await;

        let requests = provider.provider.requests.lock().unwrap();
        for (index, pair) in requests.windows(2).enumerate() {
            // Only the last message, which carries the status, may differ.
            assert_eq!(
                shared(&pair[0], &pair[1]),
                pair[0].messages.len() - 1,
                "late: {late}, request {index}"
            );
        }
        for (index, request) in requests.iter().enumerate() {
            assert_eq!(
                request.instructions.as_deref(),
                Some("Base rules\n\nSkills")
            );
            let last = serde_json::to_string(request.messages.last().unwrap()).unwrap();
            for text in [
                format!("Team inbox: {} unread", index + 1),
                format!("Harness control: attempt {}", index + 1),
                format!("process running {index}"),
            ] {
                assert!(last.contains(&text), "{text}: {last}");
            }
            // The note about guidance belongs to the guidance and never moves.
            let notes: Vec<_> = (0..request.messages.len())
                .filter(|&at| {
                    serde_json::to_string(&request.messages[at])
                        .unwrap()
                        .contains("The user sent the message above")
                })
                .collect();
            let guidance = request.messages.iter().position(|message| {
                matches!(message, Message::Steering { content, .. }
                    if content.starts_with("Also check the tests"))
            });
            assert_eq!(notes, Vec::from_iter(guidance));
            assert_eq!(guidance.is_some(), index > 0);
        }
        assert!(
            !serde_json::to_string(session.history().unwrap())
                .unwrap()
                .contains("process running")
        );
    }
}

/// Guidance and the progress of a goal are reported once, so later requests extend the
/// earlier ones even on a server that cannot reuse a request whose end changed.
#[tokio::test]
async fn guidance_and_goal_progress_keep_the_whole_request_as_prefix() {
    let provider = Provider::new([
        tool_response(&[("a", "read")]),
        tool_response(&[("b", "read")]),
        tool_response(&[("c", "read")]),
        done_response(),
    ]);
    let mut session = Session::new("model".into(), "Base rules".into(), vec![]);
    let mut goal = Goal::new(
        GoalId(1),
        GoalSpec {
            outcome: "Finish".into(),
            constraints: vec!["Tests pass".into()],
        },
    );
    let revision = goal.revision();
    goal.record_progress(
        revision,
        crate::CriterionProgress {
            criterion_id: 1,
            status: crate::CriterionStatus::InProgress,
            evidence: String::new(),
            check_ids: vec![],
            sources: vec![],
        },
    )
    .unwrap();
    session.set_goal(goal);
    session.start_turn("Go".into()).unwrap();
    for id in ["", "a", "b", "c"] {
        if !id.is_empty() {
            session.submit_result(tool_result(id)).unwrap();
        }
        if id == "a" {
            session.steer("Also check the tests".into()).unwrap();
        }
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
    }
    let requests = provider.requests.lock().unwrap();
    for (index, pair) in requests.windows(2).enumerate() {
        assert_eq!(
            shared(&pair[0], &pair[1]),
            pair[0].messages.len(),
            "request {index}"
        );
    }
    let last = serde_json::to_string(&requests.last().unwrap().messages).unwrap();
    assert_eq!(last.matches("Current goal progress").count(), 1);
    assert_eq!(last.matches("The user sent the message above").count(), 1);
}

#[tokio::test]
async fn retrieved_notes_and_activated_text_stay_fixed_within_a_turn() {
    let provider = Provider::new([
        tool_response(&[("a", "read")]),
        done_response(),
        done_response(),
    ]);
    let mut session = Session::new("model".into(), "Base rules".into(), vec![]);
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    session.set_turn_context_source(move |_| {
        vec![format!("memory {}", seen.fetch_add(1, Ordering::Relaxed))]
    });
    session.set_turn_instructions(Some("Activated skill".into()));
    session.start_turn("Go".into()).unwrap();
    for id in ["a", "end"] {
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
        if id == "a" {
            session.submit_result(tool_result(id)).unwrap();
        }
    }
    session.finish_turn();
    session.set_turn_instructions(None);
    session.start_turn("Next".into()).unwrap();
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();

    let requests = provider.requests.lock().unwrap();
    assert!(
        matches!(&requests[0].messages[..], [Message::Assistant(note), Message::User { content }]
        if note.content.as_deref() == Some("memory 0") && content == "Go\n\nActivated skill")
    );
    assert_eq!(shared(&requests[0], &requests[1]), 2);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    let next = serde_json::to_string(&requests[2].messages).unwrap();
    assert!(next.contains("memory 1") && !next.contains("Activated skill"));
}

#[tokio::test]
async fn a_long_turn_rewrites_its_history_rarely() {
    const STEPS: usize = 40;
    let ids: Vec<_> = (0..STEPS).map(|n| format!("call{n}")).collect();
    let provider = Provider::new(
        ids.iter()
            .map(|id| tool_response(&[(id, "read")]))
            .chain([done_response()]),
    );
    let mut session = Session::new("model".into(), "Base rules".into(), vec![])
        .with_model_limits(NonZeroU32::new(16_384), NonZeroU32::new(128));
    session.start_turn("Investigate".into()).unwrap();
    for id in &ids {
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
        let lines: Vec<_> = (0..60)
            .map(|n| serde_json::json!({"number":n,"text":format!("{id} line {n}"),"truncated":false}))
            .collect();
        session
            .submit_result(ToolResult {
                tool_call_id: id.clone(),
                content: serde_json::json!({"path":id,"lines":lines}).to_string(),
                images: vec![],
            })
            .unwrap();
    }
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    let requests = provider.requests.lock().unwrap();
    let rewritten = requests
        .windows(2)
        .filter(|pair| shared(&pair[0], &pair[1]) < pair[0].messages.len())
        .count();
    assert!(
        (1..=STEPS / 5).contains(&rewritten),
        "{rewritten} of {STEPS} requests rewrote the history"
    );
}

#[tokio::test]
async fn a_control_notice_is_sent_until_the_model_answers_once() {
    for late in [false, true] {
        let provider = Recording {
            late,
            provider: Provider::new([
                tool_response(&[("a", "read")]),
                // Rejected as a response: the notice has not been answered yet.
                tool_response(&[("same", "read"), ("same", "read")]),
                tool_response(&[("b", "read")]),
                tool_response(&[("c", "read")]),
                done_response(),
            ]),
        };
        let mut session = Session::new("model".into(), "Base rules".into(), vec![]);
        session.start_wakeup("Process 1 finished".into()).unwrap();
        for (index, result) in [None, Some("a"), None, Some("b"), Some("c")]
            .into_iter()
            .enumerate()
        {
            if let Some(id) = result {
                session.submit_result(tool_result(id)).unwrap();
            }
            if index == 1 {
                session.set_control_notice(Some("Change approach".into()));
            }
            let answer = session
                .step(&provider, CancellationToken::new(), |_| Ok(()))
                .await;
            assert_eq!(answer.is_err(), index == 1, "{answer:?}");
        }
        let requests = provider.provider.requests.lock().unwrap();
        let sent: Vec<_> = requests
            .iter()
            .map(|request| {
                let body = serde_json::to_string(&request.messages).unwrap();
                // The turn has no user message, so its reason is always present.
                assert_eq!(body.matches("Process 1 finished").count(), 1, "{body}");
                body.matches("Change approach").count()
            })
            .collect();
        assert_eq!(sent, [0, 1, 1, 0, 0], "late: {late}");
    }
}

#[tokio::test]
async fn unchanged_live_notes_and_file_changes_keep_the_whole_request_as_prefix() {
    let call = |id: &str, name: &str| {
        let mut response = tool_response(&[(id, name)]);
        response.message.tool_calls[0]
            .arguments
            .insert("path".into(), serde_json::json!("notes.txt"));
        response
    };
    for window in [None, NonZeroU32::new(16_384)] {
        let provider = Provider::new([
            call("read", "read"),
            call("edit", "edit"),
            call("again", "edit"),
            call("other", "glob"),
            done_response(),
            done_response(),
        ]);
        let mut session = Session::new("model".into(), "Base rules".into(), vec![])
            .with_model_limits(window, NonZeroU32::new(128));
        let state = Arc::new(Mutex::new("process 1 running"));
        let live = state.clone();
        session.set_live_notes_source(move || vec![live.lock().unwrap().to_string()]);
        session.start_turn("Go".into()).unwrap();
        let edited = serde_json::json!({"status":"edited","path":"notes.txt"});
        for (id, result) in [
            ("", serde_json::Value::Null),
            (
                "read",
                serde_json::json!({"path":"notes.txt","lines":[{"number":1,"text":"old","truncated":false}]}),
            ),
            ("edit", edited.clone()),
            ("again", edited),
            ("other", serde_json::json!({"paths":[]})),
        ] {
            if !id.is_empty() {
                session
                    .submit_result(ToolResult {
                        tool_call_id: id.into(),
                        content: result.to_string(),
                        images: vec![],
                    })
                    .unwrap();
            }
            if id == "other" {
                *state.lock().unwrap() = "process 1 finished";
            }
            session
                .step(&provider, CancellationToken::new(), |_| Ok(()))
                .await
                .unwrap();
        }
        // A new turn may outlive the message that carries the note.
        session.finish_turn();
        session.start_turn("Next".into()).unwrap();
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();

        session.finish_turn();
        let requests = provider.requests.lock().unwrap();
        for (index, pair) in requests.windows(2).enumerate() {
            assert_eq!(
                shared(&pair[0], &pair[1]),
                pair[0].messages.len(),
                "window: {window:?}, request {index}"
            );
        }
        let carriers = |text: &str| -> Vec<usize> {
            let messages = &requests.last().unwrap().messages;
            (0..messages.len())
                .filter(|&index| {
                    serde_json::to_string(&messages[index])
                        .unwrap()
                        .contains(text)
                })
                .collect()
        };
        assert_eq!(carriers("process 1 running"), [0]);
        assert_eq!(carriers("process 1 finished"), [8, 10]);
        // The second edit adds nothing: the model has not read the file again.
        assert_eq!(carriers("Files changed after you last read them"), [4]);
        assert!(
            !serde_json::to_string(session.history().unwrap())
                .unwrap()
                .contains("Agentor status")
        );
    }
}
