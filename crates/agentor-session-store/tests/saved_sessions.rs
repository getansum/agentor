//! The catalog and saved sessions over one environment, as clients use them.

use std::error::Error;

use agentor_core::CompactionSnapshot;
use agentor_protocol::{
    CompactionInstalled, ContextPayload, DialogueMessage, DialoguePayload, FinishReason,
    ModelPayload, Payload, Question, QuestionAsked, QuestionId, RecordKind, RecordSeq,
    StepCompleted, ToolCallRecord, ToolsPayload, Transcript, TranscriptItem, UserMessage,
};
use agentor_session_store::{
    CaptureIntent, CaptureOutbox, CatalogError, ExternalActionStatus, ExternalActions,
    SessionCatalog, SessionTape, SharedEnvironment,
    saved_sessions::{AnswerQuestionError, SavedSessions, SessionStatus},
};
use agentor_storage::{
    EnvironmentError, EnvironmentRoot, GitContext, Seq, SessionId, SessionPreferences, TitleSource,
};
use agentor_workspace::WorkspaceRoot;

type TestResult = Result<(), Box<dyn Error>>;

struct Fixture {
    directory: tempfile::TempDir,
    environment: EnvironmentRoot,
    root: WorkspaceRoot,
    catalog: SessionCatalog,
}

fn fixture() -> Result<Fixture, Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let environment = EnvironmentRoot::at(directory.path().join("environment"));
    let store = SharedEnvironment::new(environment.initialize()?);
    let project = directory.path().join("project");
    std::fs::create_dir(&project)?;
    let root = WorkspaceRoot::new(&project)?;
    let catalog = SessionCatalog::open(store, &root, GitContext::None)?;
    Ok(Fixture {
        directory,
        environment,
        root,
        catalog,
    })
}

impl Fixture {
    fn saved(&self) -> Result<SavedSessions, Box<dyn Error>> {
        Ok(SavedSessions::new(
            self.root.as_path(),
            self.environment.clone(),
        )?)
    }
}

fn say(tape: &SessionTape, text: &str) -> TestResult {
    tape.append(
        RecordKind::UserMessage,
        None,
        None,
        &Payload::Dialogue(DialoguePayload::UserMessage(UserMessage {
            text: text.into(),
            images: Vec::new(),
        })),
    )?;
    Ok(())
}

fn reply(tape: &SessionTape, text: &str, finish_reason: FinishReason) -> TestResult {
    tape.append(
        RecordKind::AssistantMessage,
        None,
        None,
        &Payload::Model(ModelPayload::StepCompleted(StepCompleted {
            text: Some(text.into()),
            finish_reason,
            usage: None,
            model: None,
        })),
    )?;
    Ok(())
}

/// One finished turn.
/// The position of the message with this text.
fn message(tape: &SessionTape, text: &str) -> Result<RecordSeq, Box<dyn Error>> {
    Transcript::saved(&tape.records(Seq(0))?)
        .entries()
        .iter()
        .find(|entry| {
            matches!(&entry.item,
                TranscriptItem::User { text: found, .. } | TranscriptItem::Agent { text: found, .. }
                    if found == text)
        })
        .map(|entry| entry.last)
        .ok_or_else(|| format!("no message {text:?}").into())
}

fn turn(tape: &SessionTape, input: &str, output: &str) -> TestResult {
    let attempt = ExternalActions::new(tape.clone()).begin_turn(None)?;
    say(tape, input)?;
    reply(tape, output, FinishReason::Stop)?;
    attempt.finish_turn(ExternalActionStatus::Completed);
    Ok(())
}

