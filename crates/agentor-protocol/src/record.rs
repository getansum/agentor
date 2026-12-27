//! Каталог записей ленты сессии и их идентификаторов
//! (docs/session-event-log.md).
//!
//! Состояние сессии — упорядоченный набор записей: новое добавляется,
//! старое не переписывается. [`Record`] идентифицируется парой
//! [`SessionRef`] + `seq`; позиция и токен конкурентного доступа живут в
//! хранилище среды ([`agentor-storage`], схема `session_records`), а не в
//! записи. Здесь определено, какие записи и идентификаторы существуют:
//! [`RecordKind`] и payload-группы объявлены `#[non_exhaustive]`, проекция
//! разбирает только свою группу и пропускает чужие, поэтому новый вид
//! записи не требует правок во всех крейтах.
//!
//! Запись — данные, а не срок действия попытки: принадлежность попытке
//! задаёт [`AttemptId`], её завершение — `parent_attempt_id` в записях,
//! отвечающих на вопрос или продолжающих остановку.
//!
//! [`agentor-storage`]: https://docs.rs/agentor-storage

use serde::{Deserialize, Serialize};
use std::fmt;

use crate::{
    ExternalActionExecution, ExternalActionKind, ExternalActionStatus, Question, QuestionId,
    TaskProjection, WorkItemPublication,
};

/// Позиция записи в ленте сессии: порядок внутри диалога, не время.
/// Прежние `attempt`/`revision` из внешних действий не заменяют `seq`.
#[derive(
    Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct RecordSeq(pub u64);

/// Устойчивая ссылка на ленту: хранилище среды подтверждает, что диалог
/// с таким ID существует. `seq` назначается хранилищем при добавлении.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SessionRef {
    /// [`crate::SessionRef::conversation`] в хранилище среды.
    pub conversation: String,
    pub seq: RecordSeq,
}

impl SessionRef {
    /// Ссылка на позицию в диалоге хранилища среды.
    pub fn new(conversation: impl Into<String>, seq: RecordSeq) -> Self {
        Self {
            conversation: conversation.into(),
            seq,
        }
    }
}

impl fmt::Display for SessionRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}#{}", self.conversation, self.seq.0)
    }
}

/// Попытка хода, внешнего эффекта или вопроса. Связывает записи одной
/// попытки: ответ на вопрос и продолжение после остановки ссылаются на
/// попытку через `parent_attempt`, заменяя связи `parent_id` прежних
/// таблиц `external_actions`.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AttemptId(pub String);

impl AttemptId {
    /// Непустой идентификатор без NUL; формат задаёт runtime.
    pub fn new(id: impl Into<String>) -> Result<Self, RecordError> {
        let id = id.into();
        if id.is_empty() || id.contains('\0') {
            return Err(RecordError::InvalidAttemptId);
        }
        Ok(Self(id))
    }

    /// Возвращает идентификатор без нормализации.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AttemptId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Ошибка валидации записи.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordError {
    /// Пустой идентификатор попытки или идентификатор с NUL.
    InvalidAttemptId,
}

impl fmt::Display for RecordError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAttemptId => {
                formatter.write_str("attempt ID must be nonempty and must not contain NUL")
            }
        }
    }
}

impl std::error::Error for RecordError {}

/// Одна запись ленты сессии. Хранится с `seq` и меткой времени; полезная
/// нагрузка — одна из payload-групп ниже.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// Сериализованная ссылка [`SessionRef`] (диалог и позиция).
    pub session: SessionRefWire,
    pub at_ms: i64,
    pub kind: RecordKind,
    /// Попытка хода, эффекта или вопроса, к которой относится запись.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<AttemptId>,
    /// Попытка, которую завершает эта запись: ответ на вопрос,
    /// продолжение после остановки, результат эффекта.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_attempt: Option<AttemptId>,
    pub payload: Payload,
}

/// Ссылка на диалог и позицию в проводном виде (форма хранилища среды).
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct SessionRefWire {
    pub conversation: String,
    pub seq: RecordSeq,
}

