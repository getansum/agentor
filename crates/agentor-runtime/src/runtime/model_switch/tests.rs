use agentor_model::CancellationToken;
use std::{path::Path, sync::Mutex};

use super::*;
use crate::{
    BootstrapOptions,
    application::SessionServices,
    execution::SessionLog,
    interactive::InteractiveSessions,
    read_only_policy,
    test_support::{fixture_environment, fixture_tape},
};
use agentor_model::{
    AssistantMessage, FinishReason, Message, ModelError, ModelEvent, ModelRequest, ModelResponse,
    ModelStream, StreamExt,
};

#[derive(Default)]
struct Recorder(Mutex<Vec<String>>);

impl ModelProvider for Recorder {
    fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
        self.0.lock().unwrap().push(request.model.clone());
        let result = if request.model == "offline" {
            Err(ModelError::Network)
        } else {
            Ok(ModelEvent::Completed(ModelResponse {
                message: AssistantMessage {
                    content: Some(
                        if request.model == "verbose"
                            && request.generation.max_output_tokens
                                == Some(crate::text_generation::short_answer_output_cap(
                                    NonZeroU32::new(200000),
                                ))
                        {
                            "я".repeat(4097)
                        } else {
                            "Summary".into()
                        },
                    ),
                    tool_calls: vec![],
                    continuation: None,
                },
                finish_reason: FinishReason::Stop,
                usage: None,
            }))
        };
        futures_util::stream::iter([result]).boxed()
    }
}

fn fixture(window: u32) -> Session {
    Session::new("target".into(), "Instructions".into(), vec![])
        .with_model_limits(NonZeroU32::new(window), None)
}

#[tokio::test]
async fn batches_large_prefix_and_uses_target_only_after_provider_failure() -> Result<()> {
    let history: Vec<_> = (0..3)
        .flat_map(|i| {
            [
                Message::User {
                    content: format!("task {i}"),
                },
                Message::Assistant(AssistantMessage {
                    // About one token per repeated word. Each message stays
                    // under the 64 KiB summary batch cap while the whole
                    // prefix crosses it, so summaries batch the same way.
                    content: Some("long ".repeat(13000)),
                    tool_calls: vec![],
                    continuation: None,
                }),
            ]
        })
        .collect();
    for model in ["source", "offline", "verbose"] {
        let recorder = Recorder::default();
        let mut session = fixture(24000);
        session.restore_history(history.clone())?;
        assert!(
            adapt(
                &mut session,
                &recorder,
                (&recorder, model, NonZeroU32::new(200000)),
                None
            )
            .await?
        );
        let calls = recorder.0.lock().unwrap();
        if model == "verbose" {
            assert_eq!(*calls, ["verbose"; 4]);
            assert_eq!(session.compaction_snapshot().unwrap().summary, "Summary");
        } else if model == "source" {
            assert_eq!(*calls, ["source", "source"]);
        } else {
            assert_eq!(*calls, ["offline", "target", "target"]);
        }
        assert_eq!(session.compaction_snapshot().unwrap().covered_messages, 4);
        assert!(session.history()? == history);
    }
    Ok(())
}

#[tokio::test]
async fn single_large_turn_uses_the_source_window() -> Result<()> {
    let mut session = fixture(12000);
    session.restore_history(vec![
        Message::User {
            content: "task".into(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("details ".repeat(10000)),
            tool_calls: vec![],
            continuation: None,
        }),
    ])?;
    let recorder = Recorder::default();
    assert!(
        adapt(
            &mut session,
            &recorder,
            (&recorder, "source", NonZeroU32::new(150000)),
            None
        )
        .await?
    );
    assert_eq!(*recorder.0.lock().unwrap(), ["source"]);
    assert_eq!(session.compaction_snapshot().unwrap().covered_messages, 2);
    Ok(())
}

#[test]
fn settings_that_were_not_saved_leave_the_summary_unchanged() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = agentor_workspace::WorkspaceRoot::new(dir.path())?;
    let catalog = SessionCatalog::open(
        crate::session_store::SharedEnvironment::new(fixture_environment(dir.path()).open()?),
        &root,
        agentor_storage::GitContext::None,
    )?;
    let stale = catalog.selected_or_new()?;
    let summary = CompactionSnapshot {
        covered_messages: 2,
        summary: "brief".into(),
    };
    let records = [TapeEntry::compaction(Some(&summary), None)?];
    let current = catalog.save_settings(&stale, &serde_json::json!({"model": "one"}))?;
    let settings = serde_json::json!({"model": "two"});
    assert!(
        catalog
            .save_settings_with(&stale, &settings, &records)
            .is_err()
    );
    let tape = catalog.tape(&current);
    assert!(tape.restore()?.compaction.is_none());
    assert_eq!(catalog.list()?[0].settings, current.settings);

    catalog.save_settings_with(&current, &settings, &records)?;
    assert!(tape.restore()?.compaction.is_some());
    Ok(())
}

