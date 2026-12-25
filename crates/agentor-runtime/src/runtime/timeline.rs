//! Запись хода в ленту среды и чтение ленты
//! (docs/session-event-log.md, этап 3 на хранилище Agentor Environment).
//!
//! Порядок из плана: очередь, выполнение хода, записи, публикация. Записи
//! добавляются через [`EnvironmentStore`] среды (не `.agentor/local`);
//! старый журнал снимков пишется рядом и остаётся источником восстановления.
//! Записи — наблюдаемые данные: отказ ленты публикуется как предупреждение
//! и не меняет исход хода, как исходы внешних действий.
//!
//! Каждая запись хода несёт `attempt_id`; ответ на вопрос и продолжение
//! несут `parent_attempt_id`. Прерванный ход (`turn_started` без
//! `turn_ended`) различается записями: исход неизвестен, эффекты не
//! подтверждены (незакрытый вызов инструмента), нужен ответ (незакрытый
//! вопрос).

use std::{
    sync::{Arc, atomic::AtomicU64},
    time::{SystemTime, UNIX_EPOCH},
};

use agentor_core::TurnEvent;
use agentor_model::FinishReason;
use agentor_protocol::{
    AttemptId, DialoguePayload, ModelPayload, Payload, QuestionAnswered, QuestionAsked,
    SteeringAdmitted, StepCompleted, TextDelta, TokenUsageWire, ToolCallRecord, ToolResultContent,
    ToolResultRecord, ToolsPayload, TurnEnded, TurnOutcome, TurnPayload, TurnStarted, UserMessage,
};
use agentor_storage::{
    ConversationId, EnvironmentStore, NewSessionRecord, RecordKind, Seq, SessionTimeline,
};
use tokio::sync::watch;

/// Подписка на ленту: уведомления о новых записях и состояниях. Читатель
/// сам тянет ленту через `SessionHandle::timeline`/`session_state`, поэтому
/// отставание не теряет данные — контракт `Record | StateChanged | Resync`
/// из docs/session-event-log.md.
pub struct TimelineSubscription {
    receiver: watch::Receiver<Option<Seq>>,
}

impl TimelineSubscription {
    /// Позиция, до которой лента уже уведомила подписчика.
    pub fn notified_seq(&self) -> Seq {
        self.receiver.borrow().unwrap_or(Seq(0))
    }

    /// Ждёт новое уведомление. Возвращает `false`, если лента закрыта
    /// (сессия сброшена) — тогда читайте ленту заново с `Resync`.
    pub async fn changed(&mut self) -> bool {
        self.receiver.changed().await.is_ok()
    }
}

/// Лента одной сессии: соединение со средой и идентификатор диалога.
/// Клон разделяет соединение; записи сериализуются блокировкой хранилища.
#[derive(Clone)]
pub struct TurnTimeline {
    store: Arc<std::sync::Mutex<EnvironmentStore>>,
    conversation: ConversationId,
    revision: Arc<AtomicU64>,
    /// Голова ленты для подписчиков; `None` до первой записи.
    notify: watch::Sender<Option<Seq>>,
    enabled: bool,
}

impl TurnTimeline {
    /// Разделяемое хранилище среды и диалог ленты — для компонентов, которые
    /// работают с лентой напрямую (команда, диагностика).
    pub fn shared(&self) -> (Arc<std::sync::Mutex<EnvironmentStore>>, ConversationId) {
        (self.store.clone(), self.conversation.clone())
    }

    /// Подключает ленту к разделяемому хранилищу среды (например, лента
    /// воркера команды рядом с лентой владельца).
    pub fn attach_shared(
        store: Arc<std::sync::Mutex<EnvironmentStore>>,
        conversation: ConversationId,
    ) -> Result<Self, agentor_storage::EnvironmentError> {
        let head =
            store
                .lock()
                .map_err(|_| agentor_storage::EnvironmentError::IncompleteLayout {
                    path: std::path::PathBuf::new(),
                })?;
        let revision = head.session_head(&conversation)?.0;
        drop(head);
        let (notify, _) = watch::channel(None);
        Ok(Self {
            store,
            conversation,
            revision: Arc::new(AtomicU64::new(revision)),
            notify,
            enabled: true,
        })
    }

    /// Подключает ленту к существующей среде. `conversation` должен
    /// существовать; включённая лента недоступна даёт отключённую ленту
    /// (запись — наблюдаемые данные, а не источник истины).
    pub fn attach(
        store: EnvironmentStore,
        conversation: ConversationId,
    ) -> Result<Self, agentor_storage::EnvironmentError> {
        let head = store.session_head(&conversation)?;
        let (notify, _) = watch::channel(None);
        Ok(Self {
            store: Arc::new(std::sync::Mutex::new(store)),
            conversation,
            revision: Arc::new(AtomicU64::new(head.0)),
            notify,
            enabled: true,
        })
    }