impl From<&SessionRef> for SessionRefWire {
    fn from(value: &SessionRef) -> Self {
        Self {
            conversation: value.conversation.clone(),
            seq: value.seq,
        }
    }
}

impl SessionRefWire {
    /// Возвращает ссылку без нормализации.
    pub fn as_ref(&self) -> SessionRef {
        SessionRef {
            conversation: self.conversation.clone(),
            seq: self.seq,
        }
    }
}

/// Объявляет виды записей одной таблицей: вариант и его имя на проводе.
macro_rules! record_kinds {
    ($($(#[$doc:meta])* $kind:ident => $name:literal,)+) => {
        /// Вид записи. Объявлен `#[non_exhaustive]`: неизвестные виды пропускаются,
        /// а не ломают проекцию.
        #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
        #[non_exhaustive]
        pub enum RecordKind {
            $($(#[$doc])* #[serde(rename = $name)] $kind,)+
        }

        impl RecordKind {
            /// Все виды, в порядке объявления.
            pub const ALL: &[Self] = &[$(Self::$kind),+];

            /// Имя вида на проводе; то же, что в сериализации.
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$kind => $name,)+
                }
            }
        }
    };
}

record_kinds! {
    TurnStarted => "turn_started",
    TurnEnded => "turn_ended",
    UserMessage => "user_message",
    SteeringAdmitted => "steering_admitted",
    ReplyEdited => "reply_edited",
    QuestionAsked => "question_asked",
    QuestionAnswered => "question_answered",
    /// Вопрос снят: ход прерван, продолжать с него нечего.
    QuestionDismissed => "question_dismissed",
    /// Запрос к модели начат: точка, с которой ход можно продолжить.
    ModelStepStarted => "model_step_started",
    AssistantText => "assistant_text",
    AssistantReasoning => "assistant_reasoning",
    AssistantMessage => "assistant_message",
    ToolCall => "tool_call",
    ToolResult => "tool_result",
    /// Полные настройки сессии: состояние каталога.
    SettingsSaved => "settings_saved",
    ContinuationUsed => "continuation_used",
    RewindCreated => "rewind_created",
    CompactionInstalled => "compaction_installed",
    CompactionCleared => "compaction_cleared",
    GoalChanged => "goal_changed",
    CommandQueued => "command_queued",
    CommandEdited => "command_edited",
    CommandRemoved => "command_removed",
    CommandDispatched => "command_dispatched",
    CommandCancelled => "command_cancelled",
    /// Правимая очередь ввода диалога целиком.
    InputSaved => "input_saved",
    /// Очередь следующих ходов клиента целиком.
    FollowUpsSaved => "follow_ups_saved",
    TasksSaved => "tasks_saved",
    TaskInterrupted => "task_interrupted",
    /// Открыт ручной запуск сценария.
    WorkflowOpened => "workflow_opened",
    WorkflowAdvanced => "workflow_advanced",
    WorkflowClosed => "workflow_closed",
    EffectStarted => "effect_started",
    EffectFinished => "effect_finished",
    EffectOutput => "effect_output",
    AgentStarted => "agent_started",
    AgentFinished => "agent_finished",
    TeamSaved => "team_saved",
    /// Наблюдения хода поставлены в очередь на запись в память.
    MemoryCaptureQueued => "memory_capture_queued",
    /// Память приняла наблюдения хода.
    MemoryCaptureDelivered => "memory_capture_delivered",
}

impl fmt::Display for RecordKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Лента и состояние сессии на один момент.
#[derive(Clone, Debug, PartialEq)]
pub struct Timeline {
    /// Позиция последней прочитанной записи: следующее чтение — после неё.
    pub head: RecordSeq,
    pub records: Vec<Record>,
    pub state: crate::SessionState,
}

/// Что получает подписчик сессии: сначала лента целиком, затем каждая новая
/// запись по порядку и каждое изменение состояния.
#[derive(Clone, Debug, PartialEq)]
pub enum TimelineUpdate {
    Timeline(Box<Timeline>),
    Record(Box<Record>),
    State(Box<crate::SessionState>),
}

/// Полезная нагрузка записи. Группа объявлена `#[non_exhaustive]`:
/// проекция разбирает только свою группу и пропускает чужие, поэтому
/// новая группа не требует правок во всех крейтах.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "group", content = "payload", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Payload {
    /// Ход: границы и исходы. `turn_ended` несёт [`TurnEnded`] с причиной.
    Turn(TurnPayload),
    /// Пользователь и вопросы.
    Dialogue(DialoguePayload),
    /// Модель: дельты, итоги шага, продолжение и расход.
    Model(ModelPayload),
    /// Инструменты: вызов и результат, включая ссылки на файлы.
    Tools(ToolsPayload),
    /// Контекст: настройки, навыки, отчёт о контексте, компакция.
    Context(ContextPayload),
    /// Цель.
    Goal(GoalPayload),
    /// Очередь команд.
    Queue(QueuePayload),
    /// Задачи и пробуждения.
    Tasks(TasksPayload),
    /// Ручной запуск сценария.
    Workflow(WorkflowPayload),
    /// Действия вовне: намерение и исход внешнего эффекта.
    Effect(EffectPayload),
    /// Сабагенты: у владельца; сам сабагент хранится как обычная сессия.
    Agents(AgentsPayload),
    /// Команда: изменения состава, входящих и доски.
    Team(TeamPayload),
    /// Доставка наблюдений хода в память проекта.
    Memory(MemoryPayload),
}