/// A turn stopped at question `id`.
fn ask(tape: &SessionTape, id: u64) -> TestResult {
    let attempt = ExternalActions::new(tape.clone()).begin_turn(None)?;
    say(tape, "ask me")?;
    reply(tape, "One moment.", FinishReason::ToolCalls)?;
    tape.append(
        RecordKind::ToolCall,
        None,
        None,
        &Payload::Tools(ToolsPayload::Call(ToolCallRecord {
            call_id: "ask".into(),
            name: "question".into(),
            arguments: serde_json::json!({}),
        })),
    )?;
    tape.append(
        RecordKind::QuestionAsked,
        None,
        None,
        &Payload::Dialogue(DialoguePayload::QuestionAsked(QuestionAsked {
            question: Question {
                id: QuestionId(id),
                text: "Continue?".into(),
                options: Vec::new(),
                multiple: false,
            },
            call_id: "ask".into(),
            assignment_attached: None,
            skill: None,
        })),
    )?;
    attempt.finish_turn(ExternalActionStatus::NeedsInput);
    Ok(())
}

#[test]
fn a_session_is_found_by_its_name_whatever_git_area_it_began_in() -> TestResult {
    let fixture = fixture()?;
    let id = SessionId::new("work")?;
    let first = fixture.catalog.named(&id)?;
    let store = SharedEnvironment::new(fixture.environment.open()?);
    let branch = GitContext::Branch(agentor_storage::GitRef::new("refs/heads/topic")?);
    let topic = SessionCatalog::find(store, &fixture.root, branch)?.expect("known root");
    assert_eq!(topic.named(&id)?.conversation, first.conversation);
    assert!(topic.list()?.is_empty());

    let default = fixture.catalog.selected_or_new()?;
    assert_eq!((default.title.as_str(), default.active), ("Default", true));
    assert_eq!(fixture.catalog.selected_or_new()?, default);
    Ok(())
}

#[test]
fn settings_saved_by_another_client_are_not_overwritten() -> TestResult {
    let fixture = fixture()?;
    let entry = fixture.catalog.selected_or_new()?;
    assert_eq!(entry.settings, None);
    let model = serde_json::json!({"model": "one"});
    let saved = fixture.catalog.save_settings(&entry, &model)?;
    assert_eq!(
        saved.settings.as_ref().map(|(_, value)| value),
        Some(&model)
    );
    assert!(matches!(
        fixture
            .catalog
            .save_settings(&entry, &serde_json::json!({})),
        Err(CatalogError::SessionUnavailable)
    ));
    // The dialogue moving on is not a conflict of settings.
    turn(&fixture.catalog.tape(&saved), "hello", "hi")?;
    fixture
        .catalog
        .save_settings(&saved, &serde_json::json!({"model": "two"}))?;
    fixture.catalog.remember(&SessionPreferences {
        model: Some("one".into()),
        mode: None,
    })?;
    assert_eq!(fixture.catalog.preferences()?.model.as_deref(), Some("one"));
    Ok(())
}

#[test]
fn titles_follow_suggestions_until_the_user_names_the_session() -> TestResult {
    let fixture = fixture()?;
    let entry = fixture.catalog.selected_or_new()?;
    let tape = fixture.catalog.tape(&entry);
    tape.suggest_title("  Fix\n\u{202e}the   parser ");
    assert_eq!(fixture.catalog.refresh(&entry)?.title, "Fix the parser");
    tape.suggest_title(&"long ".repeat(40));
    let long = fixture.catalog.refresh(&entry)?.title;
    assert!(long.ends_with('…') && long.chars().count() <= 72);
    fixture.catalog.rename(&entry, "Mine")?;
    tape.suggest_title("Another");
    assert_eq!(fixture.catalog.refresh(&entry)?.title, "Mine");
    Ok(())
}

#[test]
fn a_session_in_use_or_selected_is_not_removed() -> TestResult {
    let fixture = fixture()?;
    let selected = fixture.catalog.selected_or_new()?;
    assert!(fixture.catalog.remove(&selected).is_err());
    let other = fixture.catalog.create(TitleSource::User("Other"), &[])?;
    let owner = fixture.catalog.tape(&other).acquire()?;
    assert!(fixture.catalog.remove(&other).is_err());
    drop(owner);
    fixture.catalog.remove(&other)?;
    assert!(fixture.catalog.entry(other.number)?.is_none());
    assert!(matches!(
        fixture
            .catalog
            .save_settings(&other, &serde_json::json!({})),
        Err(CatalogError::SessionUnavailable)
    ));
    Ok(())
}

