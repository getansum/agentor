//! Свёртка записей ленты ([`agentor_protocol::record`]) в историю модели,
//! контекст и состояние хода.
//!
//! Правила из docs/session-event-log.md: вызов инструмента без результата
//! в историю модели не входит; история для модели не зависит от того,
//! живой это диалог или восстановленный — свёртка читает только записи.
//! Группы и виды объявлены `#[non_exhaustive]`, поэтому проекция разбирает
//! только известные payload и пропускает чужие.
//!
//! Единица истории — принятый шаг модели: сообщение ассистента со всеми
//! вызовами и результаты на каждый из них. Шаг с вызовами входит в историю
//! целиком, когда на каждый вызов есть результат. Оборванный шаг — поток без
//! `step_completed` или пакет без части результатов — отбрасывается, как
//! только диалог продолжается без него: живая сессия поступает так же.

use std::sync::Arc;

use agentor_model::{AssistantMessage, Continuation, Message, ToolCall, ToolResult};
use agentor_protocol::{
    AttemptId, ContextPayload, ContinuationUsed, DialoguePayload, GoalPayload, ModelPayload,
    Payload, Question, QuestionAnswer, QuestionAsked, QuestionId, Record, ResumePoint,
    SteeringAdmitted, StepCompleted, ToolCallRecord, ToolResultContent, ToolResultRecord,
    ToolsPayload, TurnOutcome, TurnPayload, UserMessage,
};
use thiserror::Error;

use super::compaction::CompactionSnapshot;

/// Ошибка свёртки: лента противоречит своим же правилам.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ProjectionError {
    /// Результат без вызова: `tool_result` ссылается на неизвестный `call_id`.
    #[error("tool result without a matching call: {call_id}")]
    UnexpectedToolResult { call_id: String },
}

/// Проекция диалога: сообщения модели, незакрытые вызовы и состояние хода.
/// Один и тот же вход всегда даёт одну и ту же историю: свернуть можно
/// и живую ленту, и восстановленную после перезапуска.
#[derive(Clone, Default, PartialEq)]
pub struct DialogueProjection {
    /// Подтверждённая история: ввод пользователя и завершённые шаги.
    history: Vec<Message>,
    /// Попытка активного хода: `turn_started` без `turn_ended`.
    open_turn: Option<AttemptId>,
    outcome: Option<TurnOutcome>,
    /// Вопрос, с которого ход ещё не продолжился: ответа нет, или он
    /// записан, но модель после него не ответила.
    question: Option<SavedQuestion>,
    /// Последний заданный вопрос: идентификаторы вопросов не повторяются.
    last_question: Option<QuestionId>,
    /// Текст, пришедший потоком в текущем шаге; шаг ещё не принят.
    streaming_text: String,
    /// Последний шаг с вызовами; входит в историю, когда получены все
    /// результаты.
    open_step: Option<OpenStep>,
    /// Продолжение провайдера для следующего сообщения ассистента.
    streaming_continuation: Option<Arc<Continuation>>,
    /// Действующая компакция истории.
    compaction: Option<CompactionSnapshot>,
    /// Последняя записанная цель сессии.
    goal: Option<serde_json::Value>,
    /// Запрос к модели начат, и после него диалог не изменился.
    resume: Option<ResumePoint>,
}

impl std::fmt::Debug for DialogueProjection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DialogueProjection")
            .field("history_messages", &self.history.len())
            .field("open_turn", &self.open_turn)
            .field("outcome", &self.outcome)
            .field("open_question", &self.open_question().map(|q| q.id))
            .field(
                "pending_calls",
                &self
                    .pending_calls()
                    .map(|call| &call.id)
                    .collect::<Vec<_>>(),
            )
            .field("streaming_text_bytes", &self.streaming_text.len())
            .field("compaction", &self.compaction.is_some())
            .field("goal", &self.goal.is_some())
            .finish()
    }
}

/// Последний шаг с вызовами и полученные на них результаты.
#[derive(Clone, PartialEq)]
struct OpenStep {
    message: AssistantMessage,
    results: Vec<ToolResult>,
}

impl OpenStep {
    fn call(&self, id: &str) -> Option<&ToolCall> {
        self.message.tool_calls.iter().find(|call| call.id == id)
    }

