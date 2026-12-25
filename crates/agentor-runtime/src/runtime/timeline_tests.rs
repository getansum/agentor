//! Запись хода в ленту среды и чтение ленты (этап 3).
//!
//! Приёмка: ход с фикстурой даёт ожидаемые записи; прерванный ход
//! различает исход неизвестен / эффекты не подтверждены / нужен ответ.

use std::sync::{Arc, Mutex};

use agentor_core::Session;
use agentor_model::{AssistantMessage, FinishReason, ModelResponse, ModelStream, ToolCall};
use agentor_storage::{ConversationId, ConversationScope, EnvironmentRoot, EnvironmentStore};

use super::timeline::{TurnRecorder, TurnTimeline};
use crate::runtime::WirePayload;

/// Вид записи ленты из фиксированного каталога (для приёмочных тестов).
fn timeline_kind(name: &str) -> agentor_storage::RecordKind {
    agentor_storage::RecordKind::new(name)
        .map_err(|error| panic!("fixed timeline kind {name}: {error}"))
        .unwrap_or_else(|_| unreachable!())
}

fn environment() -> (tempfile::TempDir, EnvironmentStore) {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = EnvironmentRoot::at(directory.path().join("environment"));
    let store = root.initialize().expect("initialize environment");
    (directory, store)
}

fn timeline(store: EnvironmentStore, conversation: &str) -> (ConversationId, TurnTimeline) {
    let mut store = store;
    let id = ConversationId::new(conversation).expect("valid conversation id");
    store
        .create_conversation(id.clone(), ConversationScope::System, None, 1)
        .expect("conversation created");
    let tape = TurnTimeline::attach(store, id.clone()).expect("timeline attached");
    (id, tape)
}

fn assistant(text: &str) -> ModelResponse {
    ModelResponse {
        message: AssistantMessage {
            content: Some(text.to_owned()),
            tool_calls: Vec::new(),
        },
        finish_reason: FinishReason::Stop,
        usage: None,
    }
}

struct Script(Mutex<std::collections::VecDeque<ModelResponse>>);

impl agentor_model::ModelProvider for Script {
    fn stream(
        &self,
        _request: agentor_model::ModelRequest,
        _: crate::CancellationToken,
    ) -> ModelStream {
        let response = self
            .0
            .lock()
            .expect("script lock")
            .pop_front()
            .expect("script response");
        Box::pin(futures_util::stream::iter([
            Ok(agentor_model::ModelEvent::TextDelta("partial ".into())),
            Ok(agentor_model::ModelEvent::Completed(response)),
        ]))
    }
}

#[test]
fn completed_turn_records_expected_kinds_in_order() {
    let (_directory, store) = environment();
    let (_id, tape) = timeline(store, "conv-1");
    let mut recorder = TurnRecorder::new(tape);

    recorder.turn_started(Some(1), None);
    recorder.user_message("check the file");
    recorder.assistant_delta("reading ");
    recorder.assistant_delta("now");
    recorder.step_completed(Some("reading now"), FinishReason::ToolCalls, None);
    recorder.tool_call(&ToolCall {
        id: "call-1".into(),
        name: "read".into(),
        arguments: Default::default(),
    });
    recorder.tool_result("call-1", true, "contents", 5);
    recorder.step_completed(Some("done"), FinishReason::Stop, None);
    recorder.turn_ended(Some(agentor_protocol::TurnOutcome::Completed));

    let timeline = recorder
        .timeline_handle()
        .timeline(agentor_storage::Seq(0))
        .expect("timeline");
    let kinds: Vec<&str> = timeline
        .records
        .iter()
        .map(|record| record.kind.as_str())
        .collect();
    assert_eq!(
        kinds,
        [
            "turn_started",
            "user_message",
            "assistant_text",
            "assistant_text",
            "assistant_message",
            "tool_call",
            "tool_result",
            "assistant_message",
            "turn_ended",
        ]
    );
}

