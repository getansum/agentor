//! Записи сессии на хранилище среды: порядок по `seq`, токен `revision`,
//! `attempt_id`/`parent_attempt_id`, кэш `session_state` и его пересборка
//! (механика `docs/session-event-log.md` этапа 2).

use agentor_storage::{
    AttemptId, ConversationFilter, ConversationId, ConversationScope, EnvironmentRoot,
    EnvironmentStore, NewSessionRecord, NewSessionState, ProjectId, RecordKind, Seq, StateKind,
    WorkspaceId,
};

struct Fixture {
    #[allow(dead_code)]
    directory: tempfile::TempDir,
    root: EnvironmentRoot,
    store: EnvironmentStore,
}

fn initialized() -> Result<Fixture, Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let root = EnvironmentRoot::at(directory.path().join("environment"));
    let mut store = root.initialize()?;
    store.create_project(ProjectId::new("shop")?, "Shop", 1)?;
    Ok(Fixture {
        directory,
        root,
        store,
    })
}

fn conversation(
    store: &mut EnvironmentStore,
    name: &str,
) -> Result<ConversationId, Box<dyn std::error::Error>> {
    let id = ConversationId::new(name)?;
    store.create_conversation(id.clone(), ConversationScope::System, None, 1)?;
    Ok(id)
}

fn message(at_ms: i64, text: &str) -> Result<NewSessionRecord, Box<dyn std::error::Error>> {
    Ok(NewSessionRecord {
        at_ms,
        kind: RecordKind::new("user_message")?,
        attempt: None,
        parent_attempt: None,
        payload: serde_json::json!({"text": text}),
    })
}

#[test]
fn records_are_appended_in_order_with_revision() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = initialized()?;
    let id = conversation(&mut fixture.store, "log")?;

    let first = fixture.store.append_record(&id, 0, message(10, "one")?)?;
    assert_eq!(first.seq, Seq(1));
    let second = fixture.store.append_record(&id, 1, message(20, "two")?)?;
    assert_eq!(second.seq, Seq(2));

    let timeline = fixture.store.timeline(&id, Seq(0))?;
    assert_eq!(timeline.revision, 2);
    assert_eq!(timeline.next_seq, Seq(2));
    assert_eq!(timeline.records.len(), 2);
    assert_eq!(timeline.records[0].payload["text"], "one");

    // Токен конкурентного доступа: устаревшая ревизия отклоняется.
    assert!(matches!(
        fixture.store.append_record(&id, 0, message(30, "stale")?),
        Err(agentor_storage::EnvironmentError::RevisionConflict {
            expected: 0,
            found: 2
        })
    ));
    assert_eq!(fixture.store.session_head(&id)?, (2, Seq(2)));
    Ok(())
}

#[test]
fn timeline_reads_forward_and_backward() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = initialized()?;
    let id = conversation(&mut fixture.store, "paging")?;
    for index in 0..5 {
        fixture
            .store
            .append_record(&id, index, message(100 + index as i64, "m")?)?;
    }

    let forward = fixture.store.timeline(&id, Seq(3))?;
    assert_eq!(
        forward
            .records
            .iter()
            .map(|record| record.seq.0)
            .collect::<Vec<_>>(),
        [4, 5]
    );
    assert_eq!(forward.revision, 5);
    assert_eq!(forward.next_seq, Seq(5));

    let backward = fixture.store.timeline_before(&id, Seq(3), 2)?;
    assert_eq!(
        backward
            .iter()
            .map(|record| record.seq.0)
            .collect::<Vec<_>>(),
        [1, 2]
    );
    let tail = fixture.store.timeline_before(&id, Seq(1), 10)?;
    assert!(tail.is_empty());
    Ok(())
}