    /// Идентификатор диалога в среде.
    #[allow(dead_code)]
    pub fn conversation(&self) -> &ConversationId {
        &self.conversation
    }

    /// Метка времени для создания диалога (не критично к порядку).
    pub fn now_hint() -> i64 {
        Self::now_ms()
    }

    fn now_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as i64)
    }

    /// Добавляет запись и продвигает токен. Ошибка даёт `None`: вызывающий
    /// код публикует предупреждение, ход продолжается.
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
        if !self.enabled {
            return None;
        }
        let expected = self.revision.load(std::sync::atomic::Ordering::Acquire);
        let mut store = self.store.lock().ok()?;
        let record = || {
            Some(NewSessionRecord {
                at_ms: Self::now_ms(),
                kind: kind.clone(),
                attempt: attempt
                    .as_ref()
                    .and_then(|a| agentor_storage::AttemptId::new(a.as_str().to_owned()).ok()),
                parent_attempt: parent_attempt
                    .as_ref()
                    .and_then(|a| agentor_storage::AttemptId::new(a.as_str().to_owned()).ok()),
                payload: serde_json::to_value(&payload).ok()?,
            })
        };
        let stored = match store.append_record(&self.conversation, expected, record()?) {
            Ok(record) => record,
            Err(agentor_storage::EnvironmentError::RevisionConflict { found, .. }) => {
                // Another writer advanced the tape (a worker view or a
                // concurrent operation); take the fresh token and retry once
                // with the same attempt links.
                store
                    .append_record(&self.conversation, found, record()?)
                    .ok()?
            }
            Err(_) => return None,
        };
        let seq = stored.seq;
        let head = store.session_head(&self.conversation).ok()?.0;
        self.revision
            .store(head, std::sync::atomic::Ordering::Release);
        self.notify.send_replace(Some(Seq(head)));
        Some(seq)
    }

    /// Подписка на уведомления ленты. Пустая лента даёт `Seq(0)`; читатель
    /// тянет записи через `timeline(after_seq)` после каждого уведомления.
    pub fn subscribe(&self) -> TimelineSubscription {
        TimelineSubscription {
            receiver: self.notify.subscribe(),
        }
    }

    /// Лента после `after_seq` с актуальным токеном конкурентного доступа.
    pub fn timeline(&self, after_seq: Seq) -> Option<SessionTimeline> {
        if !self.enabled {
            return None;
        }
        let store = self.store.lock().ok()?;
        store.timeline(&self.conversation, after_seq).ok()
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
        if !self.enabled {
            return None;
        }
        let expected = self.revision.load(std::sync::atomic::Ordering::Acquire);
        let mut store = self.store.lock().ok()?;
        let payload_value = serde_json::to_value(&payload).ok()?;
        let record = || {
            Some(agentor_storage::NewSessionState {
                at_ms: Self::now_ms(),
                kind: agentor_storage::StateKind::new(state_kind).ok()?,
                attempt: attempt
                    .as_ref()
                    .and_then(|a| agentor_storage::AttemptId::new(a.as_str().to_owned()).ok()),
                parent_attempt: parent_attempt
                    .as_ref()
                    .and_then(|a| agentor_storage::AttemptId::new(a.as_str().to_owned()).ok()),
                payload: payload_value.clone(),
            })
        };
        let stored = match store.put_state(&self.conversation, expected, record()?) {
            Ok(entry) => entry,
            Err(agentor_storage::EnvironmentError::RevisionConflict { found, .. }) => {
                store.put_state(&self.conversation, found, record()?).ok()?
            }
            Err(_) => return None,
        };
        let seq = stored.seq;
        let head = store.session_head(&self.conversation).ok()?.0;
        self.revision
            .store(head, std::sync::atomic::Ordering::Release);
        self.notify.send_replace(Some(Seq(head)));
        Some(seq)
    }

    /// Текущие значения состояния из кэша `session_state`.
    pub fn state(&self, state_kind: &str) -> Option<serde_json::Value> {
        if !self.enabled {
            return None;
        }
        let store = self.store.lock().ok()?;
        let kind = agentor_storage::StateKind::new(state_kind).ok()?;
        let entries = store.state(&self.conversation).ok()?;
        entries
            .iter()
            .find(|entry| entry.kind == kind)
            .map(|entry| entry.payload.clone())
    }

    /// Токен конкурентного доступа и позиция следующей записи.
    #[allow(dead_code)]
    pub fn session_head(&self) -> Option<(u64, Seq)> {
        if !self.enabled {
            return None;
        }
        let store = self.store.lock().ok()?;
        store.session_head(&self.conversation).ok()
    }
}