/// Записи группы «Ход».
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TurnPayload {
    Started(TurnStarted),
    Ended(TurnEnded),
}

/// Начало хода.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnStarted {
    /// Прерванный ход определяется как `turn_started` без `turn_ended`.
    pub attempt: AttemptId,
    /// Попытка, под которой ход начат: принятая команда очереди.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_attempt: Option<AttemptId>,
    /// Сохранённый вопрос, с которого ход продолжается.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continues: Option<QuestionId>,
    /// Исполнитель хода: экземпляр агента в команде.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<String>,
    /// Команда очереди runtime, принявшего ход.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<u64>,
    /// Цель и её ревизия, под которыми ход начат.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<(u64, u64)>,
}

impl TurnStarted {
    /// Начало хода без связей: только попытка.
    pub fn new(attempt: AttemptId) -> Self {
        Self {
            attempt,
            parent_attempt: None,
            continues: None,
            executor: None,
            command: None,
            goal: None,
        }
    }
}

/// Итог хода.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnEnded {
    pub outcome: TurnOutcome,
}

/// Исход хода. Объявлен `#[non_exhaustive]`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TurnOutcome {
    /// Ход завершился: модель закончила ответ без инструментов.
    Completed,
    /// Пользователь отменил ход.
    Cancelled,
    /// Ошибка хода; детали — в записи эффекта или модели.
    Failed,
    /// Пауза с незакрытым вопросом; ответ ссылается на попытку через
    /// `parent_attempt`.
    WaitingForInput,
    /// Продолжение оборвалось после вызова инструмента, не сохранив новую
    /// точку: операции могли выполниться.
    EffectsUnconfirmed,
}

/// Записи группы «Диалог».
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum DialoguePayload {
    UserMessage(UserMessage),
    SteeringAdmitted(SteeringAdmitted),
    ReplyEdited(ReplyEdited),
    QuestionAsked(QuestionAsked),
    QuestionAnswered(QuestionAnswered),
    /// Вопрос больше не ждёт ни ответа, ни продолжения.
    QuestionDismissed,
}

/// Сообщение пользователя: текст или медиа-вопрос.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UserMessage {
    pub text: String,
    /// Описания изображений; содержимое лежит в локальных данных проекта.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<crate::ImageRef>,
}

/// Подсказка пользователя, принятая на границе пакета инструментов.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SteeringAdmitted {
    pub text: String,
    /// Описания изображений подсказки; содержимое лежит в локальных данных проекта.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<crate::ImageRef>,
}

