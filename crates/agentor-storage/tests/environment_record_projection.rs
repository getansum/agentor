//! Совместная приёмка storage → projection: записи ленты пишутся через
//! [`EnvironmentStore`] (session_records/session_state, seq + revision),
//! читаются через `timeline` и сворачиваются в историю модели
//! [`agentor_core::project`] на одних и тех же данных.

use agentor_core::{InterruptedTurn, project};
use agentor_protocol::{
    AttemptId, DialoguePayload, ModelPayload, Payload, Record, RecordKind, RecordSeq,
    SessionRefWire, TextDelta, ToolCallRecord, ToolResultContent, ToolResultRecord, ToolsPayload,
    TurnEnded, TurnOutcome as WireTurnOutcome, TurnPayload, TurnStarted, UserMessage,
};
use agentor_storage::{
    AttemptId as StorageAttemptId, ConversationId, ConversationScope, EnvironmentRoot,
    NewSessionRecord, ProjectId, RecordKind as StorageRecordKind, Seq,
};

fn wire_record(conversation: &str, seq: RecordSeq, payload: Payload) -> Record {
    let kind = match &payload {
        Payload::Turn(TurnPayload::Started(_)) => RecordKind::TurnStarted,
        Payload::Turn(TurnPayload::Ended(_)) => RecordKind::TurnEnded,
        Payload::Dialogue(DialoguePayload::UserMessage(_)) => RecordKind::UserMessage,
        Payload::Model(ModelPayload::TextDelta(_)) => RecordKind::AssistantText,
        Payload::Model(ModelPayload::StepCompleted(_)) => RecordKind::AssistantMessage,
        Payload::Tools(ToolsPayload::Call(_)) => RecordKind::ToolCall,
        Payload::Tools(ToolsPayload::Result(_)) => RecordKind::ToolResult,
        _ => unreachable!("the fixture covers turn, dialogue, model and tool payloads"),
    };
    Record {
        session: SessionRefWire {
            conversation: conversation.to_owned(),
            seq,
        },
        at_ms: seq.0 as i64,
        kind,
        attempt: None,
        parent_attempt: None,
        payload,
    }
}

fn payload_value(payload: &Payload) -> serde_json::Value {
    serde_json::to_value(payload)
        .map_err(|error| panic!("payload serializes: {error}"))
        .unwrap_or(serde_json::Value::Null)
}

fn new_record(
    kind: &StorageRecordKind,
    attempt: Option<StorageAttemptId>,
    payload: serde_json::Value,
) -> NewSessionRecord {
    NewSessionRecord {
        at_ms: 1,
        kind: kind.clone(),
        attempt,
        parent_attempt: None,
        payload,
    }
}