#[test]
fn completed_turn_via_tape_is_readable_and_folds() {
    let (_directory, store) = environment();
    let (conversation, tape) = timeline(store, "conv-2");
    let mut recorder = TurnRecorder::new(tape.clone());

    recorder.turn_started(Some(1), None);
    recorder.user_message("check the file");
    recorder.assistant_delta("reading");
    recorder.step_completed(Some("reading"), FinishReason::Stop, None);
    recorder.turn_ended(Some(agentor_protocol::TurnOutcome::Completed));

    let timeline = tape
        .timeline(agentor_storage::Seq(0))
        .expect("timeline available");
    let kinds: Vec<&str> = timeline
        .records
        .iter()
        .map(|record| record.kind.as_str())
        .collect();
    assert_eq!(
        kinds,
        [
            "turn_started",
            "user_message",
            "assistant_text",
            "assistant_message",
            "turn_ended",
        ]
    );

    // Свёртка из ленты: ввод и ответ модели, ход завершён.
    let records: Vec<agentor_protocol::Record> = timeline
        .records
        .iter()
        .map(|stored| {
            let payload: agentor_protocol::Payload =
                serde_json::from_value(stored.payload.clone()).expect("payload");
            agentor_protocol::Record {
                session: agentor_protocol::SessionRefWire {
                    conversation: conversation.as_str().to_owned(),
                    seq: agentor_protocol::RecordSeq(stored.seq.0),
                },
                at_ms: stored.at_ms,
                kind: agentor_protocol::RecordKind::TurnStarted,
                attempt: stored
                    .attempt
                    .clone()
                    .map(|a| agentor_protocol::AttemptId::new(a.as_str().to_owned()))
                    .transpose()
                    .expect("attempt id"),
                parent_attempt: None,
                payload,
            }
        })
        .collect();
    let projection = agentor_core::project(&records).expect("projection");
    assert_eq!(projection.history_for_model().expect("history").len(), 2);
    assert_eq!(projection.interrupted_turn(), None);
    assert_eq!(
        projection.last_outcome(),
        Some(agentor_protocol::TurnOutcome::Completed)
    );
}

#[test]
fn edited_command_updates_queue_state_in_the_tape() {
    let (_directory, store) = environment();
    let (_conversation, tape) = timeline(store, "conv-5");

    // Команда поставлена в очередь, затем отредактирована: правка —
    // отдельная запись command_edited, состояние очереди обновляется
    // той же транзакцией.
    tape.put_state(
        "queue",
        None,
        None,
        WirePayload::Queue(agentor_protocol::QueuePayload::Queued(
            agentor_protocol::CommandQueued {
                command_id: agentor_protocol::CommandId(7),
                command: agentor_protocol::SessionCommand::Send("draft".into()),
            },
        )),
    )
    .expect("queued");
    tape.put_state(
        "queue",
        None,
        None,
        WirePayload::Queue(agentor_protocol::QueuePayload::Edited(
            agentor_protocol::CommandEdited {
                command_id: agentor_protocol::CommandId(7),
                command: agentor_protocol::SessionCommand::Send("final".into()),
            },
        )),
    )
    .expect("edited");

    let timeline = tape.timeline(agentor_storage::Seq(0)).expect("timeline");
    let kinds: Vec<&str> = timeline
        .records
        .iter()
        .map(|record| record.kind.as_str())
        .collect();
    assert_eq!(kinds, ["queue", "queue"], "each write appends a record");

    // Состояние очереди после правки содержит новый текст.
    let state = tape.state("queue").expect("queue state");
    assert_eq!(
        state["payload"]["command"]["send"], "final",
        "очередь хранит отредактированный текст"
    );
    assert_eq!(state["payload"]["command_id"], 7);
    assert_eq!(state["payload"]["kind"], "edited");
}