/// A user-authored replacement for a saved assistant reply, on a rewind branch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReplyEdited {
    pub text: String,
    /// The opening record of the reply in the immediate source conversation.
    pub source: SessionRefWire,
}

/// Модель задала вопрос: попытка ответа завершает её через `parent_attempt`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuestionAsked {
    pub question: Question,
    /// Идентификатор вызова инструмента `question`; восстановление по нему
    /// открывает историю на границе вопроса.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub call_id: String,
    /// Было ли к ходу приложено задание исполнителя, когда он остановился
    /// на вопросе: продолжение хода не прикладывает его повторно. `None` —
    /// вопрос записан до появления поля.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignment_attached: Option<bool>,
    /// Навык, явно выбранный пользователем для этого хода: продолжение
    /// после перезапуска работает с теми же инструкциями.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<ActivatedSkill>,
}

/// Навык, активированный на ход: точная идентичность и развёрнутые
/// инструкции, как их получила модель.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivatedSkill {
    pub id: String,
    pub instructions: String,
}

/// Ответ на вопрос из [`DialoguePayload::QuestionAsked`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuestionAnswered {
    pub answer: crate::QuestionAnswer,
}

/// Записи группы «Модель».
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ModelPayload {
    /// Запрос отправляется модели.
    StepStarted(StepStarted),
    /// Дельта текста ответа; сохраняется как поток, не как итог.
    TextDelta(TextDelta),
    /// Дельта рассуждений. Хранится всегда; в запрос модели попадает,
    /// только если этого требует провайдер.
    ReasoningDelta(TextDelta),
    /// Шаг модели завершён: итоговое сообщение и метаданные.
    StepCompleted(StepCompleted),
}

/// Дельта текста или рассуждений.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TextDelta {
    pub text: String,
}

/// Шаг модели завершён.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StepCompleted {
    /// Итоговый текст ответа шага.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub finish_reason: crate::FinishReason,
    /// Расход шага, если провайдер сообщил.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::TokenUsageWire>,
    /// Причина остановки в терминах хода, если известна.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Записи группы «Инструменты».
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolsPayload {
    Call(ToolCallRecord),
    Result(ToolResultRecord),
}

/// Вызов инструмента. Результат — отдельной записью с той же попыткой.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCallRecord {
    /// Идентификатор в терминах модели; после перезапуска не возвращается
    /// провайдеру напрямую.
    pub call_id: String,
    pub name: String,
    /// JSON-объект аргументов.
    pub arguments: serde_json::Value,
}

/// Результат вызова инструмента.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolResultRecord {
    pub call_id: String,
    pub ok: bool,
    /// Содержимое или ссылка на объект в `objects/` среды.
    pub content: ToolResultContent,
    /// Краткая сводка для ленты интерфейса.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<crate::ToolSummary>,
    /// Правки файлов, сделанные вызовом: единый diff для показа.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    /// Длительность вызова в миллисекундах, если измерена.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Изображения результата: модель получает их вместе с содержимым.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<crate::ImageRef>,
}

/// Содержимое результата: текст или ссылка на содержимо-адресованный
/// объект в `objects/` среды (вывод терминала, diff, изображения).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "content", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolResultContent {
    Text {
        text: String,
    },
    /// BLAKE3-идентификатор объекта; байты в `objects/` среды.
    Object {
        id: String,
    },
    /// Текст с ссылкой на полный артефакт.
    TextWithObject {
        text: String,
        id: String,
    },
}

/// Записи группы «Контекст».
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ContextPayload {
    /// Полные настройки сессии; их вид определяет клиент каталога.
    SettingsSaved(SettingsSaved),
    ContinuationUsed(ContinuationUsed),
    RewindCreated(RewindCreated),
    CompactionInstalled(CompactionInstalled),
    CompactionCleared(CompactionCleared),
}

/// Полные настройки сессии для повторного открытия.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingsSaved {
    pub settings: serde_json::Value,
}

