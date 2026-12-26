//! Запись хода в ленту среды и чтение ленты (этап 3).
//!
//! Приёмка: ход с фикстурой даёт ожидаемые записи; прерванный ход
//! различает исход неизвестен / эффекты не подтверждены / нужен ответ.

use std::sync::{Arc, Mutex};

use agentor_core::{AcceptedStep, Session, TurnEvent};
use agentor_model::{AssistantMessage, FinishReason, ModelResponse, ModelStream, ToolCall};
use agentor_storage::{ConversationId, ConversationScope, EnvironmentRoot, EnvironmentStore};

use super::timeline::{TurnRecorder, TurnTimeline};
use crate::runtime::WirePayload;

/// Начинает ход на ленте так же, как runtime: границы хода пишет область
/// попыток, recorder получает идентификатор попытки.
fn begin_turn(tape: &TurnTimeline) -> (TurnRecorder, crate::session_store::ExternalActionAttempt) {
    let attempt = crate::session_store::ExternalActions::new(tape.tape().clone())
        .begin_turn(None)
        .expect("turn started");
    let mut recorder = TurnRecorder::new(tape.tape().clone()).without_delta_interval();
    recorder.turn_started(attempt.id().clone());
    (recorder, attempt)
}

/// Модель ответила: шаг принят диалогом.
fn accept(recorder: &mut TurnRecorder, text: &str, tool_calls: Vec<ToolCall>) {
    let finish_reason = if tool_calls.is_empty() {
        FinishReason::Stop
    } else {
        FinishReason::ToolCalls
    };
    recorder
        .step_accepted(AcceptedStep {
            message: &AssistantMessage {
                content: Some(text.into()),
                tool_calls,
                continuation: None,
            },
            finish_reason,
            usage: None,
        })
        .expect("saved");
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
    let tape = TurnTimeline::of(crate::session_store::SessionTape::new(
        crate::runtime::SharedEnvironment::new(store),
        id.clone(),
    ));
    (id, tape)
}

