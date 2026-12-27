//! Свёртка записей ленты в историю модели и состояние хода
//! (docs/session-event-log.md, этап 1).
//!
//! Приёмка: незакрытый вызов инструмента не входит в историю; история
//! совпадает для живого диалога и восстановленного; прерванный ход
//! различает исход/эффекты/вопрос.

use agentor_model::Message;
use agentor_protocol::{
    AttemptId, DialoguePayload, FinishReason as WireFinishReason, ModelPayload, Payload, Question,
    QuestionAsked, QuestionOption, Record, RecordKind, RecordSeq, ReplyEdited, SessionRefWire,
    StepCompleted, TokenUsageWire, ToolCallRecord, ToolResultContent, ToolResultRecord,
    ToolsPayload, TurnEnded, TurnOutcome, TurnPayload, TurnStarted, UserMessage,
};
use serde_json::json;

use super::projection::{DialogueProjection, InterruptedTurn, ProjectionError, project};

const CONVERSATION: &str = "conv-1";

fn attempt(id: &str) -> AttemptId {
    AttemptId::new(id).expect("valid attempt id")
}

pub(super) fn record(at_ms: i64, payload: Payload) -> Record {
    let kind = match &payload {
        Payload::Turn(TurnPayload::Started(_)) => RecordKind::TurnStarted,
        Payload::Turn(TurnPayload::Ended(_)) => RecordKind::TurnEnded,
        Payload::Dialogue(DialoguePayload::UserMessage(_)) => RecordKind::UserMessage,
        Payload::Dialogue(DialoguePayload::SteeringAdmitted(_)) => RecordKind::SteeringAdmitted,
        Payload::Dialogue(DialoguePayload::ReplyEdited(_)) => RecordKind::ReplyEdited,
        Payload::Dialogue(DialoguePayload::QuestionAsked(_)) => RecordKind::QuestionAsked,
        Payload::Dialogue(DialoguePayload::QuestionAnswered(_)) => RecordKind::QuestionAnswered,
        Payload::Dialogue(DialoguePayload::QuestionDismissed) => RecordKind::QuestionDismissed,
        Payload::Model(ModelPayload::StepStarted(_)) => RecordKind::ModelStepStarted,
        Payload::Model(ModelPayload::TextDelta(_)) => RecordKind::AssistantText,
        Payload::Model(ModelPayload::ReasoningDelta(_)) => RecordKind::AssistantReasoning,
        Payload::Model(ModelPayload::StepCompleted(_)) => RecordKind::AssistantMessage,
        Payload::Context(agentor_protocol::ContextPayload::ContinuationUsed(_)) => {
            RecordKind::ContinuationUsed
        }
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
    Payload::Turn(TurnPayload::Started(TurnStarted::new(attempt("turn-1"))))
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
        diff: None,
        duration_ms: Some(12),
        images: Vec::new(),
    }))
}

fn question(text: &str) -> Payload {
    Payload::Dialogue(DialoguePayload::QuestionAsked(QuestionAsked {
        call_id: "question-call".to_owned(),
        assignment_attached: None,
        skill: None,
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
    let history = projection.history_for_model().messages;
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
    let history = projection.history_for_model().messages;

    // Шаг с результатом входит в историю, незакрытый шаг после него — нет.
    let committed: Vec<_> = history.iter().map(message_shape).collect();
    assert_eq!(committed, ["user", "assistant", "tool"]);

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
    let history = projection.history_for_model().messages;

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
        live.history_for_model().messages.len(),
        restored.history_for_model().messages.len()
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
    extra.payload = Payload::Context(agentor_protocol::ContextPayload::SettingsSaved(
        agentor_protocol::SettingsSaved {
            settings: json!({"model": "fixture"}),
        },
    ));
    projection.apply(&extra).expect("unknown group is skipped");
    // Запись user_message тоже добавлена ниже — отдельно.
    projection
        .apply(&record(2, user_message("known")))
        .expect("known group applies");
    let history = projection.history_for_model().messages;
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
                summary: None,
                diff: None,
                duration_ms: None,
                images: Vec::new(),
            })),
        ),
    ];
    let projection = project(&records).expect("projection");
    let history = projection.history_for_model().messages;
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
    let history = projection.history_for_model().messages;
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
    let history = projection.history_for_model().messages;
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
    let history = projection.history_for_model().messages;
    let shapes: Vec<_> = history.iter().map(message_shape).collect();
    assert_eq!(shapes, ["user", "assistant", "tool", "assistant"]);
    assert_eq!(
        projection.last_outcome(),
        Some(TurnOutcome::WaitingForInput)
    );
}

