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

use crate::{ExternalActionStatus, Question, TaskProjection};

/// Позиция записи в ленте сессии: порядок внутри диалога, не время.
/// Прежние `attempt`/`revision` из внешних действий не заменяют `seq`.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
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

/// Вид записи. Объявлен `#[non_exhaustive]`: неизвестные виды пропускаются,
/// а не ломают проекцию. Имя сериализуется как `snake_case`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RecordKind {
    TurnStarted,
    TurnEnded,
    UserMessage,
    SteeringAdmitted,
    QuestionAsked,
    QuestionAnswered,
    AssistantText,
    AssistantReasoning,
    AssistantMessage,
    ToolCall,
    ToolResult,
    SettingsChanged,
    SkillsChanged,
    ContextReported,
    ContinuationUsed,
    CompactionInstalled,
    CompactionCleared,
    ProjectMemoryChanged,
    PermissionRequested,
    PermissionDecided,
    TitleChanged,
    GoalChanged,
    CommandQueued,
    CommandEdited,
    CommandRemoved,
    CommandDispatched,
    CommandCancelled,
    TasksSaved,
    TaskInterrupted,
    WorkflowChanged,
    EffectStarted,
    EffectFinished,
    AgentStarted,
    AgentFinished,
    TeamChanged,
    TeamSaved,
}

impl RecordKind {
    /// Имя вида в проводном виде; совпадает с сериализацией `snake_case`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TurnStarted => "turn_started",
            Self::TurnEnded => "turn_ended",
            Self::UserMessage => "user_message",
            Self::SteeringAdmitted => "steering_admitted",
            Self::QuestionAsked => "question_asked",
            Self::QuestionAnswered => "question_answered",
            Self::AssistantText => "assistant_text",
            Self::AssistantReasoning => "assistant_reasoning",
            Self::AssistantMessage => "assistant_message",
            Self::ToolCall => "tool_call",
            Self::ToolResult => "tool_result",
            Self::SettingsChanged => "settings_changed",
            Self::SkillsChanged => "skills_changed",
            Self::ContextReported => "context_reported",
            Self::ContinuationUsed => "continuation_used",
            Self::CompactionInstalled => "compaction_installed",
            Self::CompactionCleared => "compaction_cleared",
            Self::ProjectMemoryChanged => "project_memory_changed",
            Self::PermissionRequested => "permission_requested",
            Self::PermissionDecided => "permission_decided",
            Self::TitleChanged => "title_changed",
            Self::GoalChanged => "goal_changed",
            Self::CommandQueued => "command_queued",
            Self::CommandEdited => "command_edited",
            Self::CommandRemoved => "command_removed",
            Self::CommandDispatched => "command_dispatched",
            Self::CommandCancelled => "command_cancelled",
            Self::TasksSaved => "tasks_saved",
            Self::TaskInterrupted => "task_interrupted",
            Self::WorkflowChanged => "workflow_changed",
            Self::EffectStarted => "effect_started",
            Self::EffectFinished => "effect_finished",
            Self::AgentStarted => "agent_started",
            Self::AgentFinished => "agent_finished",
            Self::TeamChanged => "team_changed",
            Self::TeamSaved => "team_saved",
        }
    }
}

impl fmt::Display for RecordKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Уведомление подписчика ленты: запись или изменение состояния.
/// Запись беседы фильтруется: служебные группы приходят как
/// [`TimelineNotice::StateChanged`], содержимое читается через состояние.
#[derive(Clone, Debug, PartialEq)]
pub enum TimelineNotice {
    /// Новая запись с содержимым для клиента (диалог, модель, инструменты,
    /// вопрос, разрешение).
    Record(Box<Record>),
    /// Обновилось состояние `state_kind` (очередь, задачи, цель,
    /// компакция, продолжение); значение читается отдельно.
    StateChanged(String),
}

/// Начальная порция подписки на ленту: записи от `after_seq` до головы.
/// Дальше клиент ждёт уведомления (канал runtime) и перечитывает ленту
/// от `next_seq` — отставание не теряет данные.
#[derive(Clone, Debug, PartialEq)]
pub struct RecordSubscription {
    /// Позиция, с которой ждать следующую запись.
    pub next_seq: RecordSeq,
    /// Записи от `after_seq` (исключительно) до головы включительно.
    pub initial: Vec<Record>,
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
    /// Разрешения: запрос и решение.
    Permission(PermissionPayload),
    /// Название диалога.
    Title(TitlePayload),
    /// Цель.
    Goal(GoalPayload),
    /// Очередь команд.
    Queue(QueuePayload),
    /// Задачи и пробуждения.
    Tasks(TasksPayload),
    /// Ручные запуски сценариев.
    Workflow(WorkflowPayload),
    /// Действия вовне: намерение и исход внешнего эффекта.
    Effect(EffectPayload),
    /// Сабагенты: у владельца; сам сабагент хранится как обычная сессия.
    Agents(AgentsPayload),
    /// Команда: изменения состава, входящих и доски.
    Team(TeamPayload),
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
    /// Продолжает прерванный ход после остановки.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_attempt: Option<AttemptId>,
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
}

/// Записи группы «Диалог».
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum DialoguePayload {
    UserMessage(UserMessage),
    SteeringAdmitted(SteeringAdmitted),
    QuestionAsked(QuestionAsked),
    QuestionAnswered(QuestionAnswered),
}