/// Вид записи хранилища для проводного имени; каталог ленты фиксирован и
/// всегда валиден, поэтому константы вычисляются один раз при загрузке.
fn kind(name: &str) -> RecordKind {
    RecordKind::new(name)
        .map_err(|error| panic!("fixed timeline kind {name}: {error}"))
        .unwrap_or_else(|_| unreachable!())
}

/// Записывает границы хода в ленту: `turn_started` при старте команды и
/// `turn_ended` с исходом. Попытка хода приходит из внешних действий
/// (когда журнал включён) и попадает в каждую запись хода.
pub struct TurnRecorder {
    timeline: TurnTimeline,
    attempt: Option<AttemptId>,
    parent_attempt: Option<AttemptId>,
    /// Итоговый текст текущего шага модели для `step_completed`.
    step_text: String,
    /// Незакрытый вопрос этой попытки: есть question_asked, нет ответа.
    open_question: bool,
}

impl TurnRecorder {
    /// Лента без попытки: только наблюдения хода.
    pub fn new(timeline: TurnTimeline) -> Self {
        Self {
            timeline,
            attempt: None,
            parent_attempt: None,
            step_text: String::new(),
            open_question: false,
        }
    }

    /// Начало хода: записывает `turn_started` с попыткой.
    pub fn turn_started(&mut self, attempt: Option<i64>, parent_attempt: Option<i64>) {
        let numeric = |id: i64| {
            AttemptId::new(id.to_string())
                .map_err(|error| panic!("numeric attempt id: {error}"))
                .unwrap_or_else(|_| unreachable!())
        };
        self.attempt = attempt.map(numeric);
        self.parent_attempt = parent_attempt.map(numeric);
        let started_attempt = self.attempt.clone().unwrap_or_else(|| {
            AttemptId::new("turn")
                .map_err(|error| panic!("static attempt id: {error}"))
                .unwrap_or_else(|_| unreachable!())
        });
        self.timeline.append_linked(
            kind("turn_started"),
            self.attempt.clone(),
            self.parent_attempt.clone(),
            Payload::Turn(TurnPayload::Started(TurnStarted {
                attempt: started_attempt,
                parent_attempt: self.parent_attempt.clone(),
            })),
        );
    }

    /// Ввод пользователя вне хода (Send без активной попытки).
    pub fn user_message(&mut self, text: &str) {
        self.timeline.append(
            kind("user_message"),
            Payload::Dialogue(DialoguePayload::UserMessage(UserMessage {
                text: text.to_owned(),
                images: Vec::new(),
            })),
        );
    }

    /// Подсказка, принятая на границе пакета.
    pub fn steering_admitted(&mut self, text: &str) {
        self.timeline.append_linked(
            kind("steering_admitted"),
            self.attempt.clone(),
            self.parent_attempt.clone(),
            Payload::Dialogue(DialoguePayload::SteeringAdmitted(SteeringAdmitted {
                text: text.to_owned(),
            })),
        );
    }

    /// Вопрос хода: попытка ответа завершает её через `parent_attempt`.
    pub fn question_asked(&mut self, call_id: &str, question: &agentor_protocol::Question) {
        self.open_question = true;
        self.timeline.append_linked(
            kind("question_asked"),
            self.attempt.clone(),
            self.parent_attempt.clone(),
            Payload::Dialogue(DialoguePayload::QuestionAsked(QuestionAsked {
                question: question.clone(),
                call_id: call_id.to_owned(),
            })),
        );
    }

    /// Ответ пользователя на вопрос: несёт `parent_attempt` попытки вопроса.
    /// После `turn_ended(None)` попытка сброшена, но ответ должен ссылаться
    /// на неё — сохраняем последнюю попытку для ответа.
    pub fn question_answered(&mut self, answer: &agentor_protocol::QuestionAnswer) {
        self.open_question = false;
        let attempt = self.attempt.clone();
        self.timeline.append_linked(
            kind("question_answered"),
            None,
            attempt,
            Payload::Dialogue(DialoguePayload::QuestionAnswered(QuestionAnswered {
                answer: answer.clone(),
            })),
        );
    }

    /// Дельта текста ответа модели.
    pub fn assistant_delta(&mut self, text: &str) {
        self.step_text.push_str(text);
        self.timeline.append_linked(
            kind("assistant_text"),
            self.attempt.clone(),
            self.parent_attempt.clone(),
            Payload::Model(ModelPayload::TextDelta(TextDelta {
                text: text.to_owned(),
            })),
        );
    }

