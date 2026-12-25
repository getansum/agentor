//! Свёртка записей ленты в историю модели и состояние хода
//! (docs/session-event-log.md, этап 1).
//!
//! Приёмка: незакрытый вызов инструмента не входит в историю; история
//! совпадает для живого диалога и восстановленного; прерванный ход
//! различает исход/эффекты/вопрос.

use agentor_model::Message;
use agentor_protocol::{
    AttemptId, DialoguePayload, FinishReason as WireFinishReason, ModelPayload, Payload, Question,
    QuestionAsked, QuestionOption, Record, RecordKind, RecordSeq, SessionRefWire, StepCompleted,
    TokenUsageWire, ToolCallRecord, ToolResultContent, ToolResultRecord, ToolsPayload, TurnEnded,
    TurnOutcome, TurnPayload, TurnStarted, UserMessage,
};
use serde_json::json;

use super::projection::{DialogueProjection, InterruptedTurn, ProjectionError, project};

const CONVERSATION: &str = "conv-1";

fn attempt(id: &str) -> AttemptId {
    AttemptId::new(id).expect("valid attempt id")
}

fn record(at_ms: i64, payload: Payload) -> Record {
    let kind = match &payload {
        Payload::Turn(TurnPayload::Started(_)) => RecordKind::TurnStarted,
        Payload::Turn(TurnPayload::Ended(_)) => RecordKind::TurnEnded,
        Payload::Dialogue(DialoguePayload::UserMessage(_)) => RecordKind::UserMessage,
        Payload::Dialogue(DialoguePayload::SteeringAdmitted(_)) => RecordKind::SteeringAdmitted,
        Payload::Dialogue(DialoguePayload::QuestionAsked(_)) => RecordKind::QuestionAsked,
        Payload::Dialogue(DialoguePayload::QuestionAnswered(_)) => RecordKind::QuestionAnswered,
        Payload::Model(ModelPayload::TextDelta(_)) => RecordKind::AssistantText,
        Payload::Model(ModelPayload::ReasoningDelta(_)) => RecordKind::AssistantReasoning,
        Payload::Model(ModelPayload::StepCompleted(_)) => RecordKind::AssistantMessage,
        Payload::Tools(ToolsPayload::Call(_)) => RecordKind::ToolCall,
        Payload::Tools(ToolsPayload::Result(_)) => RecordKind::ToolResult,
        _ => unreachable!("test records cover dialogue payloads only"),
    };
    Record {
        session: SessionRefWire {
            conversation: CONVERSATION.to_owned(),
            seq: RecordSeq(at_ms as u64),
        },
        at_ms,
        kind,
        attempt: None,
        parent_attempt: None,
        payload,
    }
}

fn turn_started() -> Payload {
    Payload::Turn(TurnPayload::Started(TurnStarted {
        attempt: attempt("turn-1"),
        parent_attempt: None,
    }))
}

fn turn_ended(outcome: TurnOutcome) -> Payload {
    Payload::Turn(TurnPayload::Ended(TurnEnded { outcome }))
}

fn user_message(text: &str) -> Payload {
    Payload::Dialogue(DialoguePayload::UserMessage(UserMessage {
        text: text.to_owned(),
        images: Vec::new(),
    }))
}

fn text_delta(text: &str) -> Payload {
    Payload::Model(ModelPayload::TextDelta(agentor_protocol::TextDelta {
        text: text.to_owned(),
    }))
}

fn step_completed(text: Option<&str>, reason: WireFinishReason) -> Payload {
    Payload::Model(ModelPayload::StepCompleted(StepCompleted {
        text: text.map(str::to_owned),
        finish_reason: reason,
        usage: Some(TokenUsageWire {
            input_tokens: Some(120),
            ..TokenUsageWire::default()
        }),
        model: Some("fixture-model".to_owned()),
    }))
}

fn tool_call(name: &str, call_id: &str) -> Payload {
    Payload::Tools(ToolsPayload::Call(ToolCallRecord {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        arguments: json!({"path": "src/lib.rs"}),
    }))
}

