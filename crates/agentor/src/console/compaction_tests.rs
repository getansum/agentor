use std::{io::Cursor, sync::Arc};

use agentor_core::{CompactionSnapshot, Goal, GoalId, GoalSpec, Session};
use agentor_model::{
    AssistantMessage, CancellationToken, Message, ModelProvider, ModelRequest, ModelStream,
};
use agentor_runtime::session_store::TapeEntry;
use agentor_tools::Workspace;

use super::*;
use crate::{
    console::tests::run as run_console,
    tools::{self, fixture_tape, save_dialogue},
};

#[tokio::test]
async fn generated_summary_is_saved_without_creating_a_turn() {
    use agentor_model::{FinishReason, ModelEvent, ModelResponse};
    struct Summarizer;
    impl ModelProvider for Summarizer {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            assert_eq!(request.model, "fixture");
            assert!(request.tools.is_empty());
            assert!(
                matches!(request.messages.as_slice(), [Message::User { content }] if content.contains("original request"))
            );
            Box::pin(futures_util::stream::iter([Ok(ModelEvent::Completed(
                ModelResponse {
                    message: AssistantMessage {
                        content: Some("generated summary".into()),
                        tool_calls: vec![],
                        continuation: None,
                    },
                    finish_reason: FinishReason::Stop,
                    usage: None,
                },
            ))]))
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let history = vec![
        Message::User {
            content: "original request".into(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("original response".into()),
            tool_calls: vec![],
            continuation: None,
        }),
    ];
    save_dialogue(directory.path(), &history);
    let mut output = Vec::new();
    run_console(
        Session::new("fixture".into(), "instructions".into(), vec![]),
        Arc::new(Summarizer),
        &workspace,
        Cursor::new("/compact-generate 1\n/exit\n"),
        &mut output,
        Some(fixture_tape(directory.path())),
    )
    .await
    .unwrap();
    let saved = fixture_tape(directory.path()).restore().unwrap();
    assert_eq!(saved.compaction.unwrap().summary, "generated summary");
    assert!(saved.history.messages == history);
    assert!(
        !String::from_utf8(output)
            .unwrap()
            .contains("generated summary")
    );
}

#[test]
fn parses_explicit_summary_text_and_rejects_invalid_arguments() {
    let (count, summary) = parse(" \t2\t  Сводка  с пробелами\t ").unwrap();
    assert_eq!(count.get(), 2);
    assert_eq!(summary, "Сводка  с пробелами\t ");

    for argument in [
        "",
        "1",
        "1 \t ",
        "0 text",
        "-1 text",
        "+1 text",
        "1.5 text",
        "9999999999999999999999999999999999999999 text",
        "1 text\nmore",
        "1 text\0",
        "1 text\u{2028}more",
    ] {
        assert!(parse(argument).is_err(), "accepted {argument:?}");
    }
    let argument = format!("1 {}", "я".repeat((MAX_ARGUMENT_BYTES - 2) / 2));
    assert_eq!(argument.len(), MAX_ARGUMENT_BYTES);
    assert!(parse(&argument).is_ok());
    assert!(parse(&format!("{argument} ")).is_err());
}

#[test]
fn displays_status_without_echoing_summary_or_modifying_history() {
    let history = vec![
        Message::User {
            content: "request".into(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("response".into()),
            tool_calls: Vec::new(),
            continuation: None,
        }),
    ];
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    save_dialogue(directory.path(), &history);
    let saved = || fixture_tape(directory.path()).restore().unwrap();
    let session = SessionHandle::from_parts(
        Session::new("model".into(), "instructions".into(), Vec::new()),
        Arc::new(crate::console::tests::NoModel),
        workspace,
        tools::read_only_policy(),
        tools::Editing::default(),
        Some(fixture_tape(directory.path())),
        None,
    )
    .unwrap();
    let mut output = Vec::new();
    run("2 private text", &session, &mut output).unwrap();
    run("1 private text", &session, &mut output).unwrap();

    let status = String::from_utf8(output).unwrap();
    assert_eq!(status.lines().count(), 2);
    assert!(status.contains("only 1"));
    assert!(status.contains("Summary applied · 1 turns"));
    assert!(!status.contains("private text"));
    assert!(saved().history.messages == history);
    let mut output = Vec::new();
    clear("unexpected argument", &session, &mut output).unwrap();
    assert!(saved().compaction.is_some());
    clear("", &session, &mut output).unwrap();
    assert!(saved().compaction.is_none());
    clear("", &session, &mut output).unwrap();
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("Usage: /compact-clear"));
    assert!(output.contains("Summary cleared"));
    assert!(output.contains("No compaction summary is installed."));
    assert!(saved().history.messages == history);
}

#[tokio::test]
async fn compact_clear_survives_reopening_the_session_and_preserves_history_and_goal() {
    struct NoModel;

    impl ModelProvider for NoModel {
        fn stream(&self, _: ModelRequest, _: CancellationToken) -> ModelStream {
            panic!("/compact-clear must not request the model");
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let history = vec![
        Message::User {
            content: "Inspect the project".into(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("Found the main module".into()),
            tool_calls: Vec::new(),
            continuation: None,
        }),
        Message::User {
            content: "Inspect the tests".into(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("Found the console tests".into()),
            tool_calls: Vec::new(),
            continuation: None,
        }),
    ];
    let goal = Goal::new(
        GoalId(42),
        GoalSpec {
            outcome: "Document the project".into(),
            constraints: vec!["Preserve existing files".into()],
        },
    );
    let expected_goal = goal.snapshot();
    save_dialogue(directory.path(), &history);
    let summary = CompactionSnapshot {
        covered_messages: 2,
        summary: "Inspected the project".into(),
    };
    fixture_tape(directory.path())
        .commit(&[
            TapeEntry::goal(&expected_goal, None).unwrap(),
            TapeEntry::compaction(Some(&summary), None).unwrap(),
        ])
        .unwrap();

    {
        let mut output = Vec::new();
        run_console(
            Session::new("fixture".into(), "instructions".into(), Vec::new()),
            Arc::new(NoModel),
            &workspace,
            Cursor::new("/compact-clear\n/exit\n"),
            &mut output,
            Some(fixture_tape(directory.path())),
        )
        .await
        .unwrap();
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("Summary cleared")
        );
    }

    let saved = fixture_tape(directory.path()).restore().unwrap();
    assert!(saved.compaction.is_none());
    assert!(saved.history.messages == history);
    let goal = fixture_tape(directory.path()).goal().unwrap();
    assert_eq!(goal, Some(expected_goal));
}
