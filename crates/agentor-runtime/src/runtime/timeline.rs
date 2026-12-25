//! Запись хода в ленту среды и чтение ленты
//! (docs/session-event-log.md, этап 3 на хранилище Agentor Environment).
//!
//! Лента сессии — [`SessionTape`]: одна реализация записи, чтения и
//! подписки для хода, инструментов и команды. Здесь — то, что добавляет к
//! ней ход: [`TurnRecorder`] пишет диалог хода и связывает записи с его
//! попыткой, [`TurnTimeline`] пишет состояния сессии вокруг хода.
//!
//! Границы хода (`turn_started`, `turn_ended`) и намерения внешних действий
//! пишет область попыток ([`agentor_session_store::ExternalActions`]): их отказ —
//! ошибка хода. Каждая запись хода несёт `attempt_id`. Прерванный ход
//! (`turn_started` без `turn_ended`) различается записями: исход неизвестен,
//! эффекты не подтверждены (незакрытый вызов инструмента), нужен ответ
//! (незакрытый вопрос).

use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use agentor_core::{AcceptedStep, TurnEvent};
use agentor_model::{FinishReason, ToolResult};
use agentor_protocol::{
    AttemptId, ContextPayload, ContinuationUsed, DialoguePayload, ImageRef, ModelPayload, Payload,
    QuestionAnswer, QuestionAnswered, QuestionAsked, ResumePoint, SteeringAdmitted, StepCompleted,
    StepStarted, TextDelta, TokenUsageWire, ToolCallRecord, ToolResultContent, ToolResultRecord,
    ToolsPayload, UserMessage,
};
use agentor_session_store::{SessionTape, TapeEntry, TapeError};
use agentor_storage::Seq;

pub use agentor_protocol::RecordKind;

use crate::execution::ResultDetail;

/// Лента одной сессии для состояний вокруг хода. Клон разделяет соединение со
/// средой; отказ записи публикуется предупреждением и даёт `None`.
#[derive(Clone)]
pub struct TurnTimeline {
    tape: SessionTape,
}

impl TurnTimeline {
    /// Лента сессии для компонентов, которым отказ записи — ошибка
    /// (попытки, команда, диагностика).
    pub fn tape(&self) -> &SessionTape {
        &self.tape
    }

    /// Лента хода поверх уже открытой ленты сессии.
    pub fn of(tape: SessionTape) -> Self {
        Self { tape }
    }

    /// Добавляет запись. Ошибка даёт `None`: ход продолжается.
    pub fn append(&self, kind: RecordKind, payload: Payload) -> Option<Seq> {
        self.append_linked(kind, None, None, payload)
    }

    /// Добавляет запись с попыткой и родительской попыткой.
    pub fn append_linked(
        &self,
        kind: RecordKind,
        attempt: Option<AttemptId>,
        parent_attempt: Option<AttemptId>,
        payload: Payload,
    ) -> Option<Seq> {
        self.tape
            .append(kind, attempt.as_ref(), parent_attempt.as_ref(), &payload)
            .inspect_err(|error| {
                agentor_diagnostics::warn!(event = "tape_record_not_saved", %kind, %error);
            })
            .ok()
    }

    /// Записывает значение состояния и запись ленты одной транзакцией
    /// (кэш `session_state` обновляется вместе с `records` в storage).
    /// `state_kind` — вид состояния; полезная нагрузка совпадает с записью.
    pub fn put_state(
        &self,
        state_kind: &str,
        attempt: Option<AttemptId>,
        parent_attempt: Option<AttemptId>,
        payload: Payload,
    ) -> Option<Seq> {
        self.tape
            .save_state_linked(
                state_kind,
                attempt.as_ref(),
                parent_attempt.as_ref(),
                &payload,
            )
            .inspect_err(|error| {
                agentor_diagnostics::warn!(event = "tape_state_not_saved", state_kind, %error);
            })
            .ok()
    }
}

/// Поток пишется порциями: не чаще этого интервала, если порция мала.
const DELTA_INTERVAL: Duration = Duration::from_millis(100);
/// Порция такого размера пишется сразу.
const DELTA_BYTES: usize = 4 * 1024;

/// Вид потока, который накапливает буфер.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stream {
    Text,
    Reasoning,
}

/// Связывает наблюдения хода с его попыткой. Попытку хода начинает и
/// завершает область попыток; recorder получает её идентификатор и несёт его
/// в каждой записи хода.
///
/// Лента — источник восстановления, поэтому отказ записи возвращается
/// вызывающему и останавливает ход. Поток текста и рассуждений копится до
/// [`DELTA_INTERVAL`] или [`DELTA_BYTES`]; любая другая запись сначала
/// сбрасывает накопленное, а перед исходом хода вызывается [`Self::flush`].
/// Если модель замолчала, накопленное записывает таймер.
pub struct TurnRecorder {
    tape: SessionTape,
    attempt: Option<AttemptId>,
    stream: Arc<Mutex<StreamBuffer>>,
    delta_interval: Duration,
}