    fn answered(&self, id: &str) -> bool {
        self.results.iter().any(|result| result.tool_call_id == id)
    }

    fn is_complete(&self) -> bool {
        self.unanswered().next().is_none()
    }

    fn unanswered(&self) -> impl Iterator<Item = &ToolCall> {
        self.message
            .tool_calls
            .iter()
            .filter(|call| !self.answered(&call.id))
    }

    fn append_to(self, history: &mut Vec<Message>) {
        history.push(Message::Assistant(self.message));
        history.extend(self.results.into_iter().map(Message::Tool));
    }
}

impl DialogueProjection {
    /// Пустая проекция нового диалога.
    pub fn new() -> Self {
        Self::default()
    }

    /// Добавляет запись. Неизвестные payload пропускаются, чтобы новая
    /// группа записей не ломала существующую проекцию.
    pub fn apply(&mut self, record: &Record) -> Result<(), ProjectionError> {
        // Недописанный поток прерванного запроса не мешает повторить запрос;
        // любое другое изменение диалога уводит ход с этой точки.
        if matches!(
            &record.payload,
            Payload::Turn(_)
                | Payload::Dialogue(_)
                | Payload::Tools(_)
                | Payload::Model(ModelPayload::StepStarted(_) | ModelPayload::StepCompleted(_))
        ) {
            self.resume = None;
        }
        match &record.payload {
            Payload::Turn(TurnPayload::Started(started)) => {
                self.open_turn = Some(started.attempt.clone());
                self.outcome = None;
            }
            Payload::Turn(TurnPayload::Ended(ended)) => {
                self.open_turn = None;
                self.outcome = Some(ended.outcome);
            }
            Payload::Dialogue(DialoguePayload::UserMessage(user)) => {
                self.settle_step();
                self.question = None;
                let message = if user.images.is_empty() {
                    Message::User {
                        content: user.text.clone(),
                    }
                } else {
                    Message::UserMedia {
                        content: user.text.clone(),
                        images: user.images.clone(),
                    }
                };
                self.history.push(message);
            }
            Payload::Dialogue(DialoguePayload::SteeringAdmitted(steering)) => {
                self.settle_step();
                self.question = None;
                self.history.push(Message::Steering {
                    content: steering.text.clone(),
                    images: steering.images.clone(),
                });
            }
            Payload::Dialogue(DialoguePayload::ReplyEdited(reply)) => {
                self.settle_step();
                self.question = None;
                // Keep the historical role; the fixed attribution is trusted
                // metadata, but the replacement text is not system guidance.
                self.history.push(Message::Assistant(AssistantMessage {
                    content: Some(format!(
                        "[Agentor: This assistant reply was edited by the user.]\n\n{}",
                        reply.text
                    )),
                    tool_calls: Vec::new(),
                    continuation: None,
                }));
            }
            Payload::Dialogue(DialoguePayload::QuestionAsked(asked)) => {
                self.last_question = Some(asked.question.id);
                self.question = Some(SavedQuestion {
                    asked: asked.clone(),
                    answer: None,
                });
            }
            Payload::Dialogue(DialoguePayload::QuestionAnswered(answered)) => {
                if let Some(question) = &mut self.question {
                    question.answer = Some(answered.answer.clone());
                }
            }
            Payload::Dialogue(DialoguePayload::QuestionDismissed) => {
                self.question = None;
            }
            Payload::Model(ModelPayload::StepStarted(started)) => {
                self.settle_step();
                self.resume = started.resume.clone();
            }
            Payload::Model(ModelPayload::TextDelta(delta)) => {
                self.streaming_text.push_str(&delta.text);
            }
            Payload::Model(ModelPayload::ReasoningDelta(_)) => {}
            Payload::Model(ModelPayload::StepCompleted(step)) => {
                let streamed = std::mem::take(&mut self.streaming_text);
                let continuation = self.streaming_continuation.take();
                self.settle_step();
                self.question = None;
                let message = AssistantMessage {
                    content: step
                        .text
                        .clone()
                        .or_else(|| (!streamed.is_empty()).then_some(streamed)),
                    tool_calls: Vec::new(),
                    continuation,
                };
                if step.finish_reason == agentor_protocol::FinishReason::ToolCalls {
                    self.open_step = Some(OpenStep {
                        message,
                        results: Vec::new(),
                    });
                } else {
                    self.history.push(Message::Assistant(message));
                }
            }
            Payload::Context(ContextPayload::ContinuationUsed(used)) => {
                // Привязывается к следующему сообщению ассистента: поток
                // сообщает продолжение до завершения шага.
                self.streaming_continuation = Some(Arc::new(Continuation {
                    kind: used.kind.clone(),
                    state: used.state.clone(),
                }));
            }
            Payload::Context(ContextPayload::CompactionInstalled(installed)) => {
                self.compaction = Some(CompactionSnapshot {
                    covered_messages: usize::try_from(installed.covered_messages)
                        .unwrap_or(usize::MAX),
                    summary: installed.summary.clone(),
                });
            }
            Payload::Context(ContextPayload::CompactionCleared(_)) => {
                self.compaction = None;
            }
            Payload::Goal(GoalPayload::Changed(changed)) => {
                self.goal = Some(changed.goal.clone());
            }
            Payload::Tools(ToolsPayload::Call(call)) => {
                // Вызов без `step_completed` после завершённого шага
                // начинает следующий.
                if self.open_step.as_ref().is_some_and(|step| {
                    !step.message.tool_calls.is_empty()
                        && step.is_complete()
                        && step.call(&call.call_id).is_none()
                }) {
                    self.commit_step();
                }
                let step = self.open_step.get_or_insert_with(|| OpenStep {
                    message: AssistantMessage {
                        content: Some(std::mem::take(&mut self.streaming_text))
                            .filter(|text| !text.is_empty()),
                        tool_calls: Vec::new(),
                        continuation: self.streaming_continuation.take(),
                    },
                    results: Vec::new(),
                });
                // Повторная запись того же вызова ничего не добавляет.
                if step.call(&call.call_id).is_none() {
                    step.message.tool_calls.push(ToolCall {
                        id: call.call_id.clone(),
                        name: call.name.clone(),
                        arguments: serde_json::from_value(call.arguments.clone())
                            .unwrap_or_default(),
                    });
                }
            }
            Payload::Tools(ToolsPayload::Result(result)) => {
                let call_id = &result.call_id;
                let step = self
                    .open_step
                    .as_mut()
                    .filter(|step| step.call(call_id).is_some())
                    .ok_or_else(|| ProjectionError::UnexpectedToolResult {
                        call_id: call_id.clone(),
                    })?;
                // Продолжение с вопроса отвечает на вызовы пакета заново.
                step.results
                    .retain(|answered| answered.tool_call_id != *call_id);
                step.results.push(ToolResult {
                    images: result.images.clone(),
                    tool_call_id: call_id.clone(),
                    content: content_text(&result.content),
                });
            }
            // Чужие группы пропускаются: проекция разбирает только свою.
            _ => {}
        }
        Ok(())
    }