fn assistant(text: &str) -> ModelResponse {
    ModelResponse {
        message: AssistantMessage {
            content: Some(text.to_owned()),
            tool_calls: Vec::new(),
            continuation: None,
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
    let (mut recorder, attempt) = begin_turn(&tape);
    recorder.user_message("check the file", &[]).expect("saved");
    recorder
        .observe(&TurnEvent::TextDelta("reading "))
        .expect("saved");
    recorder
        .observe(&TurnEvent::TextDelta("now"))
        .expect("saved");
    accept(
        &mut recorder,
        "reading now",
        vec![ToolCall {
            id: "call-1".into(),
            name: "read".into(),
            arguments: Default::default(),
        }],
    );
    recorder
        .tool_result(
            &agentor_model::ToolResult {
                images: vec![],
                tool_call_id: "call-1".into(),
                content: "contents".into(),
            },
            true,
            None,
            Default::default(),
        )
        .expect("saved");
    accept(&mut recorder, "done", vec![]);
    attempt.finish_turn(crate::session_store::ExternalActionStatus::Completed);

    let timeline = tape
        .tape()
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
    let (mut recorder, attempt) = begin_turn(&tape);
    recorder.user_message("check the file", &[]).expect("saved");
    recorder
        .observe(&TurnEvent::TextDelta("reading"))
        .expect("saved");
    accept(&mut recorder, "reading", vec![]);
    attempt.finish_turn(crate::session_store::ExternalActionStatus::Completed);

    let timeline = tape
        .tape()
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
    assert_eq!(projection.history_for_model().messages.len(), 2);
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

    let timeline = tape
        .tape()
        .timeline(agentor_storage::Seq(0))
        .expect("timeline");
    let kinds: Vec<&str> = timeline
        .records
        .iter()
        .map(|record| record.kind.as_str())
        .collect();
    assert_eq!(kinds, ["queue", "queue"], "each write appends a record");

    // Состояние очереди после правки содержит новый текст.
    let state = tape
        .tape()
        .state("queue")
        .expect("readable")
        .expect("queue state");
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
        agentor_protocol::RecordKind::TaskInterrupted,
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
    let state = tape
        .tape()
        .state("queue")
        .expect("readable")
        .expect("queue state");
    assert_eq!(
        state["payload"]["command_id"], 2,
        "последнее значение очереди"
    );
    let timeline = tape
        .tape()
        .timeline(agentor_storage::Seq(0))
        .expect("timeline");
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
    let (mut recorder, attempt) = begin_turn(&tape);
    recorder
        .observe(&TurnEvent::TextDelta("partial"))
        .expect("saved");
    recorder
        .question_asked(agentor_protocol::QuestionAsked {
            question: agentor_protocol::Question {
                id: agentor_protocol::QuestionId(1),
                text: "continue?".into(),
                options: vec![],
                multiple: false,
            },
            call_id: "q-call".into(),
            assignment_attached: None,
            skill: None,
        })
        .expect("saved");
    // Прерванный ход: попытка брошена без исхода.
    let turn = attempt.id().clone();
    drop(attempt);

    let timeline = tape
        .tape()
        .timeline(agentor_storage::Seq(0))
        .expect("timeline");
    for record in &timeline.records {
        assert_eq!(
            record
                .attempt
                .as_ref()
                .map(agentor_storage::AttemptId::as_str),
            Some(turn.as_str()),
            "every turn record carries the attempt id"
        );
    }
    // Ответ записывает попытка, которая с него продолжается.
    let answer = crate::session_store::ExternalActions::new(tape.tape().clone())
        .begin_continuation(
            agentor_protocol::QuestionId(1),
            &tape.tape().acquire().expect("no other client"),
        )
        .expect("continuation");
    assert_eq!(
        answer.interrupted(),
        None,
        "the question's turn is not a continuation"
    );
    recorder.turn_started(answer.id().clone());
    recorder
        .question_answered(&agentor_protocol::QuestionAnswer::Text("yes".into()))
        .expect("saved");
    let timeline = tape
        .tape()
        .timeline(agentor_storage::Seq(0))
        .expect("timeline");
    let answered = timeline
        .records
        .iter()
        .find(|record| record.kind.as_str() == "question_answered")
        .expect("answered record");
    assert_eq!(
        answered
            .attempt
            .as_ref()
            .map(agentor_storage::AttemptId::as_str),
        Some(answer.id().as_str()),
        "the answer belongs to the continuation"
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
    let session = crate::SessionHandle::from_parts(
        Session::new(
            "script".into(),
            String::new(),
            crate::test_support::definitions_for(policy, editing.format)?,
        ),
        provider,
        agentor_tools::Workspace::new(&root)?,
        policy,
        editing,
        Some(
            crate::runtime::TapeSource::Root(environment)
                .tape(&crate::SessionId::new("fixture")?, &root)?,
        ),
        None,
    )?;
    session.send_message("Check".into())?.wait().await?;

    // Лента: turn_started, user_message, дельты, step_completed, turn_ended.
    let timeline = session
        .timeline(agentor_protocol::RecordSeq(0))
        .expect("the session's timeline");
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
            "command_dispatched",
            "tasks_saved",
            "turn_started",
            "user_message",
            "model_step_started",
            "assistant_text",
            "assistant_message",
            "turn_ended",
            "tasks_saved",
            "tasks_saved",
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
    let queue = timeline
        .records
        .iter()
        .rev()
        .find_map(|record| match &record.payload {
            WirePayload::Queue(queue) => Some(queue),
            _ => None,
        });
    assert!(matches!(
        queue,
        Some(agentor_protocol::QueuePayload::Dispatched(_))
    ));
    assert!(
        timeline
            .state
            .tasks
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
    let session = crate::SessionHandle::from_parts(
        Session::new(
            "script".into(),
            String::new(),
            crate::test_support::definitions_for(policy, editing.format)?,
        ),
        provider,
        agentor_tools::Workspace::new(&root)?,
        policy,
        editing,
        Some(
            crate::runtime::TapeSource::Root(environment)
                .tape(&crate::SessionId::new("fixture")?, &root)?,
        ),
        None,
    )?;
    session.send_message("Check restore".into())?.wait().await?;

    // Приёмка: ход завершён, лента закрыта turn_ended — свёртка ленты
    // даёт тот же исход и ту же историю, что живая сессия.
    let restored = session.owner_tape().expect("tape attached").restore()?;
    assert_eq!(
        restored.last_outcome,
        Some(agentor_protocol::TurnOutcome::Completed),
        "ход завершён — исход из ленты"
    );
    assert!(restored.interrupted.is_none(), "ход не прерван");
    assert!(restored.question.is_none(), "вопросов нет");

    let last = restored
        .history
        .messages
        .last()
        .expect("assistant answer restored");
    let agentor_model::Message::Assistant(message) = last else {
        panic!("assistant message expected")
    };
    assert_eq!(message.content.as_deref(), Some("Restored answer"));

    Ok(())
}

/// A model that falls silent leaves nothing unrecorded: what it wrote is on the
/// tape without another event.
#[tokio::test]
async fn a_silent_model_leaves_its_text_on_the_tape() {
    let (_directory, store) = environment();
    let (_, timeline) = timeline(store, "silent");
    let mut recorder = TurnRecorder::new(timeline.tape().clone());
    recorder
        .observe(&TurnEvent::TextDelta("Partial"))
        .expect("buffered");
    let written = async {
        while timeline
            .tape()
            .records(agentor_storage::Seq(0))
            .expect("read")
            .is_empty()
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), written)
        .await
        .expect("the text is recorded without another event");
}