#[test]
fn a_fork_copies_the_dialogue_without_attempts_or_a_later_future() -> TestResult {
    let fixture = fixture()?;
    let source = fixture.catalog.selected_or_new()?;
    let tape = fixture.catalog.tape(&source);
    turn(&tape, "first", "one")?;
    turn(&tape, "second", "two")?;
    tape.append(
        RecordKind::CompactionInstalled,
        None,
        None,
        &Payload::Context(ContextPayload::CompactionInstalled(CompactionInstalled {
            covered_messages: 2,
            summary: "summary".into(),
        })),
    )?;

    let whole = fixture
        .catalog
        .fork(&source, TitleSource::User("Fork"), None)?;
    let copy = fixture.catalog.tape(&whole);
    let (original, restored) = (tape.restore()?, copy.restore()?);
    assert!(restored.history == original.history);
    assert_eq!(
        restored.compaction,
        Some(CompactionSnapshot {
            covered_messages: 2,
            summary: "summary".into()
        })
    );
    assert!(ExternalActions::new(copy).actions()?.is_empty());

    let part = fixture.catalog.fork(
        &source,
        TitleSource::Automatic(None),
        Some(message(&tape, "second")?),
    )?;
    let part_records = fixture.catalog.tape(&part).records(Seq(0))?;
    assert_eq!(
        Transcript::saved(&part_records).messages(),
        [
            DialogueMessage::User("first".into()),
            DialogueMessage::Agent("one".into()),
            DialogueMessage::User("second".into())
        ]
    );
    assert_eq!(fixture.catalog.tape(&part).restore()?.compaction, None);
    // The last record is the compaction, not a message.
    let head = RecordSeq(tape.head()?.0);
    for position in [head, RecordSeq(head.0 + 1)] {
        assert!(matches!(
            fixture
                .catalog
                .fork(&source, TitleSource::Automatic(None), Some(position)),
            Err(CatalogError::NotAMessage(at)) if at == position
        ));
    }

    // A question belongs to its session, but the dialogue before it does not.
    ask(&tape, 1)?;
    assert!(matches!(
        fixture
            .catalog
            .fork(&source, TitleSource::User("Fork"), None),
        Err(CatalogError::ForkPendingQuestion)
    ));
    let before_question = fixture.catalog.fork(
        &source,
        TitleSource::Automatic(None),
        Some(message(&tape, "two")?),
    )?;
    let restored = fixture.catalog.tape(&before_question).restore()?;
    assert!(restored.question.is_none());
    assert_eq!(restored.history.messages.len(), 4);
    Ok(())
}