#[test]
fn an_abandoned_step_leaves_nothing_in_the_next_turn() {
    let records = [
        record(1, user_message("first")),
        record(2, turn_started()),
        record(
            3,
            step_completed(Some("reading"), WireFinishReason::ToolCalls),
        ),
        record(4, tool_call("read", "a")),
        record(5, tool_call("grep", "b")),
        record(6, tool_result("a", "contents")),
        record(7, turn_ended(TurnOutcome::Cancelled)),
        record(8, user_message("second")),
        record(9, turn_started()),
        record(10, text_delta("partial answer")),
        record(11, turn_ended(TurnOutcome::Cancelled)),
        record(12, user_message("third")),
        // Провайдер вправе повторить идентификатор вызова в новом шаге.
        record(13, step_completed(None, WireFinishReason::ToolCalls)),
        record(14, tool_call("read", "a")),
        record(15, tool_result("a", "again")),
    ];
    let projection = project(&records).expect("projection");
    let shapes: Vec<_> = projection
        .history_for_model()
        .messages
        .iter()
        .map(message_shape)
        .collect();
    assert_eq!(shapes, ["user", "user", "user", "assistant", "tool"]);
}

#[test]
fn attached_images_survive_the_fold() {
    let image = agentor_protocol::ImageRef {
        render_edge: None,
        digest: "ab".repeat(32),
        mime: "image/png".into(),
        width: 2,
        height: 1,
    };
    let records = [
        record(
            1,
            Payload::Dialogue(DialoguePayload::UserMessage(UserMessage {
                text: "look".into(),
                images: vec![image.clone()],
            })),
        ),
        record(2, tool_call("view_image", "v")),
        record(
            3,
            Payload::Tools(ToolsPayload::Result(ToolResultRecord {
                call_id: "v".into(),
                ok: true,
                content: ToolResultContent::Text { text: "{}".into() },
                summary: None,
                diff: None,
                duration_ms: None,
                images: vec![image.clone()],
            })),
        ),
        record(
            4,
            Payload::Dialogue(DialoguePayload::SteeringAdmitted(
                agentor_protocol::SteeringAdmitted {
                    text: "and this".into(),
                    images: vec![image.clone()],
                },
            )),
        ),
    ];
    let projection = project(&records).expect("projection");
    let images: Vec<_> = projection
        .history_for_model()
        .messages
        .iter()
        .map(|message| message.image_refs().len())
        .collect();
    assert_eq!(images, [1, 0, 1, 1]);
}

#[test]
fn an_answered_question_can_be_continued_until_the_model_replies() {
    let answer = |text: &str| {
        Payload::Dialogue(DialoguePayload::QuestionAnswered(
            agentor_protocol::QuestionAnswered {
                answer: agentor_protocol::QuestionAnswer::Text(text.into()),
            },
        ))
    };
    let mut records = vec![
        record(1, user_message("go")),
        record(2, step_completed(None, WireFinishReason::ToolCalls)),
        record(3, tool_call("read", "before")),
        record(4, tool_call("question", "question-call")),
        record(5, tool_call("read", "after")),
        record(6, tool_result("before", "contents")),
        record(7, question("continue?")),
        record(8, answer("yes")),
    ];
    let shapes = |records: &[Record]| {
        let restored = project(records).expect("projection").restore();
        let at_question: Option<Vec<_>> = restored
            .question_history
            .map(|history| history.messages.iter().map(message_shape).collect());
        let answered = restored.question.map(|question| question.answer.is_some());
        (answered, at_question, restored.history.messages.len())
    };
    let boundary = Some(vec!["user", "assistant", "tool"]);
    assert_eq!(shapes(&records), (Some(true), boundary.clone(), 1));

    // Продолжение ответило на пакет, но модель не ответила: вопрос остаётся,
    // а повторное продолжение отвечает на тот же пакет.
    for _ in 0..2 {
        records.push(record(9, tool_result("question-call", "yes")));
        records.push(record(10, tool_result("after", "interrupted")));
        assert_eq!(shapes(&records), (Some(true), boundary.clone(), 5));
    }
    records.push(record(
        11,
        step_completed(Some("done"), WireFinishReason::Stop),
    ));
    assert_eq!(shapes(&records), (None, None, 6));
}

fn message_shape(message: &Message) -> &'static str {
    match message {
        Message::System { .. } => "system",
        Message::User { .. } | Message::UserMedia { .. } | Message::Steering { .. } => "user",
        Message::Assistant(_) => "assistant",
        Message::Tool(_) => "tool",
    }
}

fn step_started() -> Payload {
    Payload::Model(ModelPayload::StepStarted(agentor_protocol::StepStarted {
        resume: Some(agentor_protocol::ResumePoint {
            model: "model".into(),
            policy: "policy".into(),
            assignment: false,
            skill: None,
        }),
    }))
}

