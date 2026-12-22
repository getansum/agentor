use std::{error::Error, sync::Arc};

use agentor_core::{CompactionSnapshot, Goal, GoalId, GoalRevision, GoalSpec, GoalStatus, Session};
use agentor_model::Message;
use agentor_protocol::{Question, QuestionAnswer, QuestionId, QuestionOption};
use agentor_storage::SessionId;
use agentor_workspace::WorkspaceRoot;
use serde_json::{Value, json};

use super::*;

fn fixture() -> (tempfile::TempDir, Journal, Session) {
    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let journal = Journal::open(directory.path().join("sessions.sqlite3"), "test", root).unwrap();
    let session = Session::new("fixture".into(), String::new(), Vec::new());
    (directory, journal, session)
}

#[test]
fn live_queue_reuses_snapshot_connection_without_sharing_session_rows() -> Result<(), Box<dyn Error>>
{
    use crate::pending_input::{InputKind, PendingInput};

    let (_directory, journal, session) = fixture();
    let queue = PendingInput::default();
    let other_id = SessionId::new("other")?;
    {
        let mut store = journal.store.lock()?;
        store.register_session("workspace", Some(&journal.id))?;
        store.register_session("workspace", Some(&other_id))?;
    }

    queue.restore_with_store(journal.pending_input_store(), journal.id.clone())?;
    assert_eq!(Arc::strong_count(&journal.store.0), 2);
    // An independent reader must observe both committed writes, but the other
    // conversation has neither a queue entry nor a snapshot.
    queue.push(InputKind::Next, "follow up".into())?;
    assert!(journal.save_run_if_unchanged(&session, None, None)?);
    let reader = SessionStore::open(&journal.path)?;
    assert!(reader.pending_input(&journal.id)?.is_some());
    assert!(reader.load(&journal.id)?.is_some());
    assert!(reader.pending_input(&other_id)?.is_none());
    assert!(reader.load(&other_id)?.is_none());

    drop(queue);
    assert_eq!(Arc::strong_count(&journal.store.0), 1);
    Ok(())
}

fn revised_goal() -> Goal {
    let mut goal = Goal::new(
        GoalId(42),
        GoalSpec {
            outcome: "Restore the conversation".into(),
            constraints: vec![],
        },
    );
    goal.replace_spec(
        goal.revision(),
        GoalSpec {
            outcome: "Restore the conversation after a crash".into(),
            constraints: vec!["Do not replay commands".into()],
        },
    )
    .unwrap();
    goal
}

fn question_history() -> Value {
    json!([
        {"role":"user", "content":"Inspect"},
        {"role":"assistant", "content":null, "tool_calls":[{"id":"q", "name":"question", "arguments":{}}]}
    ])
}

#[test]
fn fork_rejects_a_checkpoint_even_if_its_answer_is_recorded() {
    let payload = |question| SessionPayload {
        version: VERSION,
        bytes: serde_json::to_vec(&json!({
            "root": ".", "messages": question_history(), "question": question,
        }))
        .unwrap(),
    };
    assert!(matches!(
        validate_fork(&payload(json!({"answer": {"status": "skipped"}}))),
        Err(StorageError::ForkPendingQuestion)
    ));
    assert!(validate_fork(&payload(Value::Null)).is_ok());
}

#[test]
fn list_requires_an_existing_session_database() {
    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let path = directory.path().join("sessions.sqlite3");
    assert!(matches!(
        Journal::list(&path, &root),
        Err(SessionReadError::Storage(StorageError::Sqlite(_)))
    ));
    assert_eq!(directory.path().read_dir().unwrap().count(), 0);

    std::fs::File::create(&path).unwrap();
    assert!(matches!(
        Journal::list(&path, &root),
        Err(SessionReadError::Storage(StorageError::NotSessionDatabase))
    ));
    assert_eq!(path.metadata().unwrap().len(), 0);

    drop(SessionStore::open(&path).unwrap());
    assert!(Journal::list(&path, &root).unwrap().is_empty());
}

