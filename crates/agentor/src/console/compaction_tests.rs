use std::{io::Cursor, sync::Arc};

use agentor_core::{CompactionSnapshot, Goal, GoalId, GoalSpec, Session};
use agentor_model::{
    AssistantMessage, CancellationToken, Message, ModelProvider, ModelRequest, ModelStream,
};
use agentor_tools::Workspace;
use agentor_workspace::WorkspaceRoot;

use super::*;
use crate::{console::tests::run as run_console, journal::Journal, tools};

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
                    },
                    finish_reason: FinishReason::Stop,
                    usage: None,
                },
            ))]))
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let workspace = Workspace::new(&root).unwrap();
    let open_journal = || {
        Journal::open(
            directory.path().join("sessions.db"),
            "fixture",
            root.clone(),
        )
        .unwrap()
    };
    let new_session = || Session::new("fixture".into(), "instructions".into(), vec![]);
    let mut session = new_session();
    let history = vec![
        Message::User {
            content: "original request".into(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("original response".into()),
            tool_calls: vec![],
        }),
    ];
    session.restore_history(history.clone()).unwrap();
    let mut output = Vec::new();
    run_console(
        session,
        Arc::new(Summarizer),
        &workspace,
        Cursor::new("/compact-generate 1\n/exit\n"),
        &mut output,
        Some(open_journal()),
    )
    .await
    .unwrap();
    let mut restored = new_session();
    assert!(open_journal().restore(&mut restored).unwrap().is_none());
    assert_eq!(
        restored.compaction_snapshot().unwrap().summary,
        "generated summary"
    );
    assert!(restored.history().unwrap() == history);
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
    let mut session = Session::new("model".into(), "instructions".into(), Vec::new());
    let history = vec![
        Message::User {
            content: "request".into(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("response".into()),
            tool_calls: Vec::new(),
        }),
    ];
    session.restore_history(history.clone()).unwrap();

    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let workspace = Workspace::new(&root).unwrap();
    let database = directory.path().join("sessions.sqlite3");
    let open_journal = || Journal::open(database.clone(), "fixture", root.clone()).unwrap();
    let session = SessionHandle::from_parts(
        session,
        Arc::new(crate::console::tests::NoModel),
        workspace,
        tools::read_only_policy(),
        tools::Editing::default(),
        Some(open_journal()),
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
    let mut restored = Session::new("model".into(), "instructions".into(), Vec::new());
    let journal = open_journal();
    assert!(journal.restore(&mut restored).unwrap().is_none());
    assert!(restored.history().unwrap() == history);
    let mut output = Vec::new();
    clear("unexpected argument", &session, &mut output).unwrap();
    assert!(journal.restore(&mut restored).unwrap().is_none());
    assert!(restored.compaction_snapshot().is_some());
    clear("", &session, &mut output).unwrap();
    assert!(journal.restore(&mut restored).unwrap().is_none());
    assert!(restored.compaction_snapshot().is_none());
    clear("", &session, &mut output).unwrap();
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("Usage: /compact-clear"));
    assert!(output.contains("Summary cleared"));
    assert!(output.contains("No compaction summary is installed."));
    assert!(restored.history().unwrap() == history);
}

#[tokio::test]
async fn compact_clear_survives_reopening_the_journal_and_preserves_history_and_goal() {
    struct NoModel;

    impl ModelProvider for NoModel {
        fn stream(&self, _: ModelRequest, _: CancellationToken) -> ModelStream {
            panic!("/compact-clear must not request the model");
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let workspace = Workspace::new(&root).unwrap();
    let database = directory.path().join("sessions.sqlite3");
    let new_session = || Session::new("fixture".into(), "instructions".into(), Vec::new());
    let history = vec![
        Message::User {
            content: "Inspect the project".into(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("Found the main module".into()),
            tool_calls: Vec::new(),
        }),
        Message::User {
            content: "Inspect the tests".into(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("Found the console tests".into()),
            tool_calls: Vec::new(),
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
    {
        let mut session = new_session();
        session.restore_history(history.clone()).unwrap();
        session.set_goal(goal);
        session
            .restore_compaction(CompactionSnapshot {
                covered_turns: 1,
                summary: "Inspected the project".into(),
            })
            .unwrap();
        let mut journal = Journal::open(database.clone(), "fixture", root.clone()).unwrap();
        journal.save(&session).unwrap();
    }

    {
        let journal = Journal::open(database.clone(), "fixture", root.clone()).unwrap();
        let mut output = Vec::new();
        run_console(
            new_session(),
            Arc::new(NoModel),
            &workspace,
            Cursor::new("/compact-clear\n/exit\n"),
            &mut output,
            Some(journal),
        )
        .await
        .unwrap();
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("Summary cleared")
        );
    }

    let journal = Journal::open(database, "fixture", root).unwrap();
    let mut restored = new_session();
    assert!(journal.restore(&mut restored).unwrap().is_none());
    assert!(restored.compaction_snapshot().is_none());
    assert!(restored.history().unwrap() == history);
    assert_eq!(restored.goal().unwrap().snapshot(), expected_goal);
}