#[test]
fn attempt_links_connect_records() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = initialized()?;
    let id = conversation(&mut fixture.store, "attempts")?;
    let attempt = AttemptId::new("turn-1")?;

    fixture.store.append_record(
        &id,
        0,
        NewSessionRecord {
            at_ms: 1,
            kind: RecordKind::new("turn_started")?,
            attempt: Some(attempt.clone()),
            parent_attempt: None,
            payload: serde_json::json!({}),
        },
    )?;
    fixture.store.append_record(
        &id,
        1,
        NewSessionRecord {
            at_ms: 2,
            kind: RecordKind::new("question_asked")?,
            attempt: Some(attempt.clone()),
            parent_attempt: None,
            payload: serde_json::json!({"question": "continue?"}),
        },
    )?;
    // Ответ завершает попытку вопроса через parent_attempt_id.
    fixture.store.append_record(
        &id,
        2,
        NewSessionRecord {
            at_ms: 3,
            kind: RecordKind::new("question_answered")?,
            attempt: Some(AttemptId::new("turn-2")?),
            parent_attempt: Some(attempt.clone()),
            payload: serde_json::json!({"answer": "yes"}),
        },
    )?;

    let timeline = fixture.store.timeline(&id, Seq(0))?;
    let asked: Vec<AttemptId> = timeline
        .records
        .iter()
        .filter(|record| record.kind.as_str() == "question_asked")
        .filter_map(|record| record.attempt.clone())
        .collect();
    let answered: Vec<&AttemptId> = timeline
        .records
        .iter()
        .filter_map(|record| record.parent_attempt.as_ref())
        .collect();
    // Ответ завершил попытку вопроса, поэтому незакрытых вопросов нет.
    assert!(asked.iter().all(|attempt| answered.contains(&attempt)));
    Ok(())
}

#[test]
fn state_updates_cache_and_log_together() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = initialized()?;
    let id = conversation(&mut fixture.store, "state")?;

    fixture.store.put_state(
        &id,
        0,
        NewSessionState {
            at_ms: 1,
            kind: StateKind::new("queue")?,
            attempt: None,
            parent_attempt: None,
            payload: serde_json::json!({"commands": []}),
        },
    )?;
    fixture.store.put_state(
        &id,
        1,
        NewSessionState {
            at_ms: 2,
            kind: StateKind::new("queue")?,
            attempt: None,
            parent_attempt: None,
            payload: serde_json::json!({"commands": ["run"]}),
        },
    )?;

    let state = fixture.store.state(&id)?;
    assert_eq!(state.len(), 1);
    assert_eq!(state[0].kind.as_str(), "queue");
    assert_eq!(state[0].seq, Seq(2));
    assert_eq!(state[0].payload["commands"][0], "run");

    // Запись состояния видна и в ленте.
    let timeline = fixture.store.timeline(&id, Seq(0))?;
    assert_eq!(timeline.records.len(), 2);
    assert_eq!(timeline.revision, 2);

    assert!(matches!(
        fixture.store.put_state(
            &id,
            0,
            NewSessionState {
                at_ms: 3,
                kind: StateKind::new("queue")?,
                attempt: None,
                parent_attempt: None,
                payload: serde_json::json!({})
            }
        ),
        Err(agentor_storage::EnvironmentError::RevisionConflict { .. })
    ));
    Ok(())
}

#[test]
fn state_cache_rebuilds_from_records() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = initialized()?;
    let id = conversation(&mut fixture.store, "rebuild")?;
    fixture.store.put_state(
        &id,
        0,
        NewSessionState {
            at_ms: 1,
            kind: StateKind::new("tasks")?,
            attempt: None,
            parent_attempt: None,
            payload: serde_json::json!({"items": ["a"]}),
        },
    )?;
    fixture.store.append_record(&id, 1, message(2, "hello")?)?;
    fixture.store.put_state(
        &id,
        2,
        NewSessionState {
            at_ms: 3,
            kind: StateKind::new("tasks")?,
            attempt: None,
            parent_attempt: None,
            payload: serde_json::json!({"items": ["a", "b"]}),
        },
    )?;

    // Кэш восстановим из записей: та же лента даёт то же состояние.
    fixture
        .store
        .rebuild_state(&id, &[StateKind::new("tasks")?])?;
    let state = fixture.store.state(&id)?;
    assert_eq!(state.len(), 1);
    assert_eq!(state[0].seq, Seq(3));
    assert_eq!(state[0].payload["items"][1], "b");
    assert_eq!(fixture.store.timeline(&id, Seq(0))?.records.len(), 3);
    Ok(())
}