/// Точка продолжения живёт от начала запроса к модели до первого изменения
/// диалога; недописанный поток запроса её не снимает.
#[test]
fn an_interrupted_request_can_be_resumed_until_the_dialogue_moves_on() {
    let mut records = vec![
        record(1, turn_started()),
        record(2, user_message("read it")),
        record(3, step_started()),
        record(4, text_delta("partial")),
    ];
    let resumable = |records: &[Record]| {
        let restored = project(records).expect("projection").restore();
        (restored.resume.is_some(), restored.history.messages.len())
    };
    assert!(resumable(&records).0);
    // Повторный запрос начинается с чистого потока.
    records.push(record(5, step_started()));
    records.push(record(
        6,
        step_completed(Some("done"), WireFinishReason::Stop),
    ));
    let restored = project(&records).expect("projection").restore();
    assert!(restored.resume.is_none());
    assert!(matches!(
        restored.history.messages.last(),
        Some(Message::Assistant(message)) if message.content.as_deref() == Some("done")
    ));

    records.truncate(3);
    records.push(record(4, turn_ended(TurnOutcome::Cancelled)));
    assert!(!resumable(&records).0);
}

/// Снятый вопрос не предлагается снова.
#[test]
fn a_dismissed_question_is_not_offered_again() {
    let mut records = vec![
        record(1, turn_started()),
        record(2, user_message("ask me")),
        record(3, tool_call("question", "question-call")),
        record(4, question("continue?")),
        record(5, turn_ended(TurnOutcome::WaitingForInput)),
    ];
    let open = |records: &[Record]| {
        project(records)
            .expect("projection")
            .restore()
            .question
            .is_some()
    };
    assert!(open(&records));
    records.push(record(
        6,
        Payload::Dialogue(DialoguePayload::QuestionDismissed),
    ));
    assert!(!open(&records));
}

#[test]
fn a_user_edit_projects_as_an_attributed_assistant_message_without_tools_or_continuation() {
    let replacement = "Line one\nLine two";
    let records = [
        record(1, user_message("request")),
        record(
            2,
            step_completed(Some("earlier"), WireFinishReason::ToolCalls),
        ),
        record(3, tool_call("read", "earlier")),
        record(4, tool_result("earlier", "result")),
        record(
            5,
            Payload::Dialogue(DialoguePayload::ReplyEdited(ReplyEdited {
                text: replacement.into(),
                source: SessionRefWire {
                    conversation: "original".into(),
                    seq: RecordSeq(10),
                },
            })),
        ),
        record(6, user_message("next request")),
    ];
    let restored = project(&records).expect("valid dialogue").restore();
    assert!(matches!(restored.history.messages.as_slice(), [
        Message::User { .. }, Message::Assistant(earlier), Message::Tool(result),
        Message::Assistant(edited), Message::User { content }
    ] if earlier.tool_calls.len() == 1 && result.tool_call_id == "earlier"
        && edited.tool_calls.is_empty() && edited.continuation.is_none()
        && edited.content.as_deref() == Some("[Agentor: This assistant reply was edited by the user.]\n\nLine one\nLine two")
        && content == "next request"));
    let transcript = agentor_protocol::Transcript::saved(&records);
    assert_eq!(transcript.last_reply(), Some(replacement));
}

/// Записи истории сворачиваются в неё же; усечённая история не несёт
/// вызовов без результатов.
#[test]
fn a_history_round_trips_through_its_records() {
    let source = [
        turn_started(),
        user_message("read it"),
        Payload::Context(agentor_protocol::ContextPayload::ContinuationUsed(
            agentor_protocol::ContinuationUsed {
                kind: "provider/v1".into(),
                state: json!({"opaque": true}),
            },
        )),
        step_completed(Some("reading"), WireFinishReason::ToolCalls),
        tool_call("read", "one"),
        tool_call("read", "two"),
        tool_result("two", "second"),
        tool_result("one", "first"),
        Payload::Dialogue(DialoguePayload::SteeringAdmitted(
            agentor_protocol::SteeringAdmitted {
                text: "shorter".into(),
                images: Vec::new(),
            },
        )),
        step_completed(Some("done"), WireFinishReason::Stop),
    ];
    let fold = |payloads: Vec<Payload>| {
        let records: Vec<_> = (1..)
            .zip(payloads)
            .map(|(at, payload)| record(at, payload))
            .collect();
        project(&records).expect("projection").restore().history
    };
    let history = fold(source.to_vec());
    assert_eq!(history.messages.len(), 6);
    assert!(fold(history.records()) == history);
}