    /// Диалог продолжается: завершённый шаг входит в историю, оборванный
    /// отбрасывается вместе с недописанным потоком.
    fn settle_step(&mut self) {
        self.streaming_text.clear();
        self.streaming_continuation = None;
        if self.open_step.as_ref().is_some_and(OpenStep::is_complete) {
            self.commit_step();
        }
        self.open_step = None;
    }

    fn commit_step(&mut self) {
        if let Some(step) = self.open_step.take() {
            step.append_to(&mut self.history);
        }
    }

    /// История для модели: ввод пользователя и завершённые шаги. Шаг без
    /// части результатов не входит: провайдер примет результаты только
    /// вместе со всеми вызовами. История одинакова для живого диалога и
    /// восстановленного.
    pub fn history_for_model(&self) -> RestoredHistory {
        let mut history = RestoredHistory {
            messages: self.history.clone(),
        };
        if let Some(step) = self.open_step.clone().filter(OpenStep::is_complete) {
            step.append_to(&mut history.messages);
        }
        history
    }

    /// Попытка активного хода: `turn_started` без парного `turn_ended`.
    pub fn open_turn(&self) -> Option<&AttemptId> {
        self.open_turn.as_ref()
    }

    /// Исход последнего завершённого хода.
    pub fn last_outcome(&self) -> Option<TurnOutcome> {
        self.outcome
    }

    /// Вопрос, который ждёт ответа пользователя.
    pub fn open_question(&self) -> Option<&Question> {
        self.question
            .as_ref()
            .filter(|question| question.answer.is_none())
            .map(|question| &question.asked.question)
    }