#[test]
fn a_saved_question_is_answered_once_and_only_while_nobody_works_in_the_session() -> TestResult {
    let fixture = fixture()?;
    let id = SessionId::new("work")?;
    let tape = fixture.catalog.tape(&fixture.catalog.named(&id)?);
    let saved = fixture.saved()?;
    assert_eq!(saved.status(&id)?, SessionStatus::Unknown);
    assert!(saved.list()?.is_empty());
    turn(&tape, "hello", "hi")?;
    assert_eq!(saved.status(&id)?, SessionStatus::Completed);
    assert_eq!(saved.list()?, std::slice::from_ref(&id));
    ask(&tape, 4)?;
    let question_id = QuestionId(4);
    assert_eq!(
        saved.status(&id)?,
        SessionStatus::QuestionPending { question_id }
    );
    assert_eq!(saved.question(&id)?.map(|q| q.id), Some(question_id));

    assert!(matches!(
        saved.answer_text(&id, QuestionId(3), "yes"),
        Err(AnswerQuestionError::QuestionMismatch)
    ));
    // Blank text is not a skip.
    assert!(matches!(
        saved.answer_text(&id, question_id, "   "),
        Err(AnswerQuestionError::InvalidAnswer)
    ));
    let owner = tape.acquire()?;
    assert!(matches!(
        saved.answer_text(&id, question_id, "yes"),
        Err(AnswerQuestionError::Conflict)
    ));
    drop(owner);
    saved.answer_text(&id, question_id, "yes")?;
    assert_eq!(
        saved.status(&id)?,
        SessionStatus::AnswerRecorded { question_id }
    );
    assert!(matches!(
        saved.answer_text(&id, question_id, "no"),
        Err(AnswerQuestionError::NoOpenQuestion)
    ));

    // The next continuation finds the answer recorded offline.
    let owner = tape.acquire()?;
    let continued = ExternalActions::new(tape.clone()).begin_continuation(question_id, &owner)?;
    assert_eq!(continued.interrupted(), None);
    assert!(matches!(
        saved.status(&id)?,
        SessionStatus::AnswerRecorded { .. }
    ));
    Ok(())
}

#[test]
fn a_saved_session_of_another_root_or_environment_is_unknown() -> TestResult {
    let fixture = fixture()?;
    let id = SessionId::new("work")?;
    turn(
        &fixture.catalog.tape(&fixture.catalog.named(&id)?),
        "hello",
        "hi",
    )?;
    let other = fixture.directory.path().join("other");
    std::fs::create_dir(&other)?;
    let saved = SavedSessions::new(&other, fixture.environment.clone())?;
    assert_eq!(saved.status(&id)?, SessionStatus::Unknown);
    assert!(saved.list()?.is_empty() && saved.question(&id)?.is_none());
    let missing = EnvironmentRoot::at(fixture.directory.path().join("missing"));
    let saved = SavedSessions::new(fixture.root.as_path(), missing.clone())?;
    assert!(saved.list().is_err());
    assert!(!missing.as_path().exists());
    Ok(())
}

#[test]
fn a_capture_ends_with_its_turn_and_is_delivered_once() -> TestResult {
    let fixture = fixture()?;
    let tape = fixture.catalog.tape(&fixture.catalog.selected_or_new()?);
    let intent = |turn: &str, scope| CaptureIntent {
        turn: turn.into(),
        scope: [scope; 32],
        permit: [0; 16],
        observed: 1,
        deferred_watermark: None,
        candidates: Vec::new(),
    };
    for (turn, scope) in [("one", 1), ("other", 2), ("two", 1)] {
        let attempt = ExternalActions::new(tape.clone()).begin_turn(None)?;
        let entry = CaptureOutbox::entry(&intent(turn, scope), attempt.id())?;
        attempt.finish_turn_with(ExternalActionStatus::Completed, &[entry])?;
    }
    let deliver = |accept: usize| {
        let mut seen = Vec::new();
        CaptureOutbox::new(tape.clone()).deliver([1; 32], &Default::default(), |intent| {
            seen.push(intent.turn);
            seen.len() <= accept
        });
        seen
    };
    // A refused capture stays for the next delivery.
    assert_eq!(deliver(1), ["one", "two"]);
    assert_eq!(deliver(9), ["two"]);
    assert!(deliver(9).is_empty());
    let queued = tape.records_of(Seq(0), &[RecordKind::MemoryCaptureQueued])?;
    assert_eq!(queued.len(), 3);
    Ok(())
}

#[test]
fn an_unknown_environment_error_names_the_owner() -> TestResult {
    let fixture = fixture()?;
    let tape = fixture.catalog.tape(&fixture.catalog.selected_or_new()?);
    let _owner = tape.acquire()?;
    assert!(matches!(
        tape.acquire(),
        Err(agentor_session_store::TapeError::Storage(
            EnvironmentError::ConversationBusy { .. }
        ))
    ));
    Ok(())
}