/// Ещё не записанная часть потока. Её делят recorder и его таймер.
struct StreamBuffer {
    pending: Option<(Stream, String)>,
    flushed: Instant,
    /// Таймер уже ждёт, чтобы записать накопленное.
    scheduled: bool,
    /// Отказ записи по таймеру; его получает следующий вызов recorder.
    failed: Option<TapeError>,
}

impl StreamBuffer {
    fn flush(&mut self, tape: &SessionTape, attempt: Option<&AttemptId>) -> Result<(), TapeError> {
        if let Some(error) = self.failed.take() {
            return Err(error);
        }
        let Some((stream, text)) = self.pending.take() else {
            return Ok(());
        };
        self.flushed = Instant::now();
        let delta = TextDelta { text };
        let (kind, payload) = match stream {
            Stream::Text => (RecordKind::AssistantText, ModelPayload::TextDelta(delta)),
            Stream::Reasoning => (
                RecordKind::AssistantReasoning,
                ModelPayload::ReasoningDelta(delta),
            ),
        };
        tape.append(kind, attempt, None, &Payload::Model(payload))
            .map(|_| ())
    }
}

fn locked(buffer: &Mutex<StreamBuffer>) -> MutexGuard<'_, StreamBuffer> {
    buffer.lock().unwrap_or_else(PoisonError::into_inner)
}

impl TurnRecorder {
    /// Recorder без попытки: записи вне хода.
    pub fn new(tape: SessionTape) -> Self {
        Self {
            tape,
            attempt: None,
            stream: Arc::new(Mutex::new(StreamBuffer {
                pending: None,
                flushed: Instant::now(),
                scheduled: false,
                failed: None,
            })),
            delta_interval: DELTA_INTERVAL,
        }
    }

    /// Порции потока не зависят от реальных часов: их делят только размер и
    /// соседние записи.
    #[cfg(test)]
    pub(super) fn without_delta_interval(mut self) -> Self {
        self.delta_interval = Duration::MAX;
        self
    }

    /// Ход начат: его записи несут `attempt`.
    pub fn turn_started(&mut self, attempt: AttemptId) {
        self.attempt = Some(attempt);
    }

    /// Ввод пользователя, начавший ход.
    pub fn user_message(&mut self, text: &str, images: &[ImageRef]) -> Result<(), TapeError> {
        self.write(
            RecordKind::UserMessage,
            Payload::Dialogue(DialoguePayload::UserMessage(UserMessage {
                text: text.to_owned(),
                images: images.to_vec(),
            })),
        )
    }

    /// Подсказка, принятая на границе пакета.
    pub fn steering_admitted(&mut self, text: &str, images: &[ImageRef]) -> Result<(), TapeError> {
        self.write(
            RecordKind::SteeringAdmitted,
            Payload::Dialogue(DialoguePayload::SteeringAdmitted(SteeringAdmitted {
                text: text.to_owned(),
                images: images.to_vec(),
            })),
        )
    }

    /// Ход остановлен на вопросе: всё, что нужно для продолжения.
    pub fn question_asked(&mut self, asked: QuestionAsked) -> Result<(), TapeError> {
        self.write(
            RecordKind::QuestionAsked,
            Payload::Dialogue(DialoguePayload::QuestionAsked(asked)),
        )
    }

    /// Ответ пользователя на вопрос: записывается попыткой, которая с него
    /// продолжается.
    pub fn question_answered(&mut self, answer: &QuestionAnswer) -> Result<(), TapeError> {
        self.write(
            RecordKind::QuestionAnswered,
            Payload::Dialogue(DialoguePayload::QuestionAnswered(QuestionAnswered {
                answer: answer.clone(),
            })),
        )
    }

    /// Ход больше не продолжается с вопроса.
    pub fn question_dismissed(&mut self) -> Result<(), TapeError> {
        self.write(
            RecordKind::QuestionDismissed,
            Payload::Dialogue(DialoguePayload::QuestionDismissed),
        )
    }

    /// Начат запрос к модели, с которого прерванный ход можно продолжить.
    pub fn step_started(&mut self, resume: ResumePoint) -> Result<(), TapeError> {
        self.write(
            RecordKind::ModelStepStarted,
            Payload::Model(ModelPayload::StepStarted(StepStarted {
                resume: Some(resume),
            })),
        )
    }

