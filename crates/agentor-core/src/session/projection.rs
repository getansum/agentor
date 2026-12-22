//! Свёртка записей ленты ([`agentor_protocol::record`]) в историю модели,
//! контекст и состояние хода.
//!
//! Правила из docs/session-event-log.md: вызов инструмента без результата
//! в историю модели не входит; история для модели не зависит от того,
//! живой это диалог или восстановленный — свёртка читает только записи.
//! Группы и виды объявлены `#[non_exhaustive]`, поэтому проекция разбирает
//! только известные payload и пропускает чужие.
//!
//! Свёртка строит ту же форму, что валидирует [`agentor_context::HistoryGroup`]:
//! пользовательский ввод, пакет вызовов и сразу все его результаты.
//! Незакрытый вызов (есть `tool_call`, нет `tool_result`) не попадает в
//! историю — вместе со всем, что было записано после него внутри хода.

use std::collections::HashMap;

use agentor_model::{AssistantMessage, Continuation, FinishReason, Message, ToolCall, ToolResult};
use agentor_protocol::{
    AttemptId, ContextPayload, DialoguePayload, GoalPayload, ModelPayload, Payload, Question,
    Record, ToolResultContent, ToolsPayload, TurnOutcome, TurnPayload,
};
use thiserror::Error;

use super::compaction::CompactionSnapshot;

/// Ошибка свёртки: лента противоречит своим же правилам.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ProjectionError {
    /// Результат без вызова: `tool_result` ссылается на неизвестный `call_id`.
    #[error("tool result without a matching call: {call_id}")]
    UnexpectedToolResult { call_id: String },
    /// Два результата на один вызов.
    #[error("duplicate tool result for call {call_id}")]
    DuplicateToolResult { call_id: String },
}

/// Проекция диалога: сообщения модели, незакрытые вызовы и состояние хода.
/// Один и тот же вход всегда даёт одну и ту же историю: свернуть можно
/// и живую ленту, и восстановленную после перезапуска.
#[derive(Clone, Default, PartialEq)]
pub struct DialogueProjection {
    /// Завершённые группы: пользовательский ввод, пакеты вызовов с
    /// результатами. Строится по мере добавления записей.
    history: Vec<Message>,
    /// Попытка активного хода: `turn_started` без `turn_ended`.
    open_turn: Option<AttemptId>,
    outcome: Option<TurnOutcome>,
    /// Незакрытый вопрос: есть `question_asked`, нет ответа с
    /// `parent_attempt` на неё.
    open_question: Option<Question>,
    /// Вызовы без результата: не входят в [`Self::history_for_model`].
    pending_calls: HashMap<String, PendingCall>,
    /// Текст ответа текущего шага модели; попадает в историю вместе с
    /// его вызовами или при [`ModelPayload::StepCompleted`].
    streaming_text: String,
    /// Вызовы, накопленные с момента последнего сообщения ассистента.
    streaming_calls: Vec<ToolCall>,
    /// Незакрытый пакет: вызовы записаны, результаты ещё не все.
    open_batch: Option<OpenBatch>,
    /// Продолжение, привязанное к следующему сообщению ассистента.
    streaming_continuation: Option<(String, serde_json::Value)>,
    /// Продолжения, выровненные по индексу с [`Self::history`].
    continuations: Vec<Option<Continuation>>,
    /// Действующая компакция истории.
    compaction: Option<CompactionSnapshot>,
    /// Последняя записанная цель сессии.
    goal: Option<serde_json::Value>,
}

impl std::fmt::Debug for DialogueProjection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DialogueProjection")
            .field("history_messages", &self.history.len())
            .field("open_turn", &self.open_turn)
            .field("outcome", &self.outcome)
            .field("open_question", &self.open_question)
            .field(
                "pending_calls",
                &self.pending_calls.keys().cloned().collect::<Vec<_>>(),
            )
            .field("streaming_text", &self.streaming_text)
            .field(
                "streaming_calls",
                &self
                    .streaming_calls
                    .iter()
                    .map(|call| call.id.as_str())
                    .collect::<Vec<_>>(),
            )
            .field(
                "open_batch_results",
                &self
                    .open_batch
                    .as_ref()
                    .map_or(0, |batch| batch.results.len()),
            )
            .field(
                "continuations",
                &self.continuations.iter().filter(|c| c.is_some()).count(),
            )
            .field("compaction", &self.compaction.is_some())
            .field("goal", &self.goal.is_some())
            .finish()
    }
}

#[derive(Clone, PartialEq)]
struct PendingCall {
    call: ToolCall,
}

/// Незакрытый пакет инструментов: имя попытки и уже полученные результаты.
#[derive(Clone, PartialEq)]
struct OpenBatch {
    results: Vec<Message>,
}

impl DialogueProjection {
    /// Пустая проекция нового диалога.
    pub fn new() -> Self {
        Self::default()
    }

