use agentor_model::CancellationToken;
use std::{path::Path, sync::Mutex};

use super::*;
use crate::{
    BootstrapOptions,
    application::{JournalOptions, SessionServices},
    interactive::InteractiveSessions,
    journal::Journal,
    read_only_policy,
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
                            && request.generation.max_output_tokens == Some(1024)
                        {
                            "я".repeat(4097)
                        } else {
                            "Summary".into()
                        },
                    ),
                    tool_calls: vec![],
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
        assert_eq!(session.compaction_snapshot().unwrap().covered_turns, 2);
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
    assert_eq!(session.compaction_snapshot().unwrap().covered_turns, 1);
    Ok(())
}

#[test]
fn catalog_conflict_rolls_back_the_summary_and_stale_history_blocks_selection() -> Result<()> {
    use agentor_storage::SessionPayload;
    let dir = tempfile::tempdir()?;
    let mut store = SessionStore::open(dir.path().join("catalog.sqlite"))?;
    let mut current = store.register_session("workspace", None)?;
    let mut stale = current.clone();
    let before = SessionPayload {
        version: 1,
        bytes: vec![1],
    };
    let after = SessionPayload {
        version: 1,
        bytes: vec![2],
    };
    store.save(&current.id, &before)?;
    current.title = "edited".into();
    store.update_session("workspace", &mut current, false)?;
    assert!(
        store
            .switch_model("workspace", &mut stale, Some(&before), Some(&after))
            .is_err()
    );
    assert_eq!(store.load(&current.id)?, Some(before.clone()));
    store.save(&current.id, &after)?;
    current.settings = "new model".into();
    assert!(
        store
            .switch_model("workspace", &mut current, Some(&before), None)
            .is_err()
    );
    assert_ne!(store.catalog("workspace")?[0].settings, current.settings);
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
    let database = root.join("sessions.sqlite");
    let mut journal = Journal::open(
        database.clone(),
        "first",
        agentor_workspace::WorkspaceRoot::new(root)?,
    )?;
    let mut seed = fixture(100000);
    seed.restore_history(vec![
        Message::User {
            content: "task".into(),
        },
        Message::Assistant(AssistantMessage {
            content: Some("detail".into()),
            tool_calls: vec![],
        }),
    ])?;
    seed.restore_compaction(CompactionSnapshot {
        covered_turns: 1,
        summary: "brief".into(),
    })?;
    journal.save(&seed)?;
    let (mut manager, old) = InteractiveSessions::open(
        BootstrapOptions {
            directory: root,
            home: None,
            config_path: Some(Path::new("config.toml")),
            profile: None,
            policy: read_only_policy(),
            environment: None,
        },
        SessionServices {
            journal: Some(JournalOptions {
                database,
                id: "first".into(),
            }),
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
    journal.restore(&mut reopened)?;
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
    let database = root.join("sessions.sqlite");
    let (manager, configured) = InteractiveSessions::open(
        BootstrapOptions {
            directory: root,
            home: None,
            config_path: Some(Path::new("config.toml")),
            profile: None,
            policy: read_only_policy(),
            environment: None,
        },
        SessionServices {
            journal: Some(JournalOptions {
                database: database.clone(),
                id: "first".into(),
            }),
            ..Default::default()
        },
        None,
    )?;
    let workspace = configured.workspace.root().to_str().unwrap();
    let session = manager.open_sessions().remove(0);
    session.set_goal("  Improve the desktop activity panel  ")?;
    let mut store = SessionStore::open(&database)?;
    let catalog = store.catalog(workspace)?;
    assert_eq!(catalog.len(), 1, "catalog after user goal: {catalog:?}");
    assert_eq!(
        store
            .catalog(workspace)?
            .first()
            .map(|entry| entry.title.as_str()),
        Some("Improve the desktop activity panel")
    );
    let mut entry = store.catalog(workspace)?.remove(0);
    entry.title = "My session".into();
    store.rename_session(workspace, &mut entry)?;
    session.set_goal("A model may not replace this title")?;
    assert_eq!(
        store
            .catalog(workspace)?
            .first()
            .map(|entry| entry.title.as_str()),
        Some("My session")
    );
    Ok(())
}