    /// Вопрос, с которого ход ещё не продолжился, с записанным ответом.
    pub fn saved_question(&self) -> Option<&SavedQuestion> {
        self.question.as_ref()
    }

    /// Незакрытые вызовы инструментов (без результата).
    pub fn pending_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.open_step.iter().flat_map(OpenStep::unanswered)
    }

    /// Действующая компакция истории.
    pub fn compaction(&self) -> Option<&CompactionSnapshot> {
        self.compaction.as_ref()
    }

    /// Последняя записанная цель в виде снимка для [`crate::Goal::from_snapshot`].
    pub fn goal_snapshot(&self) -> Option<serde_json::Value> {
        self.goal.clone()
    }

    /// Состояние сессии, восстановленное из ленты, для повторного открытия.
    ///
    /// История та же, что [`Self::history_for_model`]; состояние прерванного
    /// хода различается по `interrupted`.
    pub fn restore(&self) -> RestoredSession {
        RestoredSession {
            history: self.history_for_model(),
            compaction: self.compaction.clone(),
            goal: self.goal.clone(),
            question: self.question.clone(),
            last_question: self.last_question,
            question_history: self.history_at_question(),
            interrupted: self.interrupted_turn(),
            interrupted_attempt: self.open_turn.clone(),
            resume: self
                .resume
                .clone()
                .filter(|_| self.open_turn.is_some() && self.question.is_none()),
            last_outcome: self.outcome,
        }
    }

    /// История на сохранённом вопросе: подтверждённая история и шаг, который
    /// задал вопрос, с результатами до вызова вопроса. `None`, если вопроса
    /// нет или его шаг не записан.
    fn history_at_question(&self) -> Option<RestoredHistory> {
        let question = self.question.as_ref()?;
        let mut step = self.open_step.clone()?;
        let before: Vec<String> = step
            .message
            .tool_calls
            .iter()
            .map(|call| call.id.clone())
            .take_while(|id| *id != question.asked.call_id)
            .collect();
        step.results
            .retain(|result| before.contains(&result.tool_call_id));
        let mut history = RestoredHistory {
            messages: self.history.clone(),
        };
        step.append_to(&mut history.messages);
        Some(history)
    }

    /// Состояние прерванного хода: различает исход, эффекты и вопрос.
    /// Ход прерван, если есть `turn_started` без `turn_ended`.
    pub fn interrupted_turn(&self) -> Option<InterruptedTurn> {
        self.open_turn.as_ref()?;
        if self.open_question().is_some() {
            return Some(InterruptedTurn::NeedsInput);
        }
        if self.pending_calls().next().is_some() {
            return Some(InterruptedTurn::EffectsUnconfirmed);
        }
        Some(InterruptedTurn::OutcomeUnknown)
    }
}

/// История для восстановления: сообщения и выровненные по индексу
/// продолжения провайдера. Одинакова для живого диалога и восстановленного.
#[derive(Clone, PartialEq)]
pub struct RestoredHistory {
    pub messages: Vec<Message>,
}

impl RestoredHistory {
    /// Записи, которые сворачиваются в эту же историю. Попыток и потоковых
    /// порций в них нет.
    pub fn records(&self) -> Vec<Payload> {
        let mut records = Vec::new();
        for message in &self.messages {
            match message {
                // Системные указания собирает сессия, а не история.
                Message::System { .. } => {}
                Message::User { content } => records.push(user_record(content, &[])),
                Message::UserMedia { content, images } => {
                    records.push(user_record(content, images));
                }
                Message::Steering { content, images } => records.push(Payload::Dialogue(
                    DialoguePayload::SteeringAdmitted(SteeringAdmitted {
                        text: content.clone(),
                        images: images.clone(),
                    }),
                )),
                Message::Assistant(message) => {
                    records.extend(message.continuation.as_ref().map(|continuation| {
                        Payload::Context(ContextPayload::ContinuationUsed(ContinuationUsed {
                            kind: continuation.kind.clone(),
                            state: continuation.state.clone(),
                        }))
                    }));
                    records.push(Payload::Model(ModelPayload::StepCompleted(StepCompleted {
                        text: message.content.clone(),
                        finish_reason: if message.tool_calls.is_empty() {
                            agentor_protocol::FinishReason::Stop
                        } else {
                            agentor_protocol::FinishReason::ToolCalls
                        },
                        usage: None,
                        model: None,
                    })));
                    records.extend(message.tool_calls.iter().map(|call| {
                        Payload::Tools(ToolsPayload::Call(ToolCallRecord {
                            call_id: call.id.clone(),
                            name: call.name.clone(),
                            arguments: serde_json::Value::Object(call.arguments.clone()),
                        }))
                    }));
                }
                Message::Tool(result) => {
                    records.push(Payload::Tools(ToolsPayload::Result(ToolResultRecord {
                        call_id: result.tool_call_id.clone(),
                        // Исход вызова в истории модели не хранится отдельно.
                        ok: true,
                        content: ToolResultContent::Text {
                            text: result.content.clone(),
                        },
                        summary: None,
                        diff: None,
                        duration_ms: None,
                        images: result.images.clone(),
                    })));
                }
            }
        }
        records
    }
}