#[tokio::test]
async fn rejects_impossible_switch_then_restores_originals_and_commits_next_change() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    std::fs::write(
        root.join("config.toml"),
        r#"
[defaults]
model='fixture/normal'
[providers.fixture]
type='openai-compatible'
base_url='http://127.0.0.1:1/v1'
api_key='fixture'
[providers.fixture.models.normal]
id='normal'
context_window=100000
[providers.fixture.models.large]
id='large'
context_window=200000
[providers.fixture.models.tiny]
id='tiny'
context_window=128
"#,
    )?;
    let mut seed = fixture(100000);
    seed.restore_history(vec![
        Message::User {
            content: "task".into(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("detail".into()),
            tool_calls: vec![],
            continuation: None,
        }),
    ])?;
    seed.restore_compaction(CompactionSnapshot {
        covered_messages: 2,
        summary: "brief".into(),
    })?;
    record(&fixture_tape(root), &seed)?;
    let (mut manager, old) = InteractiveSessions::open(
        BootstrapOptions {
            directory: root,
            home: None,
            config_path: Some(Path::new("config.toml")),
            profile: None,
            policy: read_only_policy(),
        },
        SessionServices {
            session: Some(crate::SessionId::new("fixture")?),
            environment: Some(fixture_environment(root)),
            ..Default::default()
        },
        None,
    )?;
    assert!(manager.change_model(Some("fixture/tiny")).await.is_err());
    assert_eq!(manager.model(), Some("fixture/normal"));
    old.session.set_goal("Inspect")?;
    let new = manager.change_model(Some("fixture/large")).await?;
    new.session.set_goal("Verify")?;
    let mut reopened = fixture(200000);
    SessionLog::restore(fixture_tape(root), &mut reopened)?;
    assert!(reopened.compaction_snapshot().is_none());
    assert!(reopened.history()? == seed.history()?);
    assert!(reopened.goal().is_some());
    Ok(())
}

#[test]
fn user_goal_names_automatic_sessions_without_overriding_manual_titles() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    std::fs::write(
        root.join("config.toml"),
        r#"
[defaults]
model='fixture/normal'
[providers.fixture]
type='openai-compatible'
base_url='http://127.0.0.1:1/v1'
api_key='fixture'
[providers.fixture.models.normal]
id='normal'
context_window=100000
"#,
    )?;
    let (mut manager, _configured) = InteractiveSessions::open(
        BootstrapOptions {
            directory: root,
            home: None,
            config_path: Some(Path::new("config.toml")),
            profile: None,
            policy: read_only_policy(),
        },
        SessionServices {
            session: Some(crate::SessionId::new("fixture")?),
            environment: Some(fixture_environment(root)),
            ..Default::default()
        },
        None,
    )?;
    let session = manager.open_sessions().remove(0);
    session.set_goal("  Improve the desktop activity panel  ")?;
    let saved = manager.list()?;
    let [entry] = saved.as_slice() else {
        panic!("catalog after user goal: {saved:?}")
    };
    assert_eq!(entry.title, "Improve the desktop activity panel");
    manager.rename_number(entry.number, "My session")?;
    session.set_goal("A model may not replace this title")?;
    assert_eq!(manager.list()?[0].title, "My session");
    Ok(())
}