fn tool_result(call_id: &str, text: &str) -> Payload {
    Payload::Tools(ToolsPayload::Result(ToolResultRecord {
        call_id: call_id.to_owned(),
        ok: true,
        content: ToolResultContent::Text {
            text: text.to_owned(),
        },
        summary: None,
        duration_ms: Some(12),
    }))
}

fn question(text: &str) -> Payload {
    Payload::Dialogue(DialoguePayload::QuestionAsked(QuestionAsked {
        call_id: "question-call".to_owned(),
        question: Question {
            id: agentor_protocol::QuestionId(7),
            text: text.to_owned(),
            options: vec![QuestionOption {
                id: "yes".to_owned(),
                label: "Yes".to_owned(),
            }],
            multiple: false,
        },
    }))
}

#[test]
fn complete_dialogue_folds_into_model_history() {
    let records = [
        record(1, user_message("check the file")),
        record(2, turn_started()),
        record(3, text_delta("reading ")),
        record(4, text_delta("now")),
        record(
            5,
            step_completed(Some("reading now"), WireFinishReason::ToolCalls),
        ),
        record(6, tool_call("read", "call-1")),
        record(7, tool_result("call-1", "file contents")),
        record(8, text_delta("done")),
        record(8, step_completed(None, WireFinishReason::Stop)),
        record(9, turn_ended(TurnOutcome::Completed)),
    ];
    let projection = project(&records).expect("projection");
    let history = projection.history_for_model().expect("history");
    assert_eq!(history.len(), 4);
    assert!(matches!(&history[0], Message::User { content } if content == "check the file"));
    assert!(
        matches!(&history[1], Message::Assistant(a) if a.content.as_deref() == Some("reading now"))
    );
    let Message::Assistant(assistant) = &history[1] else {
        panic!("assistant expected")
    };
    assert_eq!(assistant.tool_calls.len(), 1);
    assert_eq!(assistant.tool_calls[0].id, "call-1");
    let Message::Tool(result) = &history[2] else {
        panic!("tool result expected")
    };
    assert_eq!(result.tool_call_id, "call-1");
    assert_eq!(result.content, "file contents");
    assert!(
        matches!(&history[3], Message::Assistant(a) if a.content.as_deref() == Some("done") || a.content.is_none())
    );
    assert_eq!(projection.last_outcome(), Some(TurnOutcome::Completed));
    assert_eq!(projection.open_turn(), None);
    assert_eq!(projection.interrupted_turn(), None);
}

#[test]
fn an_unanswered_tool_call_never_reaches_the_model_history() {
    let records = [
        record(1, user_message("check")),
        record(2, tool_call("read", "call-1")),
        record(3, tool_result("call-1", "contents")),
        record(4, tool_call("read", "call-2")),
        // Нет результата для call-2.
    ];
    let projection = project(&records).expect("projection");
    let history = projection.history_for_model().expect("history");

    // Вызовы записаны подряд без явного завершения шага: незакрытый шаг
    // cut-ает всё после последнего пользовательского ввода.
    let committed: Vec<_> = history.iter().map(message_shape).collect();
    assert_eq!(committed, ["user"]);

    // Вызов остаётся незакрытым в состоянии хода.
    let pending: Vec<_> = projection
        .pending_calls()
        .map(|call| call.id.as_str())
        .collect();
    assert_eq!(pending, ["call-2"]);
}

#[test]
fn partially_answered_batch_keeps_only_the_prefix() {
    let records = [
        record(1, user_message("batch")),
        record(2, tool_call("read", "a")),
        record(3, tool_call("grep", "b")),
        record(4, tool_result("a", "first")),
        // Результат для b не записан.
    ];
    let projection = project(&records).expect("projection");
    let history = projection.history_for_model().expect("history");

    // Провайдер требует результаты для всех вызовов пакета; ассистент
    // с незакрытым пакетом не входит в историю, пользовательский ввод
    // сохраняется.
    let shapes: Vec<_> = history.iter().map(message_shape).collect();
    assert_eq!(shapes, ["user"]);
}