#[test]
fn list_returns_sorted_ids_for_the_exact_workspace() {
    let (directory, mut journal, _) = fixture();
    let path = directory.path().join("sessions.sqlite3");
    let nested_path = directory.path().join("nested");
    std::fs::create_dir(&nested_path).unwrap();
    let nested = WorkspaceRoot::new(&nested_path).unwrap();
    for (id, root) in [
        ("я", &journal.root),
        ("a", &journal.root),
        ("A", &journal.root),
        (" sesión", &journal.root),
        ("nested", &nested),
    ] {
        let mut snapshot = json!({"root": root.as_path(), "messages": []});
        if id == "a" {
            snapshot["messages"] = question_history();
            snapshot["question"] = json!({
                "tool_call_id": "q",
                "question": {"id": 1, "text": "private question", "options": [], "multiple": false},
                "answer": {"status": "answered", "text": "private answer"},
            });
        }
        let payload = SessionPayload {
            version: VERSION,
            bytes: serde_json::to_vec(&snapshot).unwrap(),
        };
        journal
            .store
            .save(&SessionId::new(id).unwrap(), &payload)
            .unwrap();
    }

    let before = std::fs::read(&path).unwrap();
    let ids = Journal::list(&path, &journal.root).unwrap();
    assert_eq!(
        ids.iter().map(SessionId::as_str).collect::<Vec<_>>(),
        [" sesión", "A", "a", "я"]
    );
    assert_eq!(
        Journal::list(&path, &nested).unwrap(),
        [SessionId::new("nested").unwrap()]
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn list_rejects_invalid_snapshots_without_returning_partial_ids_or_snapshot_contents() {
    let (directory, mut journal, session) = fixture();
    journal.save(&session).unwrap();
    let path = directory.path().join("sessions.sqlite3");
    let bytes = serde_json::to_vec(&json!({
        "root": journal.root.as_path(),
        "messages": question_history(),
        "question": {
            "tool_call_id": "wrong",
            "question": {"id": 1, "text": "private question", "options": [], "multiple": false},
            "answer": null,
        },
    }))
    .unwrap();
    journal
        .store
        .save(
            &SessionId::new("z").unwrap(),
            &SessionPayload {
                version: VERSION,
                bytes,
            },
        )
        .unwrap();
    let error = Journal::list(&path, &journal.root).unwrap_err();
    assert!(matches!(error, SessionReadError::InvalidSnapshot));
    assert_eq!(error.to_string(), "invalid session snapshot");
}

#[test]
fn status_does_not_create_a_database_or_session() {
    let directory = tempfile::tempdir().unwrap();
    let root = WorkspaceRoot::new(directory.path()).unwrap();
    let path = directory.path().join("sessions.sqlite3");
    let id = SessionId::new("unknown").unwrap();
    assert!(matches!(
        Journal::status(&path, &id, &root),
        Err(SessionReadError::Storage(_))
    ));
    assert_eq!(directory.path().read_dir().unwrap().count(), 0);

    std::fs::File::create(&path).unwrap();
    assert!(matches!(
        Journal::status(&path, &id, &root),
        Err(SessionReadError::Storage(StorageError::NotSessionDatabase))
    ));
    assert_eq!(path.metadata().unwrap().len(), 0);

    let store = SessionStore::open(&path).unwrap();
    let status = Journal::status(&path, &id, &root).unwrap();
    assert_eq!(status, SessionStatus::Unknown);
    assert_eq!(
        serde_json::to_value(status).unwrap(),
        json!({"status":"unknown"})
    );
    assert_eq!(store.load(&id).unwrap(), None);
}

#[test]
fn status_reports_completed_without_modifying_the_snapshot() {
    let (directory, mut journal, _) = fixture();
    let path = directory.path().join("sessions.sqlite3");
    let bytes = serde_json::to_vec_pretty(&json!({
        "root": journal.root.as_path(),
        "messages": [
            {"role":"user", "content":"private prompt"},
            {"role":"assistant", "content":"private response", "tool_calls":[]}
        ]
    }))
    .unwrap();
    let payload = SessionPayload {
        version: VERSION,
        bytes,
    };
    journal.store.save(&journal.id, &payload).unwrap();
    let status = Journal::status(&path, &journal.id, &journal.root).unwrap();
    assert_eq!(status, SessionStatus::Completed);
    assert_eq!(
        serde_json::to_value(status).unwrap(),
        json!({"status":"completed"})
    );
    assert_eq!(journal.store.load(&journal.id).unwrap(), Some(payload));
}

#[test]
fn status_reports_only_the_question_id_for_pending_and_resumable_checkpoints() {
    let (directory, mut journal, mut session) = fixture();
    let path = directory.path().join("sessions.sqlite3");
    session
        .restore_at_question(serde_json::from_value(question_history()).unwrap(), "q")
        .unwrap();
    let question_id = QuestionId(42);
    let mut checkpoint = QuestionCheckpoint {
        tool_call_id: "q".into(),
        question: Question {
            id: question_id,
            text: "private question".into(),
            options: vec![QuestionOption {
                id: "private option id".into(),
                label: "private option label".into(),
            }],
            multiple: false,
        },
        assignment_attached: None,
        skill_activation: None,
        answer: None,
    };
    for (answer, expected, label) in [
        (
            None,
            SessionStatus::QuestionPending { question_id },
            "question_pending",
        ),
        (
            Some(QuestionAnswer::Text("private answer".into())),
            SessionStatus::AnswerRecorded { question_id },
            "answer_recorded",
        ),
        (
            Some(QuestionAnswer::Selected(vec!["private option id".into()])),
            SessionStatus::AnswerRecorded { question_id },
            "answer_recorded",
        ),
        (
            Some(QuestionAnswer::Skipped),
            SessionStatus::AnswerRecorded { question_id },
            "answer_recorded",
        ),
    ] {
        checkpoint.answer = answer.map(SavedAnswer::from);
        journal.save_question(&session, &checkpoint).unwrap();
        let payload = journal.store.load(&journal.id).unwrap().unwrap();
        let status = Journal::status(&path, &journal.id, &journal.root).unwrap();
        assert_eq!(status, expected);
        assert_eq!(
            serde_json::to_value(status).unwrap(),
            json!({"status": label, "question_id": 42})
        );
        assert_eq!(journal.store.load(&journal.id).unwrap(), Some(payload));
    }
}

#[test]
fn run_saves_do_not_overwrite_a_competing_insert_or_replacement() {
    let (directory, first, mut first_session) = fixture();
    let second = Journal::open(
        directory.path().join("sessions.sqlite3"),
        first.id.as_str(),
        first.root.clone(),
    )
    .unwrap();
    let mut second_session = Session::new("fixture".into(), String::new(), Vec::new());

    let (checkpoint, first_expected) = first.restore_for_run(&mut first_session).unwrap();
    assert!(checkpoint.is_none());
    assert!(first_expected.is_none());
    let (_, second_expected) = second.restore_for_run(&mut second_session).unwrap();
    assert!(second_expected.is_none());
    second_session.set_goal(revised_goal());
    assert!(
        second
            .save_run_if_unchanged(&second_session, None, second_expected.as_ref())
            .unwrap()
    );
    let inserted = second.store.load(&second.id).unwrap().unwrap();
    assert!(
        !first
            .save_run_if_unchanged(&first_session, None, first_expected.as_ref())
            .unwrap()
    );
    assert_eq!(
        first.store.load(&first.id).unwrap().as_ref(),
        Some(&inserted)
    );

    let (_, first_expected) = first.restore_for_run(&mut first_session).unwrap();
    let (_, second_expected) = second.restore_for_run(&mut second_session).unwrap();
    assert_eq!(first_expected.as_ref(), Some(&inserted));
    assert_eq!(second_expected.as_ref(), Some(&inserted));
    let mut goal = revised_goal();
    goal.complete(goal.revision()).unwrap();
    second_session.set_goal(goal);
    assert!(
        second
            .save_run_if_unchanged(&second_session, None, second_expected.as_ref())
            .unwrap()
    );
    let replaced = second.store.load(&second.id).unwrap().unwrap();
    assert_ne!(replaced, inserted);
    assert!(
        !first
            .save_run_if_unchanged(&first_session, None, first_expected.as_ref())
            .unwrap()
    );
    assert_eq!(first.store.load(&first.id).unwrap(), Some(replaced));
}

#[test]
fn reads_only_the_unanswered_question_in_the_bound_workspace() {
    let (directory, mut journal, mut session) = fixture();
    let path = directory.path().join("sessions.sqlite3");
    let question = Question {
        id: QuestionId(1),
        text: "Which option?".into(),
        options: vec![],
        multiple: false,
    };
    let mut checkpoint = QuestionCheckpoint {
        tool_call_id: "q".into(),
        question: question.clone(),
        assignment_attached: None,
        skill_activation: None,
        answer: None,
    };
    journal.save(&session).unwrap();
    assert!(
        Journal::open_question(&path, &journal.id, &journal.root)
            .unwrap()
            .is_none()
    );
    session
        .restore_at_question(serde_json::from_value(question_history()).unwrap(), "q")
        .unwrap();
    journal.save_question(&session, &checkpoint).unwrap();
    let before = journal.store.load(&journal.id).unwrap();
    assert_eq!(
        Journal::open_question(&path, &journal.id, &journal.root).unwrap(),
        Some(question)
    );
    let other_workspace = tempfile::tempdir().unwrap();
    let other_root = WorkspaceRoot::new(other_workspace.path()).unwrap();
    assert!(matches!(
        Journal::open_question(&path, &journal.id, &other_root),
        Err(SessionReadError::WorkspaceMismatch)
    ));
    let error = Journal::status(&path, &journal.id, &other_root).unwrap_err();
    assert!(matches!(error, SessionReadError::WorkspaceMismatch));
    assert_eq!(
        error.to_string(),
        "session belongs to a different workspace"
    );
    assert_eq!(journal.store.load(&journal.id).unwrap(), before);

    checkpoint.answer = Some(SavedAnswer::from(QuestionAnswer::Text("Keep it".into())));
    journal.save_question(&session, &checkpoint).unwrap();
    assert!(
        Journal::open_question(&path, &journal.id, &journal.root)
            .unwrap()
            .is_none()
    );
}

#[test]
fn rejects_corrupt_question_snapshots_without_exposing_their_contents() {
    let (directory, mut journal, _) = fixture();
    for (tool_call_id, answer) in [
        ("wrong", Value::Null),
        ("q", json!({"status":"answered","selected":["private"]})),
    ] {
        let snapshot = json!({
            "root": journal.root.as_path(),
            "messages": question_history(),
            "question": {
                "tool_call_id": tool_call_id,
                "question": {"id":1,"text":"Which option?","options":[],"multiple":false},
                "answer": answer,
            },
        });
        journal
            .store
            .save(
                &journal.id,
                &SessionPayload {
                    version: VERSION,
                    bytes: serde_json::to_vec(&snapshot).unwrap(),
                },
            )
            .unwrap();
        assert!(matches!(
            Journal::open_question(
                &directory.path().join("sessions.sqlite3"),
                &journal.id,
                &journal.root,
            ),
            Err(SessionReadError::InvalidSnapshot)
        ));
        assert!(matches!(
            Journal::answer_question(
                &directory.path().join("sessions.sqlite3"),
                &journal.id,
                &journal.root,
                QuestionId(1),
                "new answer",
            ),
            Err(AnswerQuestionError::InvalidSnapshot)
        ));
        let error = Journal::status(
            &directory.path().join("sessions.sqlite3"),
            &journal.id,
            &journal.root,
        )
        .unwrap_err();
        assert!(matches!(error, SessionReadError::InvalidSnapshot));
        assert_eq!(error.to_string(), "invalid session snapshot");
    }
}

#[test]
fn records_only_the_answer_in_an_existing_checkpoint() {
    let (directory, mut journal, mut session) = fixture();
    let path = directory.path().join("sessions.sqlite3");
    let mut snapshot = json!({
        "root": journal.root.as_path(),
        "messages": question_history(),
        "question": {
            "tool_call_id": "q",
            "question": {
                "id": 1, "text": "Which option?", "multiple": true,
                "options": [{"id":"private", "label":"First"}, {"id":"second", "label":"Second"}],
            },
            "answer": null,
        },
    });
    let original = SessionPayload {
        version: VERSION,
        bytes: serde_json::to_vec(&snapshot).unwrap(),
    };
    journal.store.save(&journal.id, &original).unwrap();
    let other_workspace = tempfile::tempdir().unwrap();
    let other_root = WorkspaceRoot::new(other_workspace.path()).unwrap();
    assert!(matches!(
        Journal::answer_question(&path, &journal.id, &other_root, QuestionId(1), "1"),
        Err(AnswerQuestionError::WorkspaceMismatch)
    ));
    assert!(matches!(
        Journal::answer_question(&path, &journal.id, &journal.root, QuestionId(2), "1"),
        Err(AnswerQuestionError::QuestionMismatch)
    ));
    let error = Journal::answer_question(&path, &journal.id, &journal.root, QuestionId(1), "1,1")
        .unwrap_err();
    assert!(matches!(error, AnswerQuestionError::InvalidAnswer));
    assert!(!error.to_string().contains("private"));
    assert_eq!(journal.store.load(&journal.id).unwrap(), Some(original));

    Journal::answer_question(&path, &journal.id, &journal.root, QuestionId(1), "2, 1\r\n").unwrap();
    let recorded = journal.store.load(&journal.id).unwrap().unwrap();
    assert_eq!(recorded.version, VERSION);
    snapshot["question"]["answer"] = json!({"status":"answered","selected":["second","private"]});
    assert_eq!(
        serde_json::from_slice::<Value>(&recorded.bytes).unwrap(),
        snapshot
    );
    let checkpoint = journal.restore(&mut session).unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(checkpoint).unwrap(),
        snapshot["question"]
    );
    assert_eq!(session.next_tool().unwrap().id, "q");
    assert!(matches!(
        Journal::answer_question(&path, &journal.id, &journal.root, QuestionId(1), "retry"),
        Err(AnswerQuestionError::NoOpenQuestion)
    ));
    assert_eq!(journal.store.load(&journal.id).unwrap(), Some(recorded));
}

#[test]
fn only_empty_input_records_an_explicit_skip() {
    let (directory, mut journal, mut session) = fixture();
    let path = directory.path().join("sessions.sqlite3");
    let checkpoint = QuestionCheckpoint {
        tool_call_id: "q".into(),
        question: Question {
            id: QuestionId(1),
            text: "What next?".into(),
            options: vec![],
            multiple: false,
        },
        assignment_attached: None,
        skill_activation: None,
        answer: None,
    };
    session
        .restore_at_question(serde_json::from_value(question_history()).unwrap(), "q")
        .unwrap();
    journal.save_question(&session, &checkpoint).unwrap();
    let before = journal.store.load(&journal.id).unwrap();
    for whitespace in [" ", "\t", "\r\n", " \t\r\n"] {
        assert!(matches!(
            Journal::answer_question(&path, &journal.id, &journal.root, QuestionId(1), whitespace),
            Err(AnswerQuestionError::InvalidAnswer)
        ));
        assert_eq!(journal.store.load(&journal.id).unwrap(), before);
    }

    Journal::answer_question(&path, &journal.id, &journal.root, QuestionId(1), "").unwrap();
    let mut restored = Session::new("fixture".into(), String::new(), Vec::new());
    let checkpoint = journal.restore(&mut restored).unwrap().unwrap();
    assert!(matches!(checkpoint.answer, Some(SavedAnswer::Skipped)));
}

#[test]
fn existing_journal_can_use_the_committed_payload_for_a_second_save() {
    let (directory, mut journal, mut session) = fixture();
    session
        .restore_at_question(serde_json::from_value(question_history()).unwrap(), "q")
        .unwrap();
    let checkpoint = QuestionCheckpoint {
        tool_call_id: "q".into(),
        question: Question {
            id: QuestionId(1),
            text: "What next?".into(),
            options: vec![],
            multiple: false,
        },
        assignment_attached: None,
        skill_activation: None,
        answer: Some(SavedAnswer::Skipped),
    };
    journal.save_question(&session, &checkpoint).unwrap();
    let existing = Journal::open_existing(
        directory.path().join("sessions.sqlite3"),
        journal.id.as_str(),
        journal.root.clone(),
    )
    .unwrap();
    let mut session = Session::new("fixture".into(), String::new(), Vec::new());
    let (mut checkpoint, original) = existing.restore_checkpoint(&mut session).unwrap().unwrap();
    session.set_goal(revised_goal());
    let committed = existing
        .save_and_return_payload(&session, Some(&checkpoint), &original)
        .unwrap()
        .unwrap();
    assert_ne!(committed, original);
    assert_eq!(
        journal.store.load(&journal.id).unwrap(),
        Some(committed.clone())
    );

    assert!(
        !existing
            .save_if_unchanged(&session, Some(&checkpoint), &original)
            .unwrap()
    );
    assert!(
        existing
            .save_if_unchanged(&session, Some(&checkpoint), &committed)
            .unwrap()
    );

    session.abort_turn().unwrap();
    let completed = existing
        .save_and_return_payload_with_last_question_id(
            &session,
            None,
            &committed,
            QuestionId(1),
            None,
        )
        .unwrap()
        .unwrap();
    assert_eq!(last_question_id(&completed).unwrap(), QuestionId(1));

    session
        .restore_at_question(serde_json::from_value(question_history()).unwrap(), "q")
        .unwrap();
    checkpoint.question.id = QuestionId(2);
    checkpoint.answer = None;
    let next = journal
        .save_run_and_return_payload_with_last_question_id(
            &session,
            Some(&checkpoint),
            Some(&completed),
            QuestionId(2),
            None,
        )
        .unwrap()
        .unwrap();
    assert_eq!(last_question_id(&next).unwrap(), QuestionId(2));
}

#[test]
fn restores_the_revised_goal_and_compaction_after_a_completed_turn() {
    let (directory, mut journal, mut session) = fixture();
    let messages = json!([
        {"role":"user", "content":"Inspect"},
        {"role":"assistant", "content":"Complete", "tool_calls":[]}
    ]);
    session
        .restore_history(serde_json::from_value(messages.clone()).unwrap())
        .unwrap();
    let mut goal = revised_goal();
    goal.complete(goal.revision()).unwrap();
    let expected = goal.snapshot();
    session.set_goal(goal);
    let summary = CompactionSnapshot {
        covered_turns: 1,
        summary: "Inspected the project.  ".into(),
    };
    session.restore_compaction(summary.clone()).unwrap();
    journal.save(&session).unwrap();

    let root = journal.root.clone();
    drop(journal);
    let journal = Journal::open(directory.path().join("sessions.sqlite3"), "test", root).unwrap();
    let mut restored = Session::new("fixture".into(), String::new(), Vec::new());
    assert!(journal.restore(&mut restored).unwrap().is_none());
    assert_eq!(restored.goal().unwrap().snapshot(), expected);
    assert_eq!(restored.compaction_snapshot(), Some(summary));
    assert_eq!(
        serde_json::to_value(restored.history().unwrap()).unwrap(),
        messages
    );
}

/// Provider state is journaled by message position together with the history,
/// survives reopening, and a fork keeps only the part inside the forked history.
#[test]
fn provider_state_round_trips_with_the_history_and_stops_at_a_fork() {
    let (_directory, mut journal, mut session) = fixture();
    let continuation = Continuation {
        kind: "fixture".into(),
        state: json!({"step": 1}),
    };
    session
        .restore_history_with(
            vec![
                Message::User {
                    content: "Inspect".into(),
                },
                Message::Assistant(agentor_model::AssistantMessage {
                    content: Some("Complete".into()),
                    tool_calls: vec![],
                }),
                Message::User {
                    content: "again".into(),
                },
            ],
            vec![None, Some(continuation.clone()), None],
        )
        .unwrap();
    journal.save(&session).unwrap();

    let stored = json!([{"at": 1, "continuation": {"kind": "fixture", "state": {"step": 1}}}]);
    let payload = SessionStore::load_existing(&journal.path, &journal.id)
        .unwrap()
        .unwrap();
    let snapshot: Value = serde_json::from_slice(&payload.bytes).unwrap();
    assert_eq!(snapshot["continuations"], stored);

    let mut restored = Session::new("fixture".into(), String::new(), Vec::new());
    assert!(journal.restore(&mut restored).unwrap().is_none());
    let agentor_core::History {
        continuations: state,
        ..
    } = restored.history_for_save_with_continuations().unwrap();
    assert_eq!(state.len(), 3);
    assert_eq!(state[1].as_deref(), Some(&continuation));
    assert!(state[0].is_none() && state[2].is_none());

    let root = workspace_binding(&journal.path, &journal.root);
    // A fork through a later message keeps the state inside it.
    let later = fork_at(Some(payload.clone()), 2).unwrap();
    let snapshot: Value = serde_json::from_slice(&later.bytes).unwrap();
    assert_eq!(snapshot["continuations"], stored);
    let (forked, _) = Journal::restore_for_inspection(&later, root).unwrap();
    let agentor_core::History {
        continuations: state,
        ..
    } = forked.history_for_save_with_continuations().unwrap();
    assert_eq!(state[1].as_deref(), Some(&continuation));
    // A fork that ends on the message itself rewrites that message: its state is dropped.
    let earlier = fork_at(Some(payload), 1).unwrap();
    let snapshot: Value = serde_json::from_slice(&earlier.bytes).unwrap();
    assert!(snapshot.get("continuations").is_none());

    // State on a message the provider did not write makes the snapshot invalid.
    let misplaced = json!({
        "root": journal.root.as_path(),
        "messages": [{"role":"user","content":"Inspect"}],
        "continuations": [{"at": 0, "continuation": {"kind": "fixture", "state": {"step": 1}}}],
    });
    assert!(matches!(
        Journal::restore_for_inspection(
            &SessionPayload {
                version: VERSION,
                bytes: serde_json::to_vec(&misplaced).unwrap(),
            },
            root
        ),
        Err(SessionReadError::InvalidSnapshot)
    ));
}

#[test]
fn preserves_the_question_checkpoint_when_revising_the_goal() {
    let (directory, mut journal, mut session) = fixture();
    let messages = question_history();
    let question = json!({
        "tool_call_id":"q",
        "question":{"id":1,"text":"Which option?","options":[],"multiple":false},
        "answer":{"status":"answered","text":"Keep it"}
    });
    let original = SessionPayload {
        version: VERSION,
        bytes: serde_json::to_vec_pretty(&json!({
            "root": journal.root.as_path(), "messages": messages, "question": question,
        }))
        .unwrap(),
    };
    assert_eq!(last_question_id(&original).unwrap(), QuestionId(1));
    journal.store.save(&journal.id, &original).unwrap();
    assert!(
        Journal::open_question(
            &directory.path().join("sessions.sqlite3"),
            &journal.id,
            &journal.root,
        )
        .unwrap()
        .is_none()
    );
    let (checkpoint, payload) = journal.restore_for_run(&mut session).unwrap();
    assert_eq!(payload.as_ref(), Some(&original));
    let checkpoint = checkpoint.unwrap();
    assert!(session.goal().is_none());
    assert_eq!(session.next_tool().unwrap().id, "q");
    let goal = revised_goal();
    let expected = goal.snapshot();
    session.set_goal(goal);
    assert!(
        journal
            .save_run_if_unchanged(&session, Some(&checkpoint), payload.as_ref())
            .unwrap()
    );

    let mut restored = Session::new("fixture".into(), String::new(), Vec::new());
    let checkpoint = journal.restore(&mut restored).unwrap().unwrap();
    assert_eq!(restored.goal().unwrap().snapshot(), expected);
    assert_eq!(serde_json::to_value(checkpoint).unwrap(), question);
    assert_eq!(
        serde_json::to_value(restored.history_at_question("q").unwrap()).unwrap(),
        messages
    );
}

#[test]
fn invalid_goal_leaves_session_history_and_goal_unchanged() {
    let (directory, mut journal, mut session) = fixture();
    let previous = revised_goal();
    let expected = previous.snapshot();
    session.set_goal(previous);
    let mut invalid = expected.clone();
    invalid.status = GoalStatus::Cancelled;
    invalid.revision = GoalRevision(1);
    let snapshot = Snapshot {
        root: journal.root.as_path().to_path_buf(),
        messages: vec![Message::User {
            content: "Inspect".into(),
        }],
        continuations: None,
        question: None::<QuestionCheckpoint>,
        last_question_id: None,
        goal: Some(invalid),
        compaction: None,
    };
    journal
        .store
        .save(
            &journal.id,
            &SessionPayload {
                version: VERSION,
                bytes: serde_json::to_vec(&snapshot).unwrap(),
            },
        )
        .unwrap();

    assert!(matches!(
        Journal::status(
            &directory.path().join("sessions.sqlite3"),
            &journal.id,
            &journal.root,
        ),
        Err(SessionReadError::InvalidSnapshot)
    ));
    let error = journal.restore(&mut session).err().unwrap();
    assert!(matches!(
        error.downcast_ref::<agentor_core::GoalError>(),
        Some(agentor_core::GoalError::InvalidSnapshotRevision { .. })
    ));
    assert!(session.history().unwrap().is_empty());
    assert_eq!(session.goal().unwrap().snapshot(), expected);
}

#[test]
fn checks_restored_answers_against_the_saved_options() {
    let question = Question {
        id: QuestionId(1),
        text: "Select a variant".into(),
        options: vec![QuestionOption {
            id: "valid".into(),
            label: "Valid".into(),
        }],
        multiple: false,
    };
    let mut checkpoint = QuestionCheckpoint {
        tool_call_id: "call-1".into(),
        assignment_attached: None,
        skill_activation: None,
        question,
        answer: Some(
            serde_json::from_value(json!({"status":"answered","selected":["invalid"]})).unwrap(),
        ),
    };
    assert!(checkpoint.validate_answer().is_err());
    checkpoint.answer =
        Some(serde_json::from_value(json!({"status":"answered","selected":["valid"]})).unwrap());
    assert!(checkpoint.validate_answer().is_ok());
}