#[test]
fn records_require_an_existing_conversation() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = initialized()?;
    let ghost = ConversationId::new("ghost")?;
    fixture.store.create_conversation(
        ConversationId::new("real")?,
        ConversationScope::System,
        None,
        1,
    )?;
    let real = ConversationId::new("real")?;

    assert!(matches!(
        fixture.store.append_record(&ghost, 0, message(1, "x")?),
        Err(agentor_storage::EnvironmentError::UnknownConversation { .. })
    ));
    assert!(matches!(
        fixture.store.append_record(&real, 7, message(1, "x")?),
        Err(agentor_storage::EnvironmentError::RevisionConflict {
            expected: 7,
            found: 0
        })
    ));
    assert!(matches!(
        fixture.store.session_head(&ghost),
        Err(agentor_storage::EnvironmentError::Sqlite(
            rusqlite::Error::QueryReturnedNoRows
        ))
    ));
    Ok(())
}

#[test]
fn payload_must_be_a_json_object() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = initialized()?;
    let id = conversation(&mut fixture.store, "payload")?;
    let record = NewSessionRecord {
        at_ms: 1,
        kind: RecordKind::new("user_message")?,
        attempt: None,
        parent_attempt: None,
        payload: serde_json::json!("just a string"),
    };
    match fixture.store.append_record(&id, 0, record) {
        Err(agentor_storage::EnvironmentError::RecordPayloadNotObject) => {}
        other => panic!("expected RecordPayloadNotObject, got {other:?}"),
    }
    Ok(())
}

#[test]
fn sessions_of_different_conversations_are_independent() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = initialized()?;
    let alpha = conversation(&mut fixture.store, "alpha")?;
    let beta = conversation(&mut fixture.store, "beta")?;
    fixture.store.append_record(&alpha, 0, message(1, "a1")?)?;
    fixture.store.append_record(&alpha, 1, message(2, "a2")?)?;
    fixture.store.append_record(&beta, 0, message(3, "b1")?)?;

    assert_eq!(fixture.store.session_head(&alpha)?, (2, Seq(2)));
    assert_eq!(fixture.store.session_head(&beta)?, (1, Seq(1)));
    assert_eq!(
        fixture.store.conversations(ConversationFilter::All)?.len(),
        2
    );
    Ok(())
}

#[test]
fn attempt_and_kind_names_are_validated() {
    assert!(AttemptId::new("turn 1").is_err());
    assert!(AttemptId::new("").is_err());
    assert!(RecordKind::new("turn;drop").is_err());
    assert!(StateKind::new("очередь").is_err());
    assert!(matches!(
        AttemptId::new("turn-1").map(|id| id.as_str().to_owned()),
        Ok(name) if name == "turn-1"
    ));
}

#[test]
fn workspace_conversation_takes_records_too() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixture = initialized()?;
    let shop = ProjectId::new("shop")?;
    let path = fixture.root.as_path().join("backend");
    std::fs::create_dir_all(&path)?;
    fixture
        .store
        .register_workspace(&shop, WorkspaceId::new("backend")?, &path, 2)?;
    let id = ConversationId::new("ws-session")?;
    fixture.store.create_conversation(
        id.clone(),
        ConversationScope::Workspace {
            workspace: WorkspaceId::new("backend")?,
            git: agentor_storage::GitContext::None,
        },
        None,
        3,
    )?;
    fixture
        .store
        .append_record(&id, 0, message(4, "in workspace")?)?;
    let timeline = fixture.store.timeline(&id, Seq(0))?;
    assert_eq!(timeline.records[0].payload["text"], "in workspace");
    Ok(())
}