#[test]
fn live_and_restored_folds_produce_the_same_history() {
    let live_records = [
        record(1, user_message("hello")),
        record(2, turn_started()),
        record(3, step_completed(Some("answer"), WireFinishReason::Stop)),
        record(4, turn_ended(TurnOutcome::Completed)),
    ];
    let live = project(&live_records).expect("live projection");

    // Те же записи после перезапуска: свёртка читает только записи.
    let restored_records: Vec<Record> = live_records
        .iter()
        .map(|record| serde_json::to_value(record).expect("serialize"))
        .map(|value| serde_json::from_value(value).expect("deserialize"))
        .collect();
    let restored = project(&restored_records).expect("restored projection");

    assert_eq!(live, restored);
    assert_eq!(
        live.history_for_model().expect("history").len(),
        restored.history_for_model().expect("history").len()
    );
}

#[test]
fn interrupted_turn_distinguishes_unknown_outcome_effects_and_input() {
    // Обрыв после запроса модели: исход неизвестен.
    let records = [
        record(1, user_message("go")),
        record(2, turn_started()),
        record(3, text_delta("partial")),
    ];
    let projection = project(&records).expect("projection");
    assert_eq!(
        projection.interrupted_turn(),
        Some(InterruptedTurn::OutcomeUnknown)
    );
    assert!(projection.open_turn().is_some());

    // Обрыв с незакрытым вызовом инструмента: эффекты не подтверждены.
    let records = [
        record(1, user_message("go")),
        record(2, turn_started()),
        record(3, tool_call("shell", "call-1")),
        record(4, tool_result("call-1", "stdout")),
        record(5, tool_call("edit", "call-2")),
    ];
    let projection = project(&records).expect("projection");
    assert_eq!(
        projection.interrupted_turn(),
        Some(InterruptedTurn::EffectsUnconfirmed)
    );

    // Обрыв на незакрытом вопросе: нужен ответ.
    let records = [
        record(1, user_message("go")),
        record(2, turn_started()),
        record(3, question("continue?")),
    ];
    let projection = project(&records).expect("projection");
    assert_eq!(
        projection.interrupted_turn(),
        Some(InterruptedTurn::NeedsInput)
    );
    assert!(projection.open_question().is_some());

    // Завершённый ход не является прерванным.
    let records = [
        record(1, user_message("go")),
        record(2, turn_started()),
        record(3, turn_ended(TurnOutcome::Completed)),
    ];
    let projection = project(&records).expect("projection");
    assert_eq!(projection.interrupted_turn(), None);
    assert_eq!(projection.last_outcome(), Some(TurnOutcome::Completed));
}

#[test]
fn question_is_closed_by_a_record_with_parent_attempt() {
    let mut asked = record(1, question("continue?"));
    asked.attempt = Some(attempt("turn-1"));
    let mut answered = record(
        2,
        Payload::Dialogue(DialoguePayload::QuestionAnswered(
            agentor_protocol::QuestionAnswered {
                answer: agentor_protocol::QuestionAnswer::Selected(vec!["yes".to_owned()]),
            },
        )),
    );
    answered.parent_attempt = Some(attempt("turn-1"));
    let turn = turn_started();
    let mut started = record(0, turn);
    started.attempt = Some(attempt("turn-1"));

    let open = project(&[started.clone(), asked.clone()]).expect("open");
    assert_eq!(open.interrupted_turn(), Some(InterruptedTurn::NeedsInput));
    let closed = project(&[started, asked, answered]).expect("closed");
    assert_eq!(
        closed.interrupted_turn(),
        Some(InterruptedTurn::OutcomeUnknown)
    );
    assert!(closed.open_question().is_none());
}