    /// Добавляет запись. Неизвестные payload пропускаются, чтобы новая
    /// группа записей не ломала существующую проекцию.
    pub fn apply(&mut self, record: &Record) -> Result<(), ProjectionError> {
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
                self.commit_streaming_step();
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
                self.push_message(message);
            }
            Payload::Dialogue(DialoguePayload::SteeringAdmitted(steering)) => {
                self.commit_streaming_step();
                self.push_message(Message::Steering {
                    content: steering.text.clone(),
                });
            }
            Payload::Dialogue(DialoguePayload::QuestionAsked(asked)) => {
                self.open_question = Some(asked.question.clone());
            }
            Payload::Dialogue(DialoguePayload::QuestionAnswered(_)) => {
                self.open_question = None;
            }
            Payload::Model(ModelPayload::TextDelta(delta)) => {
                self.streaming_text.push_str(&delta.text);
            }
            Payload::Model(ModelPayload::ReasoningDelta(_)) => {}
            Payload::Model(ModelPayload::StepCompleted(step)) => {
                if let Some(text) = &step.text {
                    self.streaming_text = text.clone();
                }
                // A finished step without tool calls commits its answer;
                // a step with calls waits for their results.
                if step.finish_reason != agentor_protocol::FinishReason::ToolCalls {
                    self.commit_streaming_step();
                }
            }
            Payload::Context(ContextPayload::ContinuationUsed(used)) => {
                // Привязывается к следующему сообщению ассистента: поток
                // сообщает продолжение до завершения шага.
                self.streaming_continuation = Some((used.kind.clone(), used.state.clone()));
            }
            Payload::Context(ContextPayload::CompactionInstalled(installed)) => {
                self.compaction = Some(CompactionSnapshot {
                    covered_turns: usize::try_from(installed.covered_turns).unwrap_or(usize::MAX),
                    summary: installed.summary.clone().unwrap_or_default(),
                });
            }
            Payload::Context(ContextPayload::CompactionCleared(_)) => {
                self.compaction = None;
            }
            Payload::Goal(GoalPayload::Changed(changed)) => {
                self.goal = Some(changed.goal.clone());
            }
            Payload::Tools(ToolsPayload::Call(call)) => {
                self.streaming_calls.push(ToolCall {
                    id: call.call_id.clone(),
                    name: call.name.clone(),
                    arguments: serde_json::from_value(call.arguments.clone()).unwrap_or_default(),
                });
                self.pending_calls.insert(
                    call.call_id.clone(),
                    PendingCall {
                        call: ToolCall {
                            id: call.call_id.clone(),
                            name: call.name.clone(),
                            arguments: serde_json::from_value(call.arguments.clone())
                                .unwrap_or_default(),
                        },
                    },
                );
            }
            Payload::Tools(ToolsPayload::Result(result)) => {
                if !self.pending_calls.contains_key(&result.call_id) {
                    return Err(ProjectionError::UnexpectedToolResult {
                        call_id: result.call_id.clone(),
                    });
                }
                let message = Message::Tool(ToolResult {
                    images: Vec::new(),
                    tool_call_id: result.call_id.clone(),
                    content: content_text(&result.content),
                });
                match &mut self.open_batch {
                    Some(batch) => batch.results.push(message),
                    None => {
                        // The first result commits the streaming step: the
                        // assistant message with every call it requested.
                        let text = std::mem::take(&mut self.streaming_text);
                        let calls = std::mem::take(&mut self.streaming_calls);
                        let continuation = self.take_continuation();
                        self.history.push(Message::Assistant(AssistantMessage {
                            content: (!text.is_empty()).then_some(text),
                            tool_calls: calls,
                        }));
                        self.continuations.push(continuation);
                        self.open_batch = Some(OpenBatch {
                            results: vec![message],
                        });
                    }
                }
                self.pending_calls.remove(&result.call_id);
                self.close_batch_if_complete();
            }
            // Чужие группы пропускаются: проекция разбирает только свою.
            _ => {}
        }
        Ok(())
    }

    /// Пакет закрыт, когда на каждый его вызов есть результат.
    fn close_batch_if_complete(&mut self) {
        if let Some(batch) = &self.open_batch
            && self.pending_calls.is_empty()
        {
            let OpenBatch { results } = batch.clone();
            for result in results {
                self.push_message(result);
            }
            self.open_batch = None;
        }
    }

    /// Завершает шаг модели без вызовов: текст ассистента входит в историю,
    /// когда шаг не попросил инструменты. Если вызовы записаны, история
    /// ждёт их результатов.
    fn commit_streaming_step(&mut self) {
        if !self.streaming_calls.is_empty() {
            // Calls without results stay out of the history until a result
            // commits the whole step; their streamed text is superseded by
            // the assistant message committed together with the results.
            self.streaming_text.clear();
            return;
        }
        if !self.streaming_text.is_empty() {
            let text = std::mem::take(&mut self.streaming_text);
            self.push_assistant(text, std::iter::empty());
        }
    }

    fn push_assistant(&mut self, text: String, calls: impl Iterator<Item = ToolCall>) {
        let continuation = self.take_continuation();
        self.history.push(Message::Assistant(AssistantMessage {
            content: (!text.is_empty()).then_some(text),
            tool_calls: calls.collect(),
        }));
        self.continuations.push(continuation);
    }

    /// Следующее сообщение ассистента забирает ожидавшее продолжение.
    fn take_continuation(&mut self) -> Option<Continuation> {
        self.streaming_continuation
            .take()
            .map(|(kind, state)| Continuation { kind, state })
    }

    /// Добавляет сообщение и держит продолжения выровненными с историей.
    fn push_message(&mut self, message: Message) {
        self.history.push(message);
        self.continuations.push(None);
    }

    /// История для модели: только завершённые пакеты вызов/результат.
    /// Незакрытый вызов инструмента не входит; пакет с частичными
    /// результатами тоже не входит (результаты провайдер примет только
    /// вместе со всеми вызовами пакета). Пользовательский ввод до пакета
    /// сохраняется. История одинакова для живого диалога и восстановленного.
    pub fn history_for_model(&self) -> Result<&[Message], ProjectionError> {
        if !self.pending_calls.is_empty() {
            // Незакрытый шаг: вызовы без результата и всё после них в
            // историю не попадают. Пользовательский ввод до шага и уже
            // завершённые пакеты до него сохраняются.
            let last_input = self
                .history
                .iter()
                .rposition(|message| {
                    matches!(
                        message,
                        Message::User { .. } | Message::UserMedia { .. } | Message::Steering { .. }
                    )
                })
                .map_or(0, |position| position + 1);
            return Ok(&self.history[..last_input]);
        }
        Ok(&self.history)
    }

    /// Попытка активного хода: `turn_started` без парного `turn_ended`.
    pub fn open_turn(&self) -> Option<&AttemptId> {
        self.open_turn.as_ref()
    }

    /// Исход последнего завершённого хода.
    pub fn last_outcome(&self) -> Option<TurnOutcome> {
        self.outcome
    }

    /// Незакрытый вопрос: есть `question_asked` без ответа с
    /// `parent_attempt` на неё.
    pub fn open_question(&self) -> Option<&Question> {
        self.open_question.as_ref()
    }

    /// Незакрытые вызовы инструментов (без результата).
    pub fn pending_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.pending_calls.values().map(|pending| &pending.call)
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
    /// В отличие от [`Self::history_for_model`], история не отрезает ввод
    /// перед незакрытым пакетом: прерванный ход восстанавливается со всей
    /// записанной историей, а его состояние различается по `interrupted`.
    pub fn restore(&self) -> RestoredSession {
        RestoredSession {
            history: RestoredHistory {
                messages: self.history.clone(),
                continuations: self.continuations.clone(),
            },
            compaction: self.compaction.clone(),
            goal: self.goal.clone(),
            open_question: self.open_question.clone(),
            interrupted: self.interrupted_turn(),
            last_outcome: self.outcome,
        }
    }

    /// Состояние прерванного хода: различает исход, эффекты и вопрос.
    /// Ход прерван, если есть `turn_started` без `turn_ended`.
    pub fn interrupted_turn(&self) -> Option<InterruptedTurn> {
        self.open_turn.as_ref()?;
        if self.open_question.is_some() {
            return Some(InterruptedTurn::NeedsInput);
        }
        if !self.pending_calls.is_empty() {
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
    /// `continuations[i]` относится к `messages[i]`; `None` для сообщений
    /// без продолжения. Длина совпадает с `messages`.
    pub continuations: Vec<Option<Continuation>>,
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
    /// Незакрытый вопрос: ход остановлен в ожидании ответа.
    pub open_question: Option<Question>,
    /// Состояние прерванного хода, если `turn_started` не закрыт.
    pub interrupted: Option<InterruptedTurn>,
    /// Исход последнего завершённого хода.
    pub last_outcome: Option<TurnOutcome>,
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

/// Причина остановки шага в проводном виде для [`agentor_protocol::StepCompleted`].
#[allow(dead_code)]
pub fn finish_reason_wire(reason: FinishReason) -> agentor_protocol::FinishReason {
    match reason {
        FinishReason::Stop => agentor_protocol::FinishReason::Stop,
        FinishReason::ToolCalls => agentor_protocol::FinishReason::ToolCalls,
        FinishReason::Length => agentor_protocol::FinishReason::Length,
        FinishReason::ContentFilter => agentor_protocol::FinishReason::ContentFilter,
        FinishReason::Other => agentor_protocol::FinishReason::Other,
    }
}