/// Непрозрачное состояние провайдера, выданное вместе с сообщением ассистента,
/// которое зафиксировано после этой записи. Восстановление возвращает его этому
/// сообщению.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContinuationUsed {
    /// Вид адаптера и версия формата, понимающие `state`. На проводе —
    /// `adapter`: имя `kind` в записи занято видом нагрузки.
    #[serde(rename = "adapter")]
    pub kind: String,
    /// Непрозрачно для хранилища и свёртки.
    pub state: serde_json::Value,
}

/// Provenance of an independent dialogue created by rewinding a saved message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RewindCreated {
    /// Original conversation and the opening record of the selected message.
    pub source: SessionRefWire,
    /// Original catalog number, unique within the workspace and never reused.
    pub source_number: i64,
    /// Whether the selected message was retained.
    pub through: bool,
}

/// Установлена компакция истории.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompactionInstalled {
    /// Сколько первых сообщений истории закрыто сводкой. Граница может
    /// проходить внутри хода, но не между вызовом инструмента и результатом.
    pub covered_messages: u64,
    /// Текст сводки без заголовка запроса модели; восстановление
    /// возвращает его как есть.
    pub summary: String,
}

/// Сводка компакции снята.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompactionCleared {}

/// Запись группы «Цель».
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum GoalPayload {
    Changed(GoalChanged),
}

/// Цель сессии изменилась: создана, пересмотрена, изменён статус.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GoalChanged {
    /// Сериализованная цель; свёртка передаёт её в запрос модели.
    pub goal: serde_json::Value,
}

/// Записи группы «Очередь».
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum QueuePayload {
    Queued(CommandQueued),
    Edited(CommandEdited),
    Removed(CommandRemoved),
    Dispatched(CommandDispatched),
    Cancelled(CommandCancelled),
    /// Полное состояние правимой очереди ввода.
    InputSaved(QueueSaved),
    /// Полное состояние очереди следующих ходов клиента.
    FollowUpsSaved(QueueSaved),
}

/// Команда поставлена в очередь.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommandQueued {
    pub command_id: crate::CommandId,
    pub command: crate::SessionCommand,
}

/// Команда в очереди изменена.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommandEdited {
    pub command_id: crate::CommandId,
    pub command: crate::SessionCommand,
}

/// Проводное состояние очереди: полезная нагрузка последней записи группы
/// «Очередь» (queued/edited/dispatched/removed/cancelled).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum QueueState {
    Queued(CommandQueued),
    Edited(CommandEdited),
    Removed(CommandRemoved),
    Dispatched(CommandDispatched),
    Cancelled(CommandCancelled),
}

/// Команда удалена из очереди.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommandRemoved {
    pub command_id: crate::CommandId,
}

/// Команда отправлена в исполнение.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommandDispatched {
    pub command_id: crate::CommandId,
}

/// Команда отменена до исполнения.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommandCancelled {
    pub command_id: crate::CommandId,
}

/// Записи группы «Задачи».
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TasksPayload {
    Saved(TasksSaved),
    Interrupted(TaskInterrupted),
}

/// Сохранён перечень и состояние задач сессии (полный снимок или дельта).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TasksSaved {
    pub tasks: Vec<TaskProjection>,
}

/// Задача прервана при остановке; процессы после перезапуска не живут.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskInterrupted {
    pub task: TaskProjection,
}

/// Записи группы «Сценарии»: ручной запуск, который ведёт пользователь.
/// Открытый запуск — последняя `workflow_opened` без `workflow_closed` после
/// неё, его состояние — свёртка переходов между ними.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum WorkflowPayload {
    Opened(WorkflowOpened),
    Advanced(WorkflowAdvanced),
    Closed(WorkflowClosed),
}

/// Открыт запуск сценария.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkflowOpened {
    /// Определение графа целиком: файл сценария мог измениться. Формой
    /// владеет `agentor-workflows`.
    pub definition: serde_json::Value,
}

/// Запуск принял переход: шаг начат или завершён с результатом.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkflowAdvanced {
    /// Формой владеет `agentor-workflows`.
    pub transition: serde_json::Value,
}