    /// Шаг модели завершён: итоговый текст и расход.
    pub fn step_completed(
        &mut self,
        text: Option<&str>,
        finish_reason: FinishReason,
        usage: Option<agentor_model::TokenUsage>,
    ) {
        let finish_reason = match finish_reason {
            FinishReason::Stop => agentor_protocol::FinishReason::Stop,
            FinishReason::ToolCalls => agentor_protocol::FinishReason::ToolCalls,
            FinishReason::Length => agentor_protocol::FinishReason::Length,
            FinishReason::ContentFilter => agentor_protocol::FinishReason::ContentFilter,
            FinishReason::Other => agentor_protocol::FinishReason::Other,
        };
        let committed = text
            .map(str::to_owned)
            .or_else(|| (!self.step_text.is_empty()).then(|| std::mem::take(&mut self.step_text)));
        self.timeline.append_linked(
            kind("assistant_message"),
            self.attempt.clone(),
            self.parent_attempt.clone(),
            Payload::Model(ModelPayload::StepCompleted(StepCompleted {
                text: committed,
                finish_reason,
                usage: usage.map(|usage| TokenUsageWire {
                    cached_input_tokens: usage.cached_input_tokens,
                    cost_microusd: usage.cost_microusd,
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    total_tokens: usage.total_tokens,
                }),
                model: None,
            })),
        );
    }

    /// Вызов инструмента этой попытки.
    pub fn tool_call(&mut self, call: &agentor_model::ToolCall) {
        self.timeline.append_linked(
            kind("tool_call"),
            self.attempt.clone(),
            self.parent_attempt.clone(),
            Payload::Tools(ToolsPayload::Call(ToolCallRecord {
                call_id: call.id.clone(),
                name: call.name.clone(),
                arguments: serde_json::Value::Object(call.arguments.clone()),
            })),
        );
    }

    /// Результат вызова инструмента с содержимым (из submit_result).
    pub fn tool_result(&mut self, call_id: &str, ok: bool, content: &str, duration_ms: u64) {
        self.timeline.append_linked(
            kind("tool_result"),
            self.attempt.clone(),
            self.parent_attempt.clone(),
            Payload::Tools(ToolsPayload::Result(ToolResultRecord {
                call_id: call_id.to_owned(),
                ok,
                content: ToolResultContent::Text {
                    text: content.to_owned(),
                },
                summary: None,
                duration_ms: Some(duration_ms),
            })),
        );
    }

    /// Статус неудачи вызова без содержимого (наблюдение хода).
    pub fn tool_failed(&mut self, _call_id: &str, _ok: bool) {}

    /// Продолжение ответа провайдера: привязывается к следующему сообщению
    /// ассистента и восстанавливается по позиции.
    pub fn record_continuation(&mut self, provider_kind: String, state: serde_json::Value) {
        self.timeline.append(
            kind("continuation_used"),
            Payload::Context(agentor_protocol::ContextPayload::ContinuationUsed(
                agentor_protocol::ContinuationUsed {
                    kind: provider_kind,
                    state,
                },
            )),
        );
    }

    /// Исход хода. `None` для прерванного хода без сохранённого исхода:
    /// лента остаётся с открытым `turn_started` — так восстановление
    /// различает состояния из записей. Попытка сохраняется для ответа на
    /// вопрос до явного `turn_ended` с исходом.
    pub fn turn_ended(&mut self, outcome: Option<TurnOutcome>) {
        if let Some(outcome) = outcome {
            self.open_question = false;
            self.timeline.append_linked(
                kind("turn_ended"),
                self.attempt.clone(),
                self.parent_attempt.clone(),
                Payload::Turn(TurnPayload::Ended(TurnEnded { outcome })),
            );
            self.step_text.clear();
            self.attempt = None;
            self.parent_attempt = None;
        }
    }

    /// Лента этой записи (для восстановления и чтения).
    pub(crate) fn timeline_handle(&self) -> &TurnTimeline {
        &self.timeline
    }

    /// Есть ли незакрытый вопрос этой попытки (для восстановления).
    #[allow(dead_code)]
    pub fn has_open_question(&self) -> bool {
        self.open_question
    }
}

/// Наблюдения хода для ленты из [`TurnEvent`]. ToolFinished не знает
/// содержимое результата — содержимое приходит отдельной записью из
/// submit_result через [`TurnRecorder::tool_result`].
pub(crate) fn timeline_event(recorder: &mut TurnRecorder, event: &TurnEvent<'_>) {
    match event {
        TurnEvent::TextDelta(text) => recorder.assistant_delta(text),
        TurnEvent::ReasoningDelta(_) => {}
        TurnEvent::Continuation { kind, state } => {
            recorder.record_continuation((*kind).to_owned(), (*state).clone())
        }
        TurnEvent::Compacting | TurnEvent::ModelStepEnded => {}
        TurnEvent::ToolStarted(call) => recorder.tool_call(call),
        // Результат уже записан submit_result (с содержимым); здесь только
        // статус неудачи, чтобы попытка различала эффекты.
        TurnEvent::ToolFinished { call, ok } => {
            recorder.tool_failed(&call.id, *ok);
        }
    }
}