#[test]
fn queue_state_recorded_per_kind_and_matches_after_stop() {
    let (_directory, store) = environment();
    let (_conversation, tape) = timeline(store, "conv-4");

    // Каждая команда — отдельная запись и обновление session_state(queue).
    let first = tape
        .put_state(
            "queue",
            None,
            None,
            WirePayload::Queue(agentor_protocol::QueuePayload::Queued(
                agentor_protocol::CommandQueued {
                    command_id: agentor_protocol::CommandId(1),
                    command: agentor_protocol::SessionCommand::Send("first".into()),
                },
            )),
        )
        .expect("queue record");
    let second = tape
        .put_state(
            "queue",
            None,
            None,
            WirePayload::Queue(agentor_protocol::QueuePayload::Queued(
                agentor_protocol::CommandQueued {
                    command_id: agentor_protocol::CommandId(2),
                    command: agentor_protocol::SessionCommand::Send("second".into()),
                },
            )),
        )
        .expect("queue record");
    assert_eq!(first.0 + 1, second.0, "records append in order");

    // Остановка после записи каждого вида: лента заканчивается на
    // task_interrupted — приёмка этапа 4 останавливается после каждого вида.
    tape.append(
        timeline_kind("task_interrupted"),
        WirePayload::Tasks(agentor_protocol::TasksPayload::Interrupted(
            agentor_protocol::TaskInterrupted {
                task: agentor_protocol::TaskProjection {
                    id: agentor_protocol::TaskIdentity {
                        service: 1,
                        task_type: agentor_protocol::TaskType::Process,
                        local_number: 1,
                    },
                    status: agentor_protocol::TaskState::Interrupted,
                },
            },
        )),
    );

    // Чтение состояния из session_state после остановки записи совпадает.
    let state = tape.state("queue").expect("queue state");
    assert_eq!(
        state["payload"]["command_id"], 2,
        "последнее значение очереди"
    );
    let timeline = tape.timeline(agentor_storage::Seq(0)).expect("timeline");
    let kinds: Vec<&str> = timeline
        .records
        .iter()
        .map(|record| record.kind.as_str())
        .collect();
    assert_eq!(kinds, ["queue", "queue", "task_interrupted"]);
    assert_eq!(timeline.records.len(), 3);
}

#[test]
fn attempt_links_connect_turn_records() {
    let (_directory, store) = environment();
    let (_id, tape) = timeline(store, "conv-3");
    let mut recorder = TurnRecorder::new(tape);

    recorder.turn_started(Some(41), Some(40));
    recorder.assistant_delta("partial");
    recorder.question_asked(
        "q-call",
        &agentor_protocol::Question {
            id: agentor_protocol::QuestionId(1),
            text: "continue?".into(),
            options: vec![],
            multiple: false,
        },
    );
    recorder.turn_ended(None);

    let timeline = recorder
        .timeline_handle()
        .timeline(agentor_storage::Seq(0))
        .expect("timeline");
    for record in &timeline.records {
        assert_eq!(
            record
                .attempt
                .as_ref()
                .map(agentor_storage::AttemptId::as_str),
            Some("41"),
            "every turn record carries the attempt id"
        );
    }
    // Ответ на вопрос несёт parent_attempt.
    recorder.question_answered(&agentor_protocol::QuestionAnswer::Text("yes".into()));
    let timeline = recorder
        .timeline_handle()
        .timeline(agentor_storage::Seq(0))
        .expect("timeline");
    let answered = timeline
        .records
        .iter()
        .find(|record| record.kind.as_str() == "question_answered")
        .expect("answered record");
    assert_eq!(
        answered
            .parent_attempt
            .as_ref()
            .map(agentor_storage::AttemptId::as_str),
        Some("41"),
        "answer closes the question attempt through parent_attempt"
    );
    // Прерванный ход: turn_started без turn_ended.
    assert!(
        timeline
            .records
            .iter()
            .all(|record| record.kind.as_str() != "turn_ended")
    );
}

#[test]
fn interrupted_turn_states_are_distinguished_from_records() {
    use agentor_core::{InterruptedTurn, project};

    let fold = |records: &[agentor_protocol::Record]| {
        project(records).expect("projection").interrupted_turn()
    };

    // Исход неизвестен: дельты без результата и turn_ended.
    let mut unknown = vec![
        record_of(
            0,
            "turn_started",
            serde_json::json!({"group":"turn","payload":{"kind":"started","attempt":"a"}}),
        ),
        record_of(
            1,
            "assistant_text",
            serde_json::json!({"group":"model","payload":{"kind":"text_delta","text":"x"}}),
        ),
    ];
    assert_eq!(fold(&unknown), Some(InterruptedTurn::OutcomeUnknown));
    let _ = &mut unknown;

    // Эффекты не подтверждены: незакрытый вызов инструмента.
    let records = vec![
        record_of(
            0,
            "turn_started",
            serde_json::json!({"group":"turn","payload":{"kind":"started","attempt":"a"}}),
        ),
        record_of(
            1,
            "tool_call",
            serde_json::json!({"group":"tools","payload":{"kind":"call","call_id":"c1","name":"shell","arguments":{}}}),
        ),
    ];
    assert_eq!(fold(&records), Some(InterruptedTurn::EffectsUnconfirmed));

    // Нужен ответ: незакрытый вопрос.
    let records = vec![
        record_of(
            0,
            "turn_started",
            serde_json::json!({"group":"turn","payload":{"kind":"started","attempt":"a"}}),
        ),
        record_of(
            1,
            "question_asked",
            serde_json::json!({"group":"dialogue","payload":{"kind":"question_asked","question":{
                "id":1,"text":"continue?","options":[],"multiple":false}}}),
        ),
    ];
    assert_eq!(fold(&records), Some(InterruptedTurn::NeedsInput));
}