#[tokio::test]
async fn rewind_selects_an_idle_branch_and_leaves_the_source_alive() -> Result<()> {
    use agentor_protocol::{RecordKind, RecordSeq, SessionPhase, TextState, TranscriptItem};

    let dir = tempfile::tempdir()?;
    let root = dir.path();
    std::fs::write(
        root.join("config.toml"),
        r#"
[defaults]
model='fixture/normal'
[providers.fixture]
type='openai-compatible'
base_url='http://127.0.0.1:1/v1'
api_key='fixture'
[providers.fixture.models.normal]
id='normal'
context_window=100000
"#,
    )?;
    let mut seed = fixture(100000);
    seed.restore_history(vec![
        Message::User {
            content: "keep or edit".into(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("not retained".into()),
            tool_calls: vec![],
            continuation: None,
        }),
    ])?;
    record(&fixture_tape(root), &seed)?;
    let open = || {
        InteractiveSessions::open(
            BootstrapOptions {
                directory: root,
                home: None,
                config_path: Some(Path::new("config.toml")),
                profile: None,
                policy: read_only_policy(),
            },
            SessionServices {
                session: Some(crate::SessionId::new("fixture")?),
                environment: Some(fixture_environment(root)),
                ..Default::default()
            },
            None,
        )
    };
    let (mut manager, original) = open()?;
    let source = manager.current().number;
    let original_records = original.session.timeline(RecordSeq(0))?.records;
    let anchor = original_records
        .iter()
        .find(|record| record.kind == RecordKind::UserMessage)
        .expect("saved input")
        .session
        .seq;
    let branch = manager.rewind_at(source, anchor, true)?;
    let number = manager.current().number;
    assert_ne!(source, number);
    assert_eq!(manager.rewind_source(number)?, Some(source));
    assert_eq!(branch.session.state().phase, SessionPhase::Idle);
    let records = branch.session.timeline(RecordSeq(0))?.records;
    assert!(
        records
            .iter()
            .any(|record| record.kind == RecordKind::UserMessage)
    );
    assert!(!records.iter().any(|record| matches!(
        record.kind,
        RecordKind::TurnStarted | RecordKind::ModelStepStarted | RecordKind::AssistantMessage
    )));
    assert!(manager.rewind_at(source, anchor, false).is_err());
    assert_eq!(
        original.session.timeline(RecordSeq(0))?.records,
        original_records
    );
    assert_eq!(
        manager.switch(source)?.session.state().session_id,
        original.session.state().session_id
    );
    assert_ne!(
        branch.session.state().session_id,
        original.session.state().session_id
    );
    let reply = original_records
        .iter()
        .find(|record| record.kind == RecordKind::AssistantMessage)
        .expect("saved reply")
        .session
        .seq;
    let edited = manager.rewind_edit_reply(source, reply, "user replacement".into())?;
    let edited_number = manager.current().number;
    assert_ne!(edited_number, source);
    assert_eq!(edited.session.state().phase, SessionPhase::Idle);
    assert_eq!(
        edited.session.transcript()?.last_reply(),
        Some("user replacement")
    );
    let edited_records = edited.session.timeline(RecordSeq(0))?.records;
    assert!(
        edited_records
            .iter()
            .any(|record| record.kind == RecordKind::ReplyEdited)
    );
    assert!(!edited_records.iter().any(|record| matches!(
        record.kind,
        RecordKind::TurnStarted
            | RecordKind::ModelStepStarted
            | RecordKind::AssistantMessage
            | RecordKind::ToolCall
            | RecordKind::ToolResult
    )));
    assert!(
        manager
            .rewind_edit_reply(source, reply, "stale source".into())
            .is_err()
    );
    assert_eq!(
        original.session.timeline(RecordSeq(0))?.records,
        original_records
    );
    drop((manager, edited));
    let (mut reopened, _) = open()?;
    assert_eq!(reopened.rewind_source(number)?, Some(source));
    assert_eq!(reopened.rewind_source(edited_number)?, Some(source));
    let edited = reopened.switch(edited_number)?;
    assert_eq!(edited.session.state().phase, SessionPhase::Idle);
    let transcript = edited.session.transcript()?;
    assert!(matches!(&transcript.entries().last().unwrap().item,
        TranscriptItem::Agent { text, state: TextState::Complete, edited_by_user: true }
        if text == "user replacement"));
    Ok(())
}

/// Records the turn and summary of `session` as its client would.
fn record(tape: &crate::session_store::SessionTape, session: &Session) -> Result<()> {
    let mut empty = fixture(100000);
    let (mut log, _) = SessionLog::restore(tape.clone(), &mut empty)?;
    log.claim()?;
    let actions = log.external_actions(session, None, None);
    log.begin_turn(actions, None, false)?;
    let [Message::User { content }, Message::Assistant(answer)] = session.history()? else {
        panic!("one completed turn")
    };
    log.user_message(content, &[])?;
    log.observe(&agentor_core::TurnEvent::StepAccepted(
        agentor_core::AcceptedStep {
            message: answer,
            finish_reason: FinishReason::Stop,
            usage: None,
        },
    ))?;
    log.end_turn(agentor_protocol::ExternalActionStatus::Completed, &[])?;
    log.save_compaction(session.compaction_snapshot().as_ref())?;
    Ok(())
}
