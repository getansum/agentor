//! The catalog and saved sessions over one environment, as clients use them.

use std::error::Error;

use agentor_core::CompactionSnapshot;
use agentor_protocol::{
    CompactionInstalled, ContextPayload, ContinuationUsed, DialogueMessage, DialoguePayload,
    FinishReason, ImageRef, ModelPayload, Payload, Question, QuestionAsked, QuestionId, RecordKind,
    RecordSeq, SteeringAdmitted, StepCompleted, TextDelta, TextState, ToolCallRecord,
    ToolResultContent, ToolResultRecord, ToolsPayload, Transcript, TranscriptItem, UserMessage,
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

/// The position of the last record for the message with this text.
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

/// One finished turn.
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
fn rewind_uses_the_opening_record_and_persists_its_source_without_touching_it() -> TestResult {
    let fixture = fixture()?;
    let source = fixture.catalog.selected_or_new()?;
    let tape = fixture.catalog.tape(&source);
    let _owner = tape.acquire()?;
    let image = ImageRef {
        digest: "image".into(),
        mime: "image/png".into(),
        width: 1,
        height: 1,
        render_edge: None,
    };
    let user = tape.append(
        RecordKind::UserMessage,
        None,
        None,
        &Payload::Dialogue(DialoguePayload::UserMessage(UserMessage {
            text: "same text".into(),
            images: vec![image.clone()],
        })),
    )?;
    let opening = tape.append(
        RecordKind::AssistantText,
        None,
        None,
        &Payload::Model(ModelPayload::TextDelta(TextDelta { text: "a ".into() })),
    )?;
    let middle = tape.append(
        RecordKind::AssistantText,
        None,
        None,
        &Payload::Model(ModelPayload::TextDelta(TextDelta {
            text: "reply".into(),
        })),
    )?;
    tape.append(
        RecordKind::ContinuationUsed,
        None,
        None,
        &Payload::Context(ContextPayload::ContinuationUsed(ContinuationUsed {
            kind: "opaque".into(),
            state: serde_json::json!({"provider": "state"}),
        })),
    )?;
    let completion = tape.append(
        RecordKind::AssistantMessage,
        None,
        None,
        &Payload::Model(ModelPayload::StepCompleted(StepCompleted {
            text: None,
            finish_reason: FinishReason::Stop,
            usage: None,
            model: None,
        })),
    )?;
    tape.commit(&[agentor_session_store::TapeEntry::compaction(
        Some(&CompactionSnapshot {
            covered_messages: 2,
            summary: "future".into(),
        }),
        None,
    )?])?;
    say(&tape, "same text")?;
    ask(&tape, 1)?;
    let original = tape.records(Seq(0))?;
    let title = TitleSource::User("rewind");
    for invalid in [middle, completion, Seq(0)] {
        assert!(
            matches!(fixture.catalog.rewind(&source, title, RecordSeq(invalid.0), true),
            Err(CatalogError::NotAMessage(seq)) if seq.0 == invalid.0)
        );
    }
    let empty = fixture
        .catalog
        .rewind(&source, title, RecordSeq(user.0), false)?;
    assert!(
        fixture
            .catalog
            .tape(&empty)
            .restore()?
            .history
            .messages
            .is_empty()
    );
    let before = fixture
        .catalog
        .rewind(&source, title, RecordSeq(opening.0), false)?;
    let through = fixture
        .catalog
        .rewind(&source, title, RecordSeq(opening.0), true)?;
    let expected_user = DialogueMessage::UserMedia {
        text: "same text".into(),
        images: vec![image],
    };
    assert_eq!(
        Transcript::saved(&fixture.catalog.tape(&before).records(Seq(0))?).messages(),
        std::slice::from_ref(&expected_user)
    );
    let branch = fixture.catalog.tape(&through);
    let copied = branch.records(Seq(0))?;
    assert_eq!(
        Transcript::saved(&copied).messages(),
        [expected_user, DialogueMessage::Agent("a reply".into())]
    );
    assert_eq!(
        copied.iter().map(|record| record.kind).collect::<Vec<_>>(),
        [
            RecordKind::RewindCreated,
            RecordKind::UserMessage,
            RecordKind::AssistantMessage
        ]
    );
    assert!(matches!(&copied[0].payload,
        Payload::Context(ContextPayload::RewindCreated(created))
        if created.source.seq.0 == opening.0 && created.source.conversation == source.conversation.as_str() && created.through));
    let restored = branch.restore()?;
    assert!(
        restored.compaction.is_none() && restored.question.is_none() && restored.resume.is_none()
    );
    assert!(ExternalActions::new(branch.clone()).actions()?.is_empty());
    say(&branch, "independent")?;
    assert_eq!(tape.records(Seq(0))?, original);
    assert_eq!(fixture.catalog.rewind_source(source.number)?, None);
    let reopened = SessionCatalog::find(
        SharedEnvironment::new(fixture.environment.open()?),
        &fixture.root,
        GitContext::None,
    )?
    .expect("saved catalog");
    assert_eq!(reopened.rewind_source(through.number)?, Some(source.number));
    assert_eq!(
        reopened
            .selected()?
            .expect("source remains selected")
            .number,
        source.number
    );
    Ok(())
}

fn tool_call(tape: &SessionTape, id: &str) -> TestResult {
    tape.append(
        RecordKind::ToolCall,
        None,
        None,
        &Payload::Tools(ToolsPayload::Call(ToolCallRecord {
            call_id: id.into(),
            name: "write".into(),
            arguments: serde_json::json!({}),
        })),
    )?;
    Ok(())
}

fn tool_result(tape: &SessionTape, id: &str) -> TestResult {
    tape.append(
        RecordKind::ToolResult,
        None,
        None,
        &Payload::Tools(ToolsPayload::Result(ToolResultRecord {
            call_id: id.into(),
            ok: true,
            content: ToolResultContent::Text {
                text: "saved".into(),
            },
            summary: None,
            diff: Some("display only".into()),
            duration_ms: None,
            images: Vec::new(),
        })),
    )?;
    Ok(())
}

#[test]
fn rewind_validates_whole_batches_and_preserves_a_safe_steering_boundary() -> TestResult {
    let fixture = fixture()?;
    let source = fixture.catalog.selected_or_new()?;
    let tape = fixture.catalog.tape(&source);
    let title = TitleSource::User("rewind");
    say(&tape, "input")?;
    reply(&tape, "calling two", FinishReason::ToolCalls)?;
    let anchor = message(&tape, "calling two")?;
    tool_call(&tape, "a")?;
    tool_call(&tape, "b")?;
    tool_result(&tape, "a")?;
    assert!(
        matches!(fixture.catalog.rewind(&source, title, anchor, true), Err(CatalogError::RewindToolBatch(seq)) if seq == anchor)
    );
    assert_eq!(fixture.catalog.list()?.len(), 1);
    tool_result(&tape, "b")?;
    let steering = tape.append(
        RecordKind::SteeringAdmitted,
        None,
        None,
        &Payload::Dialogue(DialoguePayload::SteeringAdmitted(SteeringAdmitted {
            text: "steer".into(),
            images: Vec::new(),
        })),
    )?;
    say(&tape, "later input")?;
    let through = fixture.catalog.rewind(&source, title, anchor, true)?;
    let copied = fixture.catalog.tape(&through).records(Seq(0))?;
    assert_eq!(
        Transcript::saved(&copied).messages(),
        [
            DialogueMessage::User("input".into()),
            DialogueMessage::Agent("calling two".into())
        ]
    );
    assert_eq!(
        copied
            .iter()
            .filter(|record| record.kind == RecordKind::ToolResult)
            .count(),
        2
    );
    assert_eq!(
        fixture
            .catalog
            .tape(&through)
            .restore()?
            .history
            .messages
            .len(),
        4
    );
    for retain in [false, true] {
        let branch = fixture
            .catalog
            .rewind(&source, title, RecordSeq(steering.0), retain)?;
        let branch = fixture.catalog.tape(&branch);
        assert_eq!(
            branch.restore()?.history.messages.len(),
            4 + usize::from(retain)
        );
        assert!(ExternalActions::new(branch).actions()?.is_empty());
    }
    Ok(())
}

#[test]
fn rewind_does_not_cross_a_steering_record_to_complete_a_tool_batch() -> TestResult {
    let fixture = fixture()?;
    let source = fixture.catalog.selected_or_new()?;
    let tape = fixture.catalog.tape(&source);
    let title = TitleSource::User("rewind");
    say(&tape, "input")?;
    reply(&tape, "calling", FinishReason::ToolCalls)?;
    let assistant = message(&tape, "calling")?;
    tool_call(&tape, "a")?;
    let steering = tape.append(
        RecordKind::SteeringAdmitted,
        None,
        None,
        &Payload::Dialogue(DialoguePayload::SteeringAdmitted(SteeringAdmitted {
            text: "early steer".into(),
            images: Vec::new(),
        })),
    )?;
    tool_result(&tape, "a")?;
    assert!(
        matches!(fixture.catalog.rewind(&source, title, assistant, true), Err(CatalogError::RewindToolBatch(seq)) if seq == assistant)
    );
    for retain in [false, true] {
        assert!(
            matches!(fixture.catalog.rewind(&source, title, RecordSeq(steering.0), retain), Err(CatalogError::RewindSteering(seq)) if seq.0 == steering.0)
        );
    }
    assert_eq!(fixture.catalog.list()?.len(), 1);
    Ok(())
}

#[test]
fn editing_a_streamed_reply_keeps_only_the_prefix_and_persists_provenance() -> TestResult {
    let fixture = fixture()?;
    let source = fixture.catalog.selected_or_new()?;
    let tape = fixture.catalog.tape(&source);
    let title = TitleSource::User("rewind edit");
    say(&tape, "input")?;
    let user = message(&tape, "input")?;
    reply(&tape, "earlier step", FinishReason::ToolCalls)?;
    tool_call(&tape, "earlier")?;
    tool_result(&tape, "earlier")?;
    let delta = |text: &str| {
        tape.append(
            RecordKind::AssistantText,
            None,
            None,
            &Payload::Model(ModelPayload::TextDelta(TextDelta { text: text.into() })),
        )
        .map(|seq| RecordSeq(seq.0))
    };
    let anchor = delta("selected ")?;
    let middle = delta("reply")?;
    reply(&tape, "selected reply", FinishReason::ToolCalls)?;
    let completion = message(&tape, "selected reply")?;
    tool_call(&tape, "selected")?;
    tool_result(&tape, "selected")?;
    say(&tape, "later input")?;
    reply(&tape, "later reply", FinishReason::Stop)?;
    let partial = delta("not finished")?;
    let original = tape.records(Seq(0))?;

    for invalid in [RecordSeq(0), user, middle, completion, partial] {
        assert!(matches!(
            fixture.catalog.rewind_edit_reply(&source, title, invalid, "replacement".into()),
            Err(CatalogError::NotAMessage(seq)) if seq == invalid
        ));
    }
    assert!(matches!(
        fixture
            .catalog
            .rewind_edit_reply(&source, title, anchor, " \n ".into()),
        Err(CatalogError::EmptyEditedReply)
    ));
    assert_eq!(fixture.catalog.list()?.len(), 1);

    let replacement = "  A replacement\nwith formatting.  ";
    let branch = fixture
        .catalog
        .rewind_edit_reply(&source, title, anchor, replacement.into())?;
    let reopened = SessionCatalog::find(
        SharedEnvironment::new(fixture.environment.open()?),
        &fixture.root,
        GitContext::None,
    )?
    .expect("saved catalog");
    assert_eq!(reopened.rewind_source(branch.number)?, Some(source.number));
    let branch_tape = reopened.tape(&branch);
    let copied = branch_tape.records(Seq(0))?;
    assert_eq!(
        copied.iter().map(|record| record.kind).collect::<Vec<_>>(),
        [
            RecordKind::RewindCreated,
            RecordKind::UserMessage,
            RecordKind::AssistantMessage,
            RecordKind::ToolCall,
            RecordKind::ToolResult,
            RecordKind::ReplyEdited
        ],
    );
    assert!(matches!(&copied[3].payload,
        Payload::Tools(ToolsPayload::Call(call)) if call.call_id == "earlier"));
    assert!(matches!(&copied[5].payload,
        Payload::Dialogue(DialoguePayload::ReplyEdited(edit))
        if edit.text == replacement && edit.source.seq == anchor
            && edit.source.conversation == source.conversation.as_str()));
    let transcript = Transcript::saved(&copied);
    let edited = transcript.entries().last().expect("edited reply");
    assert_eq!(edited.seq, edited.last);
    assert!(matches!(&edited.item,
        TranscriptItem::Agent { text, state: TextState::Complete, edited_by_user: true }
        if text == replacement));
    let restored = branch_tape.restore()?;
    assert_eq!(restored.history.messages.len(), 4);
    assert!(
        restored.interrupted.is_none() && restored.resume.is_none() && restored.question.is_none()
    );
    assert!(
        ExternalActions::new(branch_tape.clone())
            .actions()?
            .is_empty()
    );

    let through = reopened.rewind(&branch, title, edited.seq, true)?;
    let through = Transcript::saved(&reopened.tape(&through).records(Seq(0))?);
    assert!(matches!(
        &through.entries().last().unwrap().item,
        TranscriptItem::Agent {
            edited_by_user: true,
            ..
        }
    ));
    let reedit = reopened.rewind_edit_reply(&branch, title, edited.seq, "next edit".into())?;
    let again = reopened.tape(&reedit).records(Seq(0))?;
    assert_eq!(reopened.rewind_source(reedit.number)?, Some(branch.number));
    assert_eq!(again.len(), copied.len());
    assert!(matches!(&again.last().unwrap().payload,
        Payload::Dialogue(DialoguePayload::ReplyEdited(edit))
        if edit.text == "next edit" && edit.source.seq == edited.seq
            && edit.source.conversation == branch.conversation.as_str()));
    assert_eq!(branch_tape.records(Seq(0))?, copied);
    assert_eq!(tape.records(Seq(0))?, original);
    Ok(())
}

#[test]
fn editing_rejects_an_incomplete_earlier_batch_but_need_not_settle_the_replaced_one() -> TestResult
{
    let fixture = fixture()?;
    let source = fixture.catalog.selected_or_new()?;
    let tape = fixture.catalog.tape(&source);
    let title = TitleSource::User("rewind edit");
    say(&tape, "input")?;
    reply(&tape, "first batch", FinishReason::ToolCalls)?;
    let first = message(&tape, "first batch")?;
    tool_call(&tape, "missing result")?;
    reply(&tape, "second step", FinishReason::Stop)?;
    let second = message(&tape, "second step")?;
    assert!(matches!(
        fixture.catalog.rewind_edit_reply(&source, title, second, "new".into()),
        Err(CatalogError::RewindToolBatch(seq)) if seq == first
    ));
    assert_eq!(fixture.catalog.list()?.len(), 1);
    let branch = fixture
        .catalog
        .rewind_edit_reply(&source, title, first, "new".into())?;
    assert_eq!(
        fixture
            .catalog
            .tape(&branch)
            .restore()?
            .history
            .messages
            .len(),
        2
    );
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