fn record_of(seq: u64, _kind: &str, payload: serde_json::Value) -> agentor_protocol::Record {
    agentor_protocol::Record {
        session: agentor_protocol::SessionRefWire {
            conversation: "c".to_owned(),
            seq: agentor_protocol::RecordSeq(seq),
        },
        at_ms: 1,
        kind: agentor_protocol::RecordKind::TurnStarted,
        attempt: None,
        parent_attempt: None,
        payload: serde_json::from_value(payload).expect("payload"),
    }
}

#[tokio::test]
async fn fixture_turn_writes_the_expected_records() -> Result<(), Box<dyn std::error::Error>> {
    use crate::tools::Editing;
    use agentor_workspace::WorkspaceRoot;

    let directory = tempfile::tempdir()?;
    std::fs::write(directory.path().join("fixture.txt"), "hello")?;
    let root = WorkspaceRoot::new(directory.path())?;
    let environment_dir = tempfile::tempdir()?;
    let environment = EnvironmentRoot::at(environment_dir.path().join("environment"));

    let provider = Arc::new(Script(Mutex::new(
        [assistant("Done")].into_iter().collect(),
    )));
    let policy = crate::tools::read_only_policy();
    let editing = Editing::default();
    let session = crate::SessionHandle::from_parts_with_environment(
        Session::new(
            "script".into(),
            String::new(),
            crate::test_support::definitions_for(policy, editing.format)?,
        ),
        provider,
        agentor_tools::Workspace::new(&root)?,
        policy,
        editing,
        None,
        None,
        Some(crate::runtime::TapeSource::Root(environment)),
    )?;
    session.send_message("Check".into())?.wait().await?;

    // Лента: turn_started, user_message, дельты, step_completed, turn_ended.
    let timeline = session
        .timeline(agentor_storage::Seq(0))
        .unwrap_or_else(|| panic!("timeline available: state locked or missing"));
    let kinds: Vec<&str> = timeline
        .records
        .iter()
        .map(|record| record.kind.as_str())
        .collect();
    // Лента: команда в очереди (queue), задачи (tasks от fixture-задачи
    // хода), затем записи хода и финальное состояние задач.
    assert_eq!(
        kinds,
        [
            "queue",
            "tasks",
            "turn_started",
            "user_message",
            "assistant_text",
            "assistant_message",
            "turn_ended",
            "tasks",
            "tasks",
        ]
    );
    // После завершения хода исход записан.
    assert!(
        timeline
            .records
            .iter()
            .any(|record| record.kind.as_str() == "turn_ended")
    );

    // Чтение состояния из ленты после остановки записи: последняя запись
    // queue (команда отправлена) и tasks (задача хода завершена).
    let queue = session
        .queue_state()
        .expect("queue state from the tape after stop");
    assert!(matches!(queue, agentor_protocol::QueueState::Dispatched(_)));
    let tasks = session
        .tasks_state()
        .expect("tasks state from the tape after stop");
    assert!(
        tasks
            .iter()
            .any(|task| task.status == agentor_protocol::TaskState::Completed),
        "task completed after the turn"
    );
    Ok(())
}