/// Запуск закрыт или отброшен.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkflowClosed {}

/// Записи группы «Эффекты».
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum EffectPayload {
    Started(EffectStarted),
    Finished(EffectFinished),
    Output(EffectOutput),
}

/// Внешнее действие началось: намерение зафиксировано до запуска и
/// содержит всё, что о попытке известно заранее. Отсутствие
/// [`EffectPayload::Finished`] означает «исход неизвестен». Родительская
/// попытка — поле `parent_attempt` записи, а не полезной нагрузки.
///
/// Поле рода называется `effect_kind`, а не `kind`: `EffectPayload`
/// различает варианты тегом `kind`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EffectStarted {
    pub attempt: AttemptId,
    #[serde(rename = "effect_kind")]
    pub kind: ExternalActionKind,
    pub execution: ExternalActionExecution,
    /// Исполнитель: экземпляр воркера, профиль шага сценария.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<String>,
    /// Команда очереди runtime, принявшего попытку.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call: Option<String>,
    /// Вопрос, на который попытка отвечает.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<QuestionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication: Option<WorkItemPublication>,
    /// Цель и её ревизия, под которыми попытка запущена.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<(u64, u64)>,
    /// Диалог воркера в среде, если попытка — ход воркера.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
}

/// Внешнее действие завершилось: исход записан отдельно от запуска.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EffectFinished {
    pub attempt: AttemptId,
    pub status: ExternalActionStatus,
    /// Начало ответа воркера; полный текст — в его диалоге.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    /// Вопрос, который попытка открыла.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_question: Option<QuestionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_reason: Option<String>,
}

/// Сохранённый поток вывода попытки: байты лежат объектом среды.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EffectOutput {
    pub attempt: AttemptId,
    /// Имя потока: `stdout`, `stderr`, `reply`.
    pub stream: String,
    /// Идентификатор объекта среды с байтами потока.
    pub object: String,
    pub bytes: u64,
    /// Поток сохранён целиком, без потери байтов.
    pub complete: bool,
}

/// Записи группы «Сабагенты».
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum AgentsPayload {
    Started(AgentStarted),
    Finished(AgentFinished),
    /// Долговечные данные открытия воркера или связь с запуском владельца.
    Saved(AgentSaved),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentSaved {
    pub state: serde_json::Value,
}

/// Делегированный агент запущен; его история — отдельная сессия.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentStarted {
    pub agent_id: String,
    /// Диалог сабагента в хранилище среды, если он сохраняется.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
}

/// Делегированный агент завершился.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentFinished {
    pub agent_id: String,
}

/// Записи группы «Команда».
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TeamPayload {
    Saved(TeamSaved),
}

/// Периодический снимок состояния команды.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TeamSaved {
    pub state: serde_json::Value,
}

/// Начало запроса к модели.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepStarted {
    /// Условия, при которых прерванный здесь ход продолжается без повторной
    /// отправки ввода и вызовов. `None` — клиент не продолжает такие ходы.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<ResumePoint>,
}

/// Условия запроса, которые должны совпасть при продолжении.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumePoint {
    pub model: String,
    /// Политика разрешений хода.
    pub policy: String,
    /// Ход был привязан к заданию цели.
    pub assignment: bool,
    /// Навык, явно включённый пользователем в этом ходе.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<ActivatedSkill>,
}

/// Очередь целиком: содержимое принадлежит её владельцу.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueueSaved {
    pub state: serde_json::Value,
}

/// Доставка наблюдений хода в память.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum MemoryPayload {
    CaptureQueued(CaptureQueued),
    CaptureDelivered(CaptureDelivered),
}

/// Наблюдения завершённого хода, прошедшие политику памяти.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaptureQueued {
    /// Область памяти, которой предназначены наблюдения.
    pub scope: String,
    pub intent: serde_json::Value,
}

/// Память приняла или окончательно отклонила наблюдения записи `capture`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureDelivered {
    pub capture: RecordSeq,
}