    /// Шаг модели принят диалогом: продолжение провайдера, итог шага и весь
    /// пакет его вызовов — до запуска первого инструмента.
    pub fn step_accepted(&mut self, step: AcceptedStep<'_>) -> Result<(), TapeError> {
        if let Some(continuation) = &step.message.continuation {
            self.write(
                RecordKind::ContinuationUsed,
                Payload::Context(ContextPayload::ContinuationUsed(ContinuationUsed {
                    kind: continuation.kind.clone(),
                    state: continuation.state.clone(),
                })),
            )?;
        }
        self.write(
            RecordKind::AssistantMessage,
            Payload::Model(ModelPayload::StepCompleted(StepCompleted {
                text: step.message.content.clone(),
                finish_reason: finish_reason(step.finish_reason),
                usage: step.usage.map(|usage| TokenUsageWire {
                    cached_input_tokens: usage.cached_input_tokens,
                    cost_microusd: usage.cost_microusd,
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    total_tokens: usage.total_tokens,
                }),
                model: None,
            })),
        )?;
        for call in &step.message.tool_calls {
            self.write(
                RecordKind::ToolCall,
                Payload::Tools(ToolsPayload::Call(ToolCallRecord {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: serde_json::Value::Object(call.arguments.clone()),
                })),
            )?;
        }
        Ok(())
    }

    /// Результат инструмента вошёл в диалог.
    pub fn tool_result(
        &mut self,
        result: &ToolResult,
        ok: bool,
        elapsed: Option<Duration>,
        detail: ResultDetail,
    ) -> Result<(), TapeError> {
        self.write(
            RecordKind::ToolResult,
            Payload::Tools(ToolsPayload::Result(ToolResultRecord {
                call_id: result.tool_call_id.clone(),
                ok,
                content: ToolResultContent::Text {
                    text: result.content.clone(),
                },
                summary: detail.summary,
                diff: detail.diff,
                duration_ms: elapsed
                    .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)),
                images: result.images.clone(),
            })),
        )
    }

    /// Записывает наблюдение хода. Что не меняет диалог — не пишется.
    pub(crate) fn observe(&mut self, event: &TurnEvent<'_>) -> Result<(), TapeError> {
        match event {
            TurnEvent::TextDelta(text) => self.delta(Stream::Text, text),
            TurnEvent::ReasoningDelta(text) => self.delta(Stream::Reasoning, text),
            TurnEvent::StepAccepted(step) => self.step_accepted(*step),
            // Сводка заменяет начало истории до принятия шага, который на неё
            // опирается.
            TurnEvent::Compacted(summary) => {
                self.flush()?;
                let entry = TapeEntry::compaction(Some(summary), self.attempt.as_ref())?;
                self.tape.commit(&[entry]).map(|_| ())
            }
            // Конец запроса, в том числе отказ: оборванный поток остаётся
            // на ленте.
            TurnEvent::ModelStepEnded => self.flush(),
            // Результат пишет журнал хода: ему известны подробности показа.
            TurnEvent::Compacting
            | TurnEvent::ToolStarted(_)
            | TurnEvent::ToolFinished { .. }
            | TurnEvent::ResultSubmitted { .. } => Ok(()),
        }
    }

    /// Записывает накопленную часть потока.
    pub fn flush(&mut self) -> Result<(), TapeError> {
        locked(&self.stream).flush(&self.tape, self.attempt.as_ref())
    }

    fn delta(&mut self, stream: Stream, text: &str) -> Result<(), TapeError> {
        let mut buffer = locked(&self.stream);
        if buffer
            .pending
            .as_ref()
            .is_some_and(|(kind, _)| *kind != stream)
        {
            buffer.flush(&self.tape, self.attempt.as_ref())?;
        }
        let (_, pending) = buffer
            .pending
            .get_or_insert_with(|| (stream, String::new()));
        pending.push_str(text);
        let full = pending.len() >= DELTA_BYTES;
        if full || buffer.flushed.elapsed() >= self.delta_interval {
            buffer.flush(&self.tape, self.attempt.as_ref())?;
        } else if !buffer.scheduled
            && self.delta_interval != Duration::MAX
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            buffer.scheduled = true;
            let (stream, tape) = (Arc::clone(&self.stream), self.tape.clone());
            let (attempt, interval) = (self.attempt.clone(), self.delta_interval);
            runtime.spawn(async move {
                tokio::time::sleep(interval).await;
                let mut buffer = locked(&stream);
                buffer.scheduled = false;
                buffer.failed = buffer.flush(&tape, attempt.as_ref()).err();
            });
        }
        Ok(())
    }

    fn write(&mut self, kind: RecordKind, payload: Payload) -> Result<(), TapeError> {
        self.flush()?;
        self.append(kind, &payload)
    }

    fn append(&self, kind: RecordKind, payload: &Payload) -> Result<(), TapeError> {
        self.tape
            .append(kind, self.attempt.as_ref(), None, payload)
            .map(|_| ())
    }
}

/// Причина остановки шага в проводном виде.
fn finish_reason(reason: FinishReason) -> agentor_protocol::FinishReason {
    match reason {
        FinishReason::Stop => agentor_protocol::FinishReason::Stop,
        FinishReason::ToolCalls => agentor_protocol::FinishReason::ToolCalls,
        FinishReason::Length => agentor_protocol::FinishReason::Length,
        FinishReason::ContentFilter => agentor_protocol::FinishReason::ContentFilter,
        FinishReason::Other => agentor_protocol::FinishReason::Other,
    }
}