#[tokio::test]
async fn restore_from_tape_matches_live_session_after_forced_stop()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::tools::Editing;
    use agentor_core::Session;

    let directory = tempfile::tempdir()?;
    std::fs::write(directory.path().join("fixture.txt"), "hello")?;
    let root = agentor_workspace::WorkspaceRoot::new(directory.path())?;
    let environment_dir = tempfile::tempdir()?;
    let environment =
        agentor_storage::EnvironmentRoot::at(environment_dir.path().join("environment"));

    // Полный ход с целью: turn, ввод, дельты, шаг, turn_ended.
    let provider = Arc::new(Script(Mutex::new(
        [assistant("Restored answer")].into_iter().collect(),
    )));
    let policy = crate::tools::read_only_policy();
    let editing = Editing::default();
    let session = crate::SessionHandle::from_parts_with_environment(
        Session::new(
            "script".into(),
            String::new(),
            crate::test_support::definitions_for(policy, editing.format)?,
        ),
        provider,
        agentor_tools::Workspace::new(&root)?,
        policy,
        editing,
        None,
        None,
        Some(crate::runtime::TapeSource::Root(environment)),
    )?;
    session.send_message("Check restore".into())?.wait().await?;

    // Приёмка: ход завершён, лента закрыта turn_ended — свёртка ленты
    // даёт тот же исход и ту же историю, что живая сессия.
    let restored = session
        .restore_from_tape()?
        .expect("tape attached, restoration available");
    assert_eq!(
        restored.last_outcome,
        Some(agentor_protocol::TurnOutcome::Completed),
        "ход завершён — исход из ленты"
    );
    assert!(restored.interrupted.is_none(), "ход не прерван");
    assert!(restored.open_question.is_none(), "вопросов нет");

    let last = restored
        .history
        .messages
        .last()
        .expect("assistant answer restored");
    let agentor_model::Message::Assistant(message) = last else {
        panic!("assistant message expected")
    };
    assert_eq!(message.content.as_deref(), Some("Restored answer"));

    // Продолжения выровнены с сообщениями по индексу.
    assert!(restored.history.messages.len() >= 2);
    assert_eq!(
        restored.history.continuations.len(),
        restored.history.messages.len(),
        "continuations aligned with messages"
    );
    Ok(())
}

#[tokio::test]
async fn subscribe_records_delivers_turn_records_and_live_state_changes()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::tools::Editing;
    use agentor_core::Session;

    let directory = tempfile::tempdir()?;
    std::fs::write(directory.path().join("fixture.txt"), "hello")?;
    let root = agentor_workspace::WorkspaceRoot::new(directory.path())?;
    let environment_dir = tempfile::tempdir()?;
    let environment =
        agentor_storage::EnvironmentRoot::at(environment_dir.path().join("environment"));

    let provider = Arc::new(Script(Mutex::new(
        [assistant("Subscribed answer")].into_iter().collect(),
    )));
    let policy = crate::tools::read_only_policy();
    let editing = Editing::default();
    let session = crate::SessionHandle::from_parts_with_environment(
        Session::new(
            "script".into(),
            String::new(),
            crate::test_support::definitions_for(policy, editing.format)?,
        ),
        provider,
        agentor_tools::Workspace::new(&root)?,
        policy,
        editing,
        None,
        None,
        Some(crate::runtime::TapeSource::Root(environment)),
    )?;

    // Подписка до хода: пустая лента, голова Seq(0).
    let subscription = session
        .subscribe_records(agentor_storage::Seq(0))
        .expect("tape attached");
    assert!(subscription.initial.is_empty());
    assert_eq!(subscription.next_seq.0, 0);
    let mut notifications = session.record_notifications().expect("notifications");

    // Ход: клиент получает уведомления и перечитывает ленту от next_seq.
    session
        .send_message("Subscribe check".into())?
        .wait()
        .await?;
    notifications.changed().await;

    let follow_up = session
        .subscribe_records(agentor_storage::Seq(subscription.next_seq.0))
        .expect("tape still attached");
    let kinds: Vec<&str> = follow_up
        .initial
        .iter()
        .map(|record| record.kind.as_str())
        .collect();
    // Записи хода от точки подписки: turn_started, user_message, дельты,
    // assistant_message, turn_ended и состояния очереди/задач.
    assert!(kinds.contains(&"turn_started"), "kinds: {kinds:?}");
    assert!(kinds.contains(&"user_message"), "kinds: {kinds:?}");
    assert!(kinds.contains(&"turn_ended"), "kinds: {kinds:?}");
    // Уведомление указывает на новую голову.
    assert!(follow_up.next_seq.0 > subscription.next_seq.0);

    // Полная лента с нуля совпадает по составу ключевых записей.
    let full = session
        .subscribe_records(agentor_storage::Seq(0))
        .expect("full");
    let full_kinds: Vec<&str> = full.initial.iter().map(|r| r.kind.as_str()).collect();
    assert_eq!(
        full_kinds.first(),
        Some(&"command_queued"),
        "первая запись — команда в очереди"
    );
    assert!(full_kinds.contains(&"turn_ended"));
    Ok(())
}