/// Сообщение пользователя: текст или медиа-вопрос.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UserMessage {
    pub text: String,
    /// Ссылки на медиа-вложения; содержимое в `objects/` среды.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<crate::ImageRef>,
}

/// Подсказка пользователя, принятая на границе пакета инструментов.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SteeringAdmitted {
    pub text: String,
}

/// Модель задала вопрос: попытка ответа завершает её через `parent_attempt`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuestionAsked {
    pub question: Question,
    /// Идентификатор вызова инструмента `question`; восстановление по нему
    /// открывает историю на границе вопроса.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub call_id: String,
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
    /// Содержимое или ссылка на файл в `objects/` среды.
    pub content: ToolResultContent,
    /// Краткая сводка для ленты интерфейса.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Длительность вызова в миллисекундах, если измерена.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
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
    SettingsChanged(SettingsChanged),
    SkillsChanged(SkillsChanged),
    ContextReported(ContextReported),
    ContinuationUsed(ContinuationUsed),
    CompactionInstalled(CompactionInstalled),
    CompactionCleared(CompactionCleared),
    ProjectMemoryChanged(ProjectMemoryChanged),
}

/// Изменение настроек исполнения: модель, усилие рассуждений, профиль,
/// режим разрешений, фиксация каталога моделей.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingsChanged {
    pub settings: Vec<SettingChange>,
}

/// Одно изменение настройки: старое и новое значение в проводном виде.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingChange {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<serde_json::Value>,
}

/// Изменение набора активных навыков.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkillsChanged {
    pub activated: Vec<String>,
    pub deactivated: Vec<String>,
}

/// Оценка контекста перед запросом.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextReported {
    pub estimated_input_tokens: Option<u64>,
    pub included_history_turns: u64,
    pub omitted_history_turns: u64,
    /// Точка начала текущего хода в истории.
    pub current_turn_messages: u64,
}

/// Продолжение ответа после остановки: непрозрачное состояние провайдера,
/// привязанное к сообщению ассистента, зафиксированному после этой записи.
/// Восстановление возвращает его по позиции; в историю модели не входит.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContinuationUsed {
    /// Вид адаптера и версия формата, понимающие `state`.
    pub kind: String,
    /// Непрозрачно для хранилища и свёртки.
    pub state: serde_json::Value,
}

/// Установлена компакция истории.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompactionInstalled {
    /// Сколько первых завершённых ходов закрыто сводкой.
    pub covered_turns: u64,
    /// Текст сводки без заголовка запроса модели; восстановление
    /// возвращает её как есть. Крупная сводка хранится объектом.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Крупная сводка целиком — объект в `objects/` среды.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_object: Option<String>,
}

/// Сводка компакции снята.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompactionCleared {}

/// Изменение проектной памяти в области сессии.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectMemoryChanged {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<String>,
}

/// Записи группы «Разрешения».
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum PermissionPayload {
    Requested(PermissionRequested),
    Decided(PermissionDecided),
}

/// Запрошено разрешение на действие.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequested {
    pub request_id: crate::PermissionRequestId,
    /// Краткое описание действия без содержимого результата.
    pub summary: String,
}

/// Решение по запросу [`PermissionPayload::Requested`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PermissionDecided {
    pub request_id: crate::PermissionRequestId,
    pub approved: bool,
    /// Запомненное правило, если оператор выбрал запоминание.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remembered: Option<String>,
}

/// Запись группы «Название».
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TitlePayload {
    Changed(TitleChanged),
}

/// Название диалога изменилось.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TitleChanged {
    pub title: String,
}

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

/// Записи группы «Сценарии».
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum WorkflowPayload {
    Changed(WorkflowChanged),
}

/// Состояние ручных запусков сценариев.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkflowChanged {
    pub state: serde_json::Value,
}

/// Записи группы «Эффекты».
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum EffectPayload {
    Started(EffectStarted),
    Finished(EffectFinished),
}

/// Внешнее действие началось: намерение зафиксировано до запуска.
/// Отсутствие [`EffectPayload::Finished`] означает «исход неизвестен».
///
/// Поле рода называется `effect_kind`, а не `kind`: `EffectPayload`
/// различает варианты тегом `kind`, и второй `kind` внутри структуры
/// делал запись `effect_started` нечитаемой.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EffectStarted {
    pub attempt: AttemptId,
    /// Род эффекта: команда оболочки, процесс, публикация рабочего элемента.
    #[serde(rename = "effect_kind")]
    pub kind: String,
    /// Краткое описание намерения без содержимого результата.
    pub summary: String,
}

/// Внешнее действие завершилось: исход записан отдельно от запуска.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EffectFinished {
    pub attempt: AttemptId,
    pub status: ExternalActionStatus,
}

/// Записи группы «Сабагенты».
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum AgentsPayload {
    Started(AgentStarted),
    Finished(AgentFinished),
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
    Changed(TeamChanged),
    Saved(TeamSaved),
}

/// Изменение участника, входящих или доски.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TeamChanged {
    pub change: serde_json::Value,
}

/// Периодический снимок состояния команды.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TeamSaved {
    pub state: serde_json::Value,
}