#[test]
fn unknown_payload_groups_are_skipped() {
    let mut projection = DialogueProjection::new();
    let mut extra = record(1, user_message("known"));
    // Чужая группа из будущего: сериализуется и читается, но проекция её
    // пропускает.
    extra.payload = Payload::Context(agentor_protocol::ContextPayload::SettingsChanged(
        agentor_protocol::SettingsChanged {
            settings: vec![agentor_protocol::SettingChange {
                name: "model".to_owned(),
                previous: None,
                current: Some(json!("fixture")),
            }],
        },
    ));
    projection.apply(&extra).expect("unknown group is skipped");
    // Запись user_message тоже добавлена ниже — отдельно.
    projection
        .apply(&record(2, user_message("known")))
        .expect("known group applies");
    let history = projection.history_for_model().expect("history");
    assert_eq!(history.len(), 1);
}

#[test]
fn a_result_without_a_call_is_rejected() {
    let records = [record(1, tool_result("ghost", "no call"))];
    assert_eq!(
        project(&records),
        Err(ProjectionError::UnexpectedToolResult {
            call_id: "ghost".to_owned()
        })
    );
}

#[test]
fn object_results_are_referenced_not_inlined() {
    let records = [
        record(1, user_message("big output")),
        record(2, tool_call("shell", "call-1")),
        record(
            3,
            Payload::Tools(ToolsPayload::Result(ToolResultRecord {
                call_id: "call-1".to_owned(),
                ok: true,
                content: ToolResultContent::TextWithObject {
                    text: "stdout tail".to_owned(),
                    id: "ab".to_owned() + &"0".repeat(62),
                },
                summary: Some("exec".to_owned()),
                duration_ms: None,
            })),
        ),
    ];
    let projection = project(&records).expect("projection");
    let history = projection.history_for_model().expect("history");
    let Message::Tool(result) = history.last().expect("tool message") else {
        panic!("tool result expected")
    };
    assert!(result.content.contains("stdout tail"));
    assert!(result.content.contains("[artifact ab"));
}

#[test]
fn step_completed_with_explicit_text_overrides_streamed_deltas() {
    let records = [
        record(1, user_message("hi")),
        record(2, text_delta("draft")),
        record(3, step_completed(Some("final"), WireFinishReason::Stop)),
    ];
    let projection = project(&records).expect("projection");
    let history = projection.history_for_model().expect("history");
    assert!(matches!(&history[1], Message::Assistant(a) if a.content.as_deref() == Some("final")));
}

#[test]
fn finished_answer_without_tool_calls_stays_in_history() {
    let records = [
        record(1, user_message("q")),
        record(2, text_delta("text answer")),
        record(3, step_completed(None, WireFinishReason::Stop)),
        record(4, turn_ended(TurnOutcome::Completed)),
    ];
    let projection = project(&records).expect("projection");
    let history = projection.history_for_model().expect("history");
    let shapes: Vec<_> = history.iter().map(message_shape).collect();
    assert_eq!(shapes, ["user", "assistant"]);
    assert!(
        matches!(&history[1], Message::Assistant(a) if a.content.as_deref() == Some("text answer") && a.tool_calls.is_empty())
    );
}

#[test]
fn question_tool_call_record_and_result_keep_wire_shape() {
    // Полный ход с вопросом через инструмент: вызов и результат в истории.
    let records = [
        record(1, user_message("go")),
        record(2, turn_started()),
        record(3, tool_call("question", "q-1")),
        record(4, tool_result("q-1", "answer saved")),
        record(5, step_completed(Some("done"), WireFinishReason::Stop)),
        record(6, turn_ended(TurnOutcome::WaitingForInput)),
    ];
    let projection = project(&records).expect("projection");
    let history = projection.history_for_model().expect("history");
    let shapes: Vec<_> = history.iter().map(message_shape).collect();
    assert_eq!(shapes, ["user", "assistant", "tool", "assistant"]);
    assert_eq!(
        projection.last_outcome(),
        Some(TurnOutcome::WaitingForInput)
    );
}

fn message_shape(message: &Message) -> &'static str {
    match message {
        Message::System { .. } => "system",
        Message::User { .. } | Message::UserMedia { .. } | Message::Steering { .. } => "user",
        Message::Assistant(_) => "assistant",
        Message::Tool(_) => "tool",
    }
}