#[test]
fn timeline_records_fold_into_model_history() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let root = EnvironmentRoot::at(directory.path().join("environment"));
    let mut store = root.initialize()?;
    store.create_project(ProjectId::new("shop")?, "Shop", 1)?;
    let id = ConversationId::new("conv-1")?;
    store.create_conversation(id.clone(), ConversationScope::System, None, 1)?;

    // Один и тот же сценарий в обеих системах типов: protocol-записи для
    // проекции и storage-записи для ленты.
    let wire = [
        wire_record(
            "conv-1",
            RecordSeq(1),
            Payload::Dialogue(DialoguePayload::UserMessage(UserMessage {
                text: "check".to_owned(),
                images: Vec::new(),
            })),
        ),
        wire_record(
            "conv-1",
            RecordSeq(2),
            Payload::Turn(TurnPayload::Started(TurnStarted::new(AttemptId::new(
                "turn-1",
            )?))),
        ),
        wire_record(
            "conv-1",
            RecordSeq(3),
            Payload::Model(ModelPayload::TextDelta(TextDelta {
                text: "reading".to_owned(),
            })),
        ),
        wire_record(
            "conv-1",
            RecordSeq(4),
            Payload::Tools(ToolsPayload::Call(ToolCallRecord {
                call_id: "call-1".to_owned(),
                name: "read".to_owned(),
                arguments: serde_json::json!({"path": "src/lib.rs"}),
            })),
        ),
        wire_record(
            "conv-1",
            RecordSeq(5),
            Payload::Tools(ToolsPayload::Result(ToolResultRecord {
                images: Vec::new(),
                call_id: "call-1".to_owned(),
                ok: true,
                content: ToolResultContent::Text {
                    text: "contents".to_owned(),
                },
                summary: None,
                diff: None,
                duration_ms: Some(9),
            })),
        ),
    ];

    let user = StorageRecordKind::new("user_message")?;
    store.append_record(
        &id,
        0,
        new_record(&user, None, payload_value(&wire[0].payload)),
    )?;
    let turn = StorageRecordKind::new("turn_started")?;
    store.append_record(
        &id,
        1,
        new_record(
            &turn,
            Some(StorageAttemptId::new("turn-1")?),
            payload_value(&wire[1].payload),
        ),
    )?;
    let text = StorageRecordKind::new("assistant_text")?;
    store.append_record(
        &id,
        2,
        new_record(&text, None, payload_value(&wire[2].payload)),
    )?;
    let call = StorageRecordKind::new("tool_call")?;
    store.append_record(
        &id,
        3,
        new_record(&call, None, payload_value(&wire[3].payload)),
    )?;
    let result = StorageRecordKind::new("tool_result")?;
    store.append_record(
        &id,
        4,
        new_record(&result, None, payload_value(&wire[4].payload)),
    )?;

    // Лента из хранилища и protocol-записи сворачиваются одинаково.
    let timeline = store.timeline(&id, Seq(0))?;
    assert_eq!(timeline.records.len(), 5);
    assert_eq!(timeline.revision, 5);

    let from_storage: Vec<Record> = timeline
        .records
        .iter()
        .map(|stored| -> Result<Record, Box<dyn std::error::Error>> {
            let payload: Payload = serde_json::from_value(stored.payload.clone())?;
            Ok(Record {
                session: SessionRefWire {
                    conversation: "conv-1".to_owned(),
                    seq: RecordSeq(stored.seq.0),
                },
                at_ms: stored.at_ms,
                // Виды хранятся строками; для проекции совпадение вида
                // не требуется — payload группа определяет разбор.
                kind: RecordKind::TurnStarted,
                attempt: stored
                    .attempt
                    .clone()
                    .map(|attempt| AttemptId::new(attempt.as_str().to_owned()))
                    .transpose()?,
                parent_attempt: None,
                payload,
            })
        })
        .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
    let folded = project(&from_storage)?;
    let history = folded.history_for_model().messages;
    // Пакет вызов/результат закрыт и вошёл в историю; ход остался открыт
    // без turn_ended: исход неизвестен.
    assert_eq!(history.len(), 3);
    assert_eq!(
        folded.interrupted_turn(),
        Some(InterruptedTurn::OutcomeUnknown)
    );

    // Полный сценарий с результатом шага: история и исход хода совпадают.
    let mut complete = from_storage.clone();
    complete.push(wire_record(
        "conv-1",
        RecordSeq(6),
        Payload::Model(ModelPayload::StepCompleted(
            agentor_protocol::StepCompleted {
                text: None,
                finish_reason: agentor_protocol::FinishReason::Stop,
                usage: None,
                model: None,
            },
        )),
    ));
    complete.push(wire_record(
        "conv-1",
        RecordSeq(7),
        Payload::Turn(TurnPayload::Ended(TurnEnded {
            outcome: WireTurnOutcome::Completed,
        })),
    ));
    let folded = project(&complete)?;
    let history = folded.history_for_model().messages;
    // Каждый принятый шаг — сообщение истории, даже без текста: живая
    // сессия хранит его так же, и позиции продолжений провайдера совпадают.
    assert_eq!(history.len(), 4);
    assert!(matches!(
        history.last(),
        Some(agentor_model::Message::Assistant(message)) if message.content.is_none()
    ));
    assert_eq!(folded.interrupted_turn(), None);
    assert_eq!(
        folded.last_outcome(),
        Some(agentor_protocol::TurnOutcome::Completed)
    );

    // Кэш состояния перестраивается из записей на тех же данных.
    let tasks = agentor_storage::StateKind::new("queue")?;
    store.put_state(
        &id,
        5,
        agentor_storage::NewSessionState {
            at_ms: 6,
            kind: tasks.clone(),
            attempt: None,
            parent_attempt: None,
            payload: serde_json::json!({"commands": []}),
        },
    )?;
    store.rebuild_state(&id, &[tasks])?;
    let state = store.state(&id)?;
    assert_eq!(state.len(), 1);
    assert_eq!(state[0].kind.as_str(), "queue");
    Ok(())
}