fn user_record(text: &str, images: &[agentor_protocol::ImageRef]) -> Payload {
    Payload::Dialogue(DialoguePayload::UserMessage(UserMessage {
        text: text.to_owned(),
        images: images.to_vec(),
    }))
}

/// Состояние сессии, свёрнутое из записей ленты: то, что нужно для
/// повторного открытия после перезапуска.
#[derive(Clone, PartialEq)]
pub struct RestoredSession {
    /// Подтверждённая история с продолжениями.
    pub history: RestoredHistory,
    /// Действующая компакция истории.
    pub compaction: Option<CompactionSnapshot>,
    /// Снимок цели для [`crate::Goal::from_snapshot`].
    pub goal: Option<serde_json::Value>,
    /// Вопрос, на котором остановлен ход, и ответ, если он уже записан.
    pub question: Option<SavedQuestion>,
    /// Последний заданный вопрос, в том числе уже отвеченный.
    pub last_question: Option<QuestionId>,
    /// История на этом вопросе: шаг, задавший вопрос, со всеми его вызовами
    /// и результатами, полученными до него.
    pub question_history: Option<RestoredHistory>,
    /// Состояние прерванного хода, если `turn_started` не закрыт.
    pub interrupted: Option<InterruptedTurn>,
    /// Попытка этого хода.
    pub interrupted_attempt: Option<AttemptId>,
    /// Прерванный ход остановился на запросе к модели: его можно продолжить с
    /// этой точки, не повторяя ввод и вызовы.
    pub resume: Option<ResumePoint>,
    /// Исход последнего завершённого хода.
    pub last_outcome: Option<TurnOutcome>,
}

impl RestoredSession {
    /// Вопрос, который ждёт ответа пользователя.
    pub fn open_question(&self) -> Option<&Question> {
        self.question
            .as_ref()
            .filter(|question| question.answer.is_none())
            .map(|question| &question.asked.question)
    }
}

/// Сохранённый вопрос хода.
#[derive(Clone, PartialEq)]
pub struct SavedQuestion {
    pub asked: QuestionAsked,
    /// Записанный ответ, после которого модель ещё не ответила.
    pub answer: Option<QuestionAnswer>,
}

/// Состояние прерванного хода (turn_started без turn_ended).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InterruptedTurn {
    /// Ход оборвался после запроса модели: исход неизвестен.
    OutcomeUnknown,
    /// Ход с записанным ответом вызвал инструмент и не завершился:
    /// эффекты не подтверждены.
    EffectsUnconfirmed,
    /// Незакрытый вопрос: нужен ответ пользователя.
    NeedsInput,
}

/// Свёртка списка записей в проекцию.
pub fn project(records: &[Record]) -> Result<DialogueProjection, ProjectionError> {
    let mut projection = DialogueProjection::new();
    for record in records {
        projection.apply(record)?;
    }
    Ok(projection)
}

fn content_text(content: &ToolResultContent) -> String {
    match content {
        ToolResultContent::Text { text } => text.clone(),
        ToolResultContent::Object { id } => format!("[artifact {id}]"),
        ToolResultContent::TextWithObject { text, id } => format!("{text}\n[artifact {id}]"),
        // Неизвестная разновидность содержимого — сообщение об этом,
        // а не паника: крейт protocol может добавить новый вариант.
        _ => "[unsupported content variant]".to_owned(),
    }
}
