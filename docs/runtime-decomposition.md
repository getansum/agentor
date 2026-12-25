# Декомпозиция `agentor-runtime`: анализ и план рефакторинга

Статус: **выполнено** (этапы 0–7). Решения по §6: все пять крейтов сделаны в одной работе; `agentor-team` не зависит от `agentor-runtime` (инверсия через `TeamHost`); типы `ExternalAction*` поднимаются в `agentor-protocol`; фасад `SessionHandle` не меняется. Основание — чтение кода на коммите `61074e5` и анализ импортов; поведение клиентов не запускалось. Пути относительно `crates/`.

> После этой работы крейт `agentor-journal` переименован в `agentor-session-store` и перенесён на [ленту среды](session-event-log.md): снимок диалога, `Journal` и `.agentor/local/sessions.sqlite3` из текста ниже больше не существуют. Текст описывает разделение, каким оно было выполнено.

## 1. Что сейчас в `agentor-runtime`

| Показатель | Значение |
|---|---|
| Код без тестов | ≈ 44 600 строк, 50 модулей верхнего уровня |
| Тесты | ≈ 17 000 строк, 416 `#[test]`/`#[tokio::test]` в крейте |
| Прямые зависимости от `agentor-*` | 19 из 24 (все, кроме `agentor`, `agentor-desktop*`, `agentor-tui`, `agentor-ui`, `agentor-context`) |
| Методы `SessionHandle` / `Dispatcher` | 61 `pub` / 4 `pub` + 48 `pub(crate)` + 15 builder-методов `attach_*`/`with_*`/`set_*` |
| Внешние зависимости | `image`, `rusqlite`, `cap-std`/`cap-fs-ext`, `similar`, `blake3`, `pulldown-cmark`, `toml_edit`, `tempfile` |
| Различных путей `agentor_runtime::*`, используемых CLI + Desktop + TUI | 46 |

Крейт одновременно выполняет четыре разные роли:

1. **Агентский цикл уровня приложения** — очередь команд, исполнение хода, паузы на вопрос, восстановление после сбоя, смена модели на границе хода (`runtime.rs`, `execution.rs`, `runtime/*`, `pending_input.rs`, `supervisor.rs`).
2. **Хост инструментов** — каталог с учётом прав и профилей, диспетчер, встроенные инструменты поверх сервисов хоста: процессы, память, MCP, LSP, делегирование, история файлов (`tools.rs`, `tools/*`, `process.rs`, `permissions.rs`, `tasks.rs`).
3. **Командная работа** — фоновые агенты, доска работ, автоматическое делегирование, исполнители в отдельных worktree, публикация изменений (`agents.rs`, `team.rs`, `coordination*`, `isolated*`, `snapshot_preview*`, `file_history*`).
4. **Сервисы окружения и клиента** — конфигурация и провайдеры, инструкции, каталог моделей и авторизация, проектные данные, память, интерактивный выбор сессии, headless, проверки конфигурации (`bootstrap*`, `model_catalog*`, `provider_setup*`, `auth.rs`, `instructions*`, `project_data.rs`, `project_memory.rs`, `memory*.rs`, `media.rs`, `interactive.rs`, `headless.rs`, `application.rs`, `saved_sessions.rs`, `hooks_check.rs`, `mcp_check.rs`, `workflow_check.rs`, `workflow*`, `text_generation.rs`, `compaction*`, `background*`, `git_*`).

### 1.1 Ключевые симптомы

- **`Dispatcher` — центральный объект-«бог»** (`tools.rs:125`). Он хранит supervisor, почтовый ящик команды, память, MCP-клиент, LSP, делегирование, embeddings, разрешения, реестр процессов, внешние действия и отмену. У него 4 публичных метода, 48 `pub(crate)` и 15 builder-методов `attach_*`/`with_*`/`set_*`; остальные модули читают его состояние напрямую.
- **`SessionHandle` знает обо всём** (`runtime.rs:451`): 61 публичный метод покрывают задачи, компакцию, цели, доверие, MCP, команду, историю файлов и реконфигурацию. Это единственный вход для CLI, Desktop и headless, поэтому любое изменение подсистемы проходит через него.
- **Циклы между модулями**, которые мешают вынести часть кода:
  - `process.rs` → `journal` (`ExternalActions`), `journal/external_actions.rs` → `process` (`ExecOutcome`, `ExecTermination`).
  - `journal.rs` → `runtime::visible_message` и `runtime::RecoveryMarker`; `execution.rs` → `runtime::{PendingReconfigure, RecoveryMarker, dialogue}`.
  - `journal.rs` → `tools::parse_answer`; `pending_input.rs` → `journal::SharedSessionStore`; `team.rs` → `journal::Journal::saved_goal`.
  - `snapshot_preview/history.rs` → `isolated::recover_publication`; `isolated*` → `snapshot_preview*`.
  - `project_data.rs` → `interactive::SavedDialoguePage`; `project_data` → `application::SessionServices`; `application` → `project_data`.
- **`ExternalActions` (журнал) используется 20 файлами** — из `coordination`, `execution`, `goal`, `isolated`, `process`, `tools`, `workflow_control`. Это фактический общий контракт «прочного внешнего действия», но живёт он внутри журнала сессии.
- **`coordination.rs` импортирует `Runtime`, `SessionHandle`, `bootstrap_configured`, `read_only_policy`, `instructions`, `process`, `team`, `journal`, `isolated`, `snapshot_preview`, `project_data`** — 23 разных модуля. Это оркестратор, а не библиотечный модуль, но он стоит на том же уровне, что и всё остальное.
- **Один крейт = одна единица компиляции.** Правка `memory.rs` пересобирает всё, включая тесты `tools/tests.rs` и `runtime_tests.rs`.

### 1.2 Что уже хорошо разделено

Эти модули почти не тянут за собой остальной крейт и служат основой для выделения:

| Модуль | Строк | Внутренние зависимости | Внешние |
|---|---|---|---|
| `permissions.rs` + `rules` | 930 | `process` (типы команды и исхода), `project_data` (пути) | `rusqlite`, `tokio` |
| `tasks.rs`, `task_control.rs` | 700 | `background`, `compaction`, `workflow_check` (типы исходов) | `agentor-tasks` |
| `supervisor.rs` | 273 | `process::watchdog::Output` | — |
| `text_generation.rs` | 193 | — | — |
| `instructions.rs` + подмодули | 1 020 | нет внутренних (только `agentor_tools::Workspace` как внешний крейт) | `pulldown-cmark`, `cap-std` |
| `media.rs` | 286 | `project_data` (одна функция путей) | `image`, `base64` |
| `hooks_check`, `mcp_check`, `workflow_check`, `local_toml` | 640 | `local_toml` | `agentor-hooks`, `agentor-mcp`, `agentor-workflows`, `toml_edit` |
| `git_summary`, `git_startup_check`, `git_startup_apply` | 680 | друг друга | `agentor-git` |
| `snapshot_preview.rs` (+ `history`, `receipts`, `review`) | 2 050 | `file_history`, `isolated`, `project_data`, `tools` (только `HistoryRecording`) | `blake3` |
| `file_history.rs` (+ `restore`, `reversal`, `undo_preview`) | 830 | `snapshot_preview`, `tools` | `getrandom` |

## 2. Принципы для новых границ

1. **Крейт отвечает на один вопрос.** «Что выполнять дальше в этом диалоге» — не то же самое, что «как записать исход команды» или «как опубликовать правки из worktree».
2. **Зависимости направлены вниз.** Низ — типы и хранилище. Верх — оркестрация. Запрещены циклы между крейтами; реверсивные вызовы — через `trait` в нижнем крейте и реализацию в верхнем.
3. **`agentor-protocol` остаётся без SQL и Tokio.** Общие идентификаторы и события — там; хранение и время — в конкретных крейтах.
4. **Внешний API клиентов не меняется на первом этапе.** `agentor_runtime::Runtime`/`SessionHandle` остаются фасадом. Новые крейты появляются под ними, клиенты переводятся постепенно.
5. **Каждый шаг заканчивается зелёным `cargo fmt --check`, `cargo lint`, тестами затронутых крейтов и обновлённым `crates/agentor/tests/architecture.rs`.** Перемещение кода не меняет поведение; изменение поведения — отдельный шаг.
6. **Не плодить крейты ради размера файла.** Выделяем только то, у чего есть собственный контракт и (желательно) отдельные тесты. Мелкие модули остаются модулями внутри нового крейта.

## 3. Целевая структура

```text
agentor-protocol        типы обмена (уже есть; добавить общие ID действий)
agentor-core            агентский цикл, Session, Goal, разрешения (уже есть)
agentor-storage         SQLite, хранилища (уже есть)
        │
        ▼
agentor-journal         ← НОВЫЙ: журнал сессии, внешние действия, восстановление
        │
        ▼
agentor-executor        ← НОВЫЙ: локальные процессы, разрешения, задачи, supervisor
        │
        ▼
agentor-workspace-change← НОВЫЙ: история файлов, снимки, публикация, изолированные запуски
        │
        ▼
agentor-tools-host      ← НОВЫЙ: Dispatcher, каталог, встроенные инструменты хоста
        │
        ▼
agentor-team            ← НОВЫЙ: фоновые агенты, координация, automatic delegation
        │
        ▼
agentor-runtime         остаётся: Runtime, SessionHandle, очередь, исполнение хода, bootstrap, interactive, headless
```

Ниже — какие модули куда уходят, их контракт и что мешает. Порядок в таблице — порядок реализации (см. §5).

### 3.1 `agentor-journal` — журнал сессии и прочные внешние действия

**Отвечает на вопрос:** «что сохранено о диалоге и какие внешние действия имели подтверждённый исход?»

| Переходит | Строк |
|---|---|
| `journal.rs`, `journal/dialogue.rs`, `journal/external_actions.rs`, `journal/quality.rs` | 3 700 |
| `saved_sessions.rs` | 70 |
| `pending_input.rs` | 700 |

Не переходит: `restored_transcript.rs` — проекция сохранённого журнала в `Progress` для клиента, зависит от `execution::recorded_result`; остаётся в `agentor-runtime`.

**Зависимости:** `agentor-core`, `agentor-model` (типы `Message`, `ToolCall`), `agentor-protocol`, `agentor-storage`, `agentor-workspace`, `rusqlite`, `blake3`.

**Нормализованный API:**

```rust
pub struct Journal { /* путь, хранилище, ID, корень */ }
impl Journal {
    pub fn open(path, id: &SessionId, root: WorkspaceRoot) -> Result<Self, JournalError>;
    pub fn open_existing(path, id, root) -> Result<ExistingJournal, JournalError>;   // без создания БД
    pub fn recovery_at_open(&self) -> Result<RecoveryAtOpen, JournalError>;           // {unresolved, last_cancelled}
}
pub struct SavedSnapshot { pub messages: Vec<Message>, pub continuations: Option<Vec<SavedContinuation>>, pub question: Option<QuestionCheckpoint>, pub goal: Option<GoalSnapshot>, pub compaction: Option<SavedCompaction> }
/// Данные продолжения провайдера по позициям сообщений ассистента: непрозрачны для журнала,
/// хранятся с историей открытым текстом и не входят в переносимую историю.
pub struct SavedContinuation { pub at: usize, pub continuation: agentor_model::Continuation }

/// Один журнал исходов внешних действий для проекта/сессии.
#[derive(Clone)]
pub struct ExternalActions { /* … */ }
impl ExternalActions {
    pub fn begin(&self, spec: ActionSpec) -> Result<ExternalActionAttempt, ExternalActionError>;
    pub fn finish(&self, attempt: ExternalActionAttempt, outcome: ActionOutcome) -> Result<(), ExternalActionError>;
    pub fn list(&self) -> Result<Vec<ExternalAction>, ExternalActionError>;
    pub fn saved_goal(&self) -> Result<Option<(GoalId, GoalRevision)>, ExternalActionError>;
    pub fn quality(&self) -> Result<ToolQuality, ExternalActionError>;
}

/// Исход внешнего действия без деталей процесса. Это снимает зависимость journal → process.
pub enum ActionOutcome { Completed, Failed, Cancelled, TimedOut, NeedsInput, Exited { exit_code: Option<i64>, success: bool } }
```

**Что нужно сделать до/во время переноса:**
- `ExternalActionKind`, `ExternalActionExecution`, `ExternalActionStatus`, `ExternalAction`, `WorkItemPublication` **поднимаются в `agentor-protocol`** (решение §6.3): это сериализуемые записи журнала и проекции для клиентов. `ExternalActionAttempt`, `ExternalActions`, `ExternalActionError` остаются в `agentor-journal`. `agentor-protocol` не получает зависимостей от журнала и хранилища.
- `ExternalActionStatus::from_exec(&ExecOutcome)` заменяется на `From<ExecOutcome> for ExternalActionStatus` в крейте `executor` (orphan-правило разрешает: трейт `From` локальный для protocol, но impl в executor допустим, так как `ExecOutcome` — внешний тип, а `ExternalActionStatus` — тоже внешний; поэтому нужна свободная функция `executor::action_outcome(&ExecOutcome) -> ExternalActionStatus`).
- `visible_message` и `RecoveryMarker` переместить из `runtime.rs` в `agentor-journal` (они относятся к сохраняемому снимку, не к живой сессии).
- `PendingInput` использует `SharedSessionStore` из `journal` — остаётся вместе с журналом как «редактируемый ввод, сохраняемый с журналом».
- `parse_answer` (из `tools`) нужен `journal.rs` для `record_answer`. Это чистая функция разбора JSON-ответа; перенести в `agentor-protocol` рядом с `Question`/`AnswerQuestion`.
- `memory_capture.rs` зависит от `journal::{AnswerValue, SavedAnswer}` — эти типы становятся `pub` в `agentor-journal`.

**Проверка:** тесты `journal/external_actions/tests.rs`, `headless_tests.rs` (часть про resume), `tests/saved_preview.rs`, `tests/git_startup_apply.rs` (часть про журнал).

### 3.2 `agentor-executor` — процессы, разрешения, задачи

**Отвечает на вопрос:** «как выполнить локальную команду с проверкой права, отменой, наблюдением и прочной записью исхода?»

| Переходит | Строк |
|---|---|
| `process.rs`, `process/spool.rs`, `process/watchdog.rs`, `process/diagnostics.rs` | 2 020 |
| `permissions.rs`, `permissions/rules.rs` | 930 |
| `tasks.rs`, `task_control.rs` | 700 |
| `supervisor.rs` | 273 |

**Зависимости:** `agentor-process`, `agentor-tasks`, `agentor-core` (политика), `agentor-protocol`, `agentor-journal` (только `ExternalActions`), `rusqlite` (правила проекта), `tokio`, `memchr`.

**Нормализованный API:**

```rust
pub struct LocalCommand { /* программа, аргументы, kind */ }
impl LocalCommand {
    pub fn direct(program, args) -> Self;
    pub fn shell(shell, script) -> Result<Self, UnsupportedShell>;
    pub fn permission(&self, policy: PermissionPolicy) -> PermissionDecision;
}

pub struct PermissionRequests { /* очередь решений */ }
impl PermissionRequests {
    pub fn prepare(&self, directory, policy, command: LocalCommand, execution: CommandExecution, owner: Option<(SessionInstanceId, CommandId)>) -> Result<PreparedCommand, PermissionError>;
    pub fn subscribe(&self) -> PermissionSubscription;
    pub fn resolve(&self, id, response) -> Result<(), PermissionError>;
}

pub struct PreparedCommand { /* … */ }
impl PreparedCommand {
    /// Выполняет и записывает исход в привязанный журнал, если он задан при подготовке.
    pub async fn run(self, journal: Option<&ExternalActions>, cancellation: CancellationToken) -> Result<ExecOutcome, ProcessError>;
}

pub struct TaskService { /* единый реестр задач */ }
impl TaskService { pub fn new(scope: TaskScope) -> Self; pub fn register(&self, family: TaskFamily, handle: impl TaskHandleLike) -> TaskKey; /* list/cancel/wait */ }
pub trait TaskFamily { const TYPE: TaskType; }   // вместо перечисления конкретных сервисов в tasks.rs
```

**Что нужно сделать:**
- `TaskService` сейчас знает конкретные контроллеры (`BackgroundPrompts`, `WorkflowTasks`, `CompactionTasks`). Ввести общий `TaskHandle`-подобный трейт (`agentor-tasks` уже имеет `TaskHandle<O,E>`; обобщить через `dyn` или enum в верхнем крейте) и оставить в `executor` только реестр процессов + общий реестр.
- `tasks.rs` импортирует `background` и `compaction` только ради типов ошибок/исходов — они перейдут в `agentor-runtime` и будут передаваться как параметры типа.
- `permissions/rules.rs` зависит от `project_data` — перенести функцию путей `.agentor/local/permissions` в `executor` (это его собственная БД).
- `process/diagnostics.rs` (`PROCESS_LOG`, `AGENT_REPLY`, `output_tool`) — это инструменты модели, а не механизм. Разделить: чтение диагностики остаётся в `executor`, схемы инструментов — в `tools-host`.

**Проверка:** `permissions/rules/tests.rs`, `tools/tests.rs` (процессы), `runtime_tests.rs` (отмена/задачи), тесты `process`.

### 3.3 `agentor-workspace-change` — история файлов, снимки, публикация

**Отвечает на вопрос:** «какие версии файлов записаны, что изменится при публикации и как откатить?»

| Переходит | Строк |
|---|---|
| `file_history.rs` (+ `restore`, `reversal`, `undo_preview`) | 830 |
| `file_operations.rs` | 182 |
| `snapshot_preview.rs` (+ `history`, `receipts`, `review`) | 2 050 |
| `git_summary.rs`, `git_startup_check.rs`, `git_startup_apply.rs` | 680 |

**Зависимости:** `agentor-storage` (`FileHistoryStore`, `FileVersionStore`), `agentor-workspace` (`SnapshotPath`, `WorkspaceRoot`), `agentor-tools` (только `Workspace` без `builtin` и функции переноса), `agentor-git`, `agentor-journal` (для `receipts`: сверка квитанций с исходами), `blake3`, `getrandom`.

**Нормализованный API:**

```rust
pub struct FileHistory { /* journal + versions + workspace id */ }
impl FileHistory {
    pub fn open(journal_db, version_db, workspace: HistoryWorkspaceId) -> Result<Self, FileHistoryError>;
    pub fn recording(&mut self, change_set: &ChangeSetId) -> HistoryRecording<'_>;
    pub fn recent(&self, path: &Path) -> Result<Vec<RecordedChange>, FileHistoryError>;
    pub fn undo_preview(&self, group: ChangeSetId) -> Result<UndoPreview, FileHistoryError>;
    pub fn recover_publications(&mut self, root: &WorkspaceRoot, journal: Option<&ExternalActions>) -> Result<Vec<RecoveredPublication>, FileHistoryError>;
}

pub fn check_transfer(base, proposed, current, paths, mode) -> Result<SnapshotPreview, SnapshotPreviewError>;
pub struct PreparedSnapshotTransfer { /* … */ }
impl PreparedSnapshotTransfer { pub fn apply(self, history: Option<&mut FileHistory>) -> Result<AppliedTransfer, SnapshotApplyError>; }
```

**Что нужно сделать:**
- Разорвать цикл `snapshot_preview/history.rs` ↔ `isolated::recover_publication`. Функции восстановления публикаций (`recover_publication`, `publication_lock`) — про **квитанции публикаций**, им место здесь. `isolated/` будет вызывать их, а не наоборот.
- `file_history.rs` импортирует `tools::{Dispatcher, HistoryRecording, HistoryDispatchError, ToolOutput}` — `HistoryRecording` переместить сюда; `Dispatcher` нужен только чтобы «включить историю» (`enable_history`). Это настройка tools-host, она останется в `tools-host` и будет принимать `&mut FileHistory`.
- `tools/history.rs` (инструменты `file_undo`/`file_redo`) остаётся в `tools-host`, но вызывает публичный API этого крейта.
- `HistoryWorkspaceId` сейчас в `agentor-storage` — оставить там.

**Проверка:** `file_history/reversal_tests.rs`, `snapshot_preview/tests.rs`, `git_summary_tests.rs`, `git_startup_check_tests.rs`, `tests/snapshot_recovery.rs` (в `agentor`).

### 3.4 `agentor-tools-host` — каталог и диспетчер инструментов

**Отвечает на вопрос:** «какие инструменты доступны в этом контексте и как выполнить вызов с проверкой прав и записью эффекта?»

| Переходит | Строк |
|---|---|
| `tools.rs`, `tools/*` (кроме тестов) | 5 100 |
| `media.rs` (только `MediaStore` и `WithImages`) | 286 |
| `project_map.rs` | 150 |

**Зависимости:** `agentor-tools` (`builtin`), `agentor-core`, `agentor-model`, `agentor-protocol`, `agentor-executor`, `agentor-journal`, `agentor-workspace-change`, `agentor-memory`, `agentor-mcp`, `agentor-index`, `agentor-storage`, `image`, `base64`.

**Нормализованный API — вместо 15 `attach_*`/`with_*`/`set_*`:**

```rust
/// Сервисы хоста, которые может использовать инструмент. Каждый — узкий трейт.
pub trait HostProcesses { fn start(&self, cmd: LocalCommand, exec: CommandExecution, owner: TurnOwner) -> Result<ProcessReceipt, ProcessError>; /* wait/output/input/stop */ }
pub trait HostMemory { fn recall(&self, query: &str) -> Vec<String>; /* save/search/update */ }
pub trait HostMcp { fn call_tool(..) ; fn read_resource(..); }
pub trait HostDelegation { fn delegate(&self, request: DelegationRequest) -> Result<DelegationReceipt, DelegationError>; }
pub trait HostHistory { fn recording(&mut self, change_set: &ChangeSetId) -> HistoryRecording<'_>; }
pub trait HostJournal { fn actions(&self) -> Option<&ExternalActions>; }

pub struct Dispatcher { core: Core, services: Services }
impl Dispatcher {
    pub fn new(workspace: Workspace, policy: PermissionPolicy) -> Self;
    pub fn with(mut self, service: impl Into<Services>) -> Self;   // композиция без порядка вызова
    pub fn definitions(&self, session: &Session) -> Vec<ToolDefinition>;
    pub fn dispatch(&mut self, session: &mut Session, call: ToolCall) -> Result<Dispatched, DispatchError>;
}
```

Это **самое глубокое изменение** в плане. Его цель — не переписать `dispatch` (418 строк), а сделать так, чтобы `tools/` не импортировал `crate::coordination`, `crate::journal`, `crate::process` напрямую. Конкретные реализации трейтов остаются в `agentor-runtime` и `agentor-team`.

**Что нужно сделать:**
- `tools/delegation.rs` и `tools/wait.rs` зависят от `coordination::ModelDelegation` и `coordination::TrackedTurn` — заменить на `HostDelegation`/`DelegationReceipt`.
- `tools/session_actions.rs` читает `project_data` и `journal` — читать через `HostJournal`.
- `followup_tools` в `tools.rs` — чистая функция над JSON, можно перенести в `agentor-tools::builtin` как `related_tools(name, data)`.
- `Dispatcher::new` сейчас принимает `&Workspace` и `PermissionPolicy` и создаёт `State` builtin — это уже правильно; оставшиеся `Option<…>` поля становятся полями `Services`.

**Проверка:** `tools/tests.rs`, `tools/skill_tests.rs`, `runtime_tests.rs` (сценарии с вопросами и разрешениями).

### 3.5 `agentor-team` — фоновые агенты и координация

**Отвечает на вопрос:** «кто в команде, что поручено, кто чем занят и как собрать результат?»

| Переходит | Строк |
|---|---|
| `agents.rs` (+ `tests.rs`) | 1 200 |
| `team.rs` | 363 |
| `coordination.rs`, `coordination/*` | 4 000 |
| `isolated.rs`, `isolated/work_item.rs` | 750 |

**Зависимости:** `agentor-agents`, `agentor-tools-host` (реализует `HostDelegation`), `agentor-workspace-change`, `agentor-journal`, `agentor-git`. **Не зависит от `agentor-runtime`**: всё, что раньше бралось у `Runtime`/`SessionHandle`, объявлено в `agentor-team` как трейт `TeamHost` и реализуется в `agentor-runtime`.

**Нормализованный API:**

```rust
/// То, что команде нужно от хоста сессий. Реализация — в agentor-runtime.
pub trait TeamHost: Send + Sync {
    /// Открыть фоновую сессию с почтовым ящиком участника. `prepare` собирает Setup и Dispatcher хоста.
    fn open_worker(&self, request: WorkerRequest<'_>, prepare: &mut dyn FnMut(&dyn TeamHost) -> Result<PreparedWorker, CoordinationError>) -> Result<Box<dyn WorkerSession>, CoordinationError>;
    /// Настроить исполнителя (профиль/модель/инструкции) для checkout. Возвращает непрозрачный для team дескриптор.
    fn prepare_setup(&self, options: SetupRequest<'_>) -> Result<PreparedSetup, CoordinationError>;
    fn read_only_policy(&self) -> PermissionPolicy;
}

/// Наблюдение и управление уже открытой сессией без зависимости от типа хоста.
pub trait WorkerSession: Send + Sync {
    fn instance_id(&self) -> SessionInstanceId;
    fn snapshot(&self) -> SessionSnapshot;
    fn watch(&self) -> watch::Receiver<SessionSnapshot>;
    fn phase(&self) -> SessionPhase;
    fn start(&self, command: SessionCommand) -> Result<TrackedTurn, RuntimeError>;
    fn start_pending(&self, id: u64) -> Result<TrackedTurn, RuntimeError>;
    fn take_pending(&self) -> Result<Option<PendingMessage>, RuntimeError>;
    fn cancel(&self, id: CommandId);
    fn close(&self) -> Result<(), RuntimeError>;
    fn view(&self) -> WorkerView;               // context_status, process labels, live tool output
    fn permission_policy(&self) -> Result<PermissionPolicy, RuntimeError>;
}

pub struct Coordination { host: Arc<dyn TeamHost>, state: Arc<CoordinationState>, journal: Option<ExternalActions>, owner: Option<Box<dyn WorkerSession>> }
impl Coordination {
    pub fn new(host: Arc<dyn TeamHost>) -> Self;
    pub fn with_journal(self, scope: Option<ExternalActions>) -> Self;
    pub fn with_owner(self, owner: Box<dyn WorkerSession>) -> Self;
    pub fn open(&self, id: AgentInstanceId, bootstrap: BootstrapOptions<'_>, profile: Option<&str>) -> Result<AgentSummary, CoordinationError>;
    pub fn start(&self, id: &AgentInstanceId, input: SessionCommand) -> Result<(), CoordinationError>;
    pub fn cancel(&self, id: &AgentInstanceId) -> impl Future<Output = Result<(), CoordinationError>>;
    pub fn close(&self, id: &AgentInstanceId) -> Result<(), CoordinationError>;
}

/// Реализуется agentor-team, вызывается tools-host из `agent_start`/`agent_status`/…
impl HostDelegation for Delegation { /* … */ }
```

**Что нужно сделать:**
- `Runtime` хранит `Arc<CoordinationState>` — зависимость `runtime → coordination`. Переносим `CoordinationState` в `agentor-team`; `Runtime` получает `team: Option<Arc<agentor_team::Coordination>>`, созданный поверх `Arc<dyn TeamHost>` (реализация — `RuntimeTeamHost` в `agentor-runtime`). `SessionHandle::coordination()` возвращает `Coordination` с тем же `Arc` и привязкой журнала/владельца через `Box<dyn WorkerSession>`.
- `agents.rs::AgentHandle` хранит `SessionHandle` — заменяется на `Box<dyn WorkerSession>`. `AgentHandle::open`/`open_prepared` и именованная память остаются в `agentor-runtime` как часть `RuntimeTeamHost::open_worker`.
- `CoordinationState.usage` (`TokenUsage`) читает `runtime/usage.rs::Metered`. Выносим `UsageMeter` (`Arc<Mutex<TokenUsage>>`) в `agentor-model` рядом с `TokenUsage` — оба крейта зависят от него.
- `runtime.rs::restore` вызывает `coordination.reconcile_workers(..)`/`collect_worker_checkouts(..)` — `Runtime` делает это сам после открытия, через тот же `Coordination`.
- `coordination.rs` использует `bootstrap_configured`, `Setup`, `instructions::WorkspaceInstructions` — уходят в `SetupRequest`/`PreparedSetup` (непрозрачные для team дескрипторы хоста).
- `tools/delegation.rs`/`tools/wait.rs` возвращают `CoordinationError`/`AgentStatus` — в `tools-host` определяются свои `DelegationError`/`DelegationStatus`, `agentor-team` их реализует и адаптирует.
- `isolated.rs` (`run_isolated`) — это клиент `Runtime::default().open_session(..)`, поэтому остаётся в `agentor-runtime` (тонкий модуль над `Runtime`). `isolated/work_item.rs` — переносится: он работает с журналом, командой и публикацией, а запуск делает через `TeamHost::run_isolated`.
- `coordination/desktop_queue.rs` остаётся в `agentor-team`.

**Проверка:** `agents/tests.rs`, `coordination/desktop_queue/tests.rs`, `tests/isolated.rs`, `tests/focus.rs`, сценарии делегирования в `tools/tests.rs`.

### 3.6 Что остаётся в `agentor-runtime`

`runtime.rs`, `runtime/*`, `execution.rs`, `execution/diagnostics.rs`, `bootstrap.rs`, `model_catalog.rs`, `provider_setup*`, `auth.rs`, `application.rs`, `interactive.rs`, `headless.rs`, `instructions*` (+ `prompts/`), `memory.rs`, `memory_capture.rs`, `project_memory.rs`, `project_data.rs`, `compaction*`, `background*`, `goal*`, `workflow*`, `skill_commands.rs`, `local_toml.rs`.

Это ≈ 24 000 строк. Из них позже можно выделить ещё два крейта, но **не в этом раунде** (они менее самодостаточны и сильнее связаны с `Session`/`TurnHost`):

- `agentor-context-*` (`instructions*`, `memory*`, `project_memory`, `compaction*`, `media`): сборка запроса и память. Мешает: `memory_capture` → `journal`, `compaction` → `tasks`, `memory` ↔ `project_memory`.
- `agentor-providers` (`model_catalog`, `provider_setup*`, `auth`): настройка провайдеров. Мешает: `provider_setup` → `model_catalog` → `SetupError` (тип из `bootstrap.rs`).

## 4. Итоговая таблица крейтов

| Крейт | Строк (≈) | Зависит от `agentor-*` | Внешние | Зависит от `runtime`? |
|---|---|---|---|---|---|
| `agentor-journal` | 4 800 | core, model, protocol, storage, workspace | rusqlite, blake3 | нет |
| `agentor-executor` | 3 900 | core, process, tasks, protocol, journal, storage | rusqlite, tokio, memchr | нет |
| `agentor-workspace-change` | 3 700 | core, model, tools (без builtin), storage, workspace, git, journal, protocol | blake3, getrandom, similar | нет |
| `agentor-tools-host` | 5 500 | tools, core, model, protocol, executor, journal, workspace-change, memory, mcp, index, storage | image, base64, tokio | нет |
| `agentor-team` | 6 100 | agents, **tools-host** (реализует `HostDelegation`), workspace-change, journal, git, core, model, protocol, storage, workspace | tokio, futures-util, cap-std, serde_json | нет (`TeamHost` реализует runtime) |
| `agentor-runtime` (остаётся) | 24 500 | все ниже; реализует `TeamHost` и `WorkerSession` | см. выше | — |

После раунда `agentor-runtime` теряет прямые зависимости `rusqlite`, `cap-std`, `cap-fs-ext`, `image`, `similar`, `getrandom` — они уйдут в нижние крейты.

## 5. Порядок работ

Каждый этап — отдельный PR, собирается и проходит тесты самостоятельно. Этапы 1–3 не меняют публичный API для клиентов.

| # | Этап | Содержание | Критерий готовности |
|---|---|---|---|
| 0 | Подготовка | Зафиксировать baseline: `cargo test -p agentor-runtime`, `cargo test -p agentor --test architecture`, снять время сборки. Добавить в `architecture.rs` таблицу разрешённых рёбер для будущих крейтов (пустую). | **Выполнено.** Baseline: fmt/clippy/architecture зелёные; на чистом HEAD падают 10 тестов `agentor-runtime` (`compaction::automatic`, `runtime::model_switch`, `instructions::scoped`, `workflow_control`) — предсуществующая проблема, вне рамок рефакторинга. |
| 1 | Разрыв циклов без переноса | `visible_message`, `dialogue`, `RecoveryMarker` → модуль `journal`; `parse_answer` → `agentor-protocol`; `TaskService` → обобщённые `TaskFamily`; `HistoryRecording` → `file_history` (чтобы `snapshot_preview` не зависел от `tools`). | **Выполнено для journal:** `parse_answer` и типы `ExternalAction*` — в `agentor-protocol`; `visible_message`/`dialogue`/`user_dialogue`/`RecoveryMarker`/`CaptureIntent` — в журнале; `Journal::bind_team` → `LocalTeam::bind_journal`; `CaptureOutbox::deliver` принимает замыкание. `TaskFamily` и `HistoryRecording` переносятся вместе с этапами 3–4. |
| 2 | `agentor-journal` | Перенести §3.1. Переэкспортировать типы из `agentor_runtime` для совместимости (`pub use agentor_journal::{Journal, ExternalActionKind, …}`). Обновить `architecture.rs`. | **Выполнено.** Крейт `agentor-journal`: `lib.rs` (журнал), `external_actions`, `dialogue`, `quality`, `pending_input`, `saved_sessions`. `restored_transcript.rs` остался в runtime (зависит от `execution::recorded_result`). Интеграционные тесты с процессами — `agentor-runtime/src/journal_tests.rs`; `test-support`-фичи журнала включаются через dev-зависимость runtime. `architecture.rs` не менялся: клиенты по-прежнему не зависят от новых крейтов напрямую. |
| 3 | `agentor-executor` | Перенести §3.2. `ExternalActions::finish` принимает `ActionOutcome`; конвертация `ExecOutcome → ActionOutcome` в executor. | Аналогично + тесты отмены/задач в `runtime_tests.rs`. **Выполнено с отступлениями.** Крейт `agentor-executor`: `command` (бывший `process.rs` + `spool`, `watchdog`, `diagnostics`), `permissions` (+ `rules`), `supervisor`. `agentor_runtime` переэкспортирует их под прежними путями (`agentor_runtime::process`, `::permissions`, `::supervisor`, `OperationSnapshot`/`OperationState`), клиенты не менялись. **Отступления от §3.2:** (1) `tasks.rs`/`task_control.rs` остались в runtime — `TaskService` владеет `BackgroundPrompts`/`WorkflowTasks`/`CompactionTasks`, а `task_control` — это `impl SessionHandle`; переносятся вместе с `TaskFamily` на этапе 5; (2) вместо `ActionOutcome` оставлена существующая конвертация `ExecOutcome → ExternalActionStatus` (`action_status_from_exec`) в executor — формат журнала не меняется; (3) `PreparedCommand::run(journal)` не вводился: `run_prepared`/`run_authorized*` принимают `Option<ExternalActionAttempt>` как раньше; (4) проверка путей `~/.agentor/permissions/paths.sqlite3` (`ensure_directory`/`database_path`) продублирована приватно в `permissions/rules.rs` — публичный аналог в `project_data` тянет за собой остальной runtime; (5) `rusqlite` остаётся зависимостью runtime (используют `journal_tests`, `memory`, `project_data`, `isolated` и др.) — §4 в этом был неточен; (6) инструментные схемы `PROCESS_LOG`/`AGENT_REPLY` остались в `command::diagnostics`, переносятся на этапе 5 вместе с `tools-host`. |
| 4 | `agentor-workspace-change` | Перенести §3.3. Перенести восстановление публикаций сюда; `isolated` вызывает их через `pub use`. | Тесты `snapshot_preview`, `file_history`, `agentor --test snapshot_recovery`. **Выполнено с отступлениями.** Крейт `agentor-workspace-change`: `file_history` (+ `restore`, `reversal`, `undo_preview`), `snapshot_preview` (+ `history`, `receipts`, `review`), `git_summary`, `git_startup_check`, `git_startup_apply`. `agentor_runtime` переэкспортирует модули и `HistoryOptions`/`HistoryRecording`/`HistoryRecordingError` под прежними путями, CLI (`agentor/src/snapshot_preview.rs`) не менялся. **Разрыв цикла:** `publication_lock`/`PublicationLock`/`local_path` перенесены из `isolated/work_item.rs` в `snapshot_preview/receipts.rs` (это про квитанции); `snapshot_preview/history.rs` больше не вызывает `isolated`. Сам `recover_publication` остался в `isolated/work_item.rs` — он открывает проектные данные через `open_project` (runtime) и является клиентом крейта. **Отступления от §3.3:** (1) `HistoryRecording` перенесён, но `record()` остался в `tools/history.rs` как свободная функция — он зависит от `builtin::FileMutation`; `HistoryDispatchError` — псевдоним `HistoryRecordingError`; (2) `file_history::dispatch` стал `Dispatcher::dispatch_with_history` в `tools.rs`; (3) `file_operations.rs` остался в runtime — это `impl SessionHandle` (фасад), реэкспортирует типы крейта; (4) `HistoryOptions` перенесён из `application.rs` (реэкспортируется оттуда); (5) проверка `ensure_directory` для `.agentor/local` продублирована приватно, как в executor; (6) `agentor-tools` подключён с feature `builtin` (нужен `agentor_tools::is_private_state` в `receipts.rs` и `reversal.rs`). Тест `recovers_only_acknowledged_prefix_without_replaying_writes` переведён на прямой вызов `receipts::recover` с теми же хранилищами, которые открывал `recover_publication`. |
| 5 | `agentor-tools-host` | Ввести `HostProcesses`/`HostMemory`/`HostMcp`/`HostDelegation`/`HostJournal`/`HostHistory`; реализовать их в `agentor-runtime`; перенести §3.4. | `tools/tests.rs` без изменений (кроме импортов) проходит в новом крейте. **Выполнено с отступлениями.** Крейт `agentor-tools-host`: `tools` (`Dispatcher` + `catalog`, `commands`, `delegation`, `file_access`, `history`, `mailbox`, `mcp_host`, `mcp_results`, `memory`, `session_actions`, `skills`, `wait`, `yielding`), `media`, `project_map`, `text_generation`, `memory` (+ `memory_capture`), `project_memory`. Вместо шести trait'ов хватило трёх: `HostDelegation` (запуск, статусы/ожидание/отмена, публикация/приём/возврат/очистка, доска, `TrackedTurn` для `session_yield`), `HostGoalTool` (схема `session_goal`) и `HostMcpConfig` (discovery). `HostProcesses`/`HostMemory`/`HostMcp`/`HostJournal`/`HostHistory` не понадобились: процессы уже в executor, `LocalMemory`/`MediaStore`/`AgentMailbox` переехали в крейт целиком, журнал — конкретный тип `agentor-journal`, история — конкретный `FileHistory`. Реализация — `agentor-runtime/src/coordination/host.rs` (`ModelDelegation: HostDelegation`, `GoalToolHost`, `McpConfigHost`); `runtime::session_dispatcher` собирает диспетчер с хост-сервисами, чтобы ни одна сессия не теряла `session_goal`. Ошибки границы — `ToolHostError` → `RuntimeError::ToolHost`. **Отступления от §3.4:** (1) `trust_session` принимает замыкание `attach` вместо `Arc<WorkspaceInstructions>` — instructions остаются в runtime; (2) `Dispatcher` и его методы стали `pub` (граница крейта); `invoke`/`invoke_with_history`/`definitions`/`definitions_for` — публичный API для фикстур runtime и CLI; (3) `PROCESS_LOG`/`AGENT_REPLY` остались в `executor::command::diagnostics` — эту схему читают и executor, и tools-host, это общий формат, а не сервис хоста; (4) `tasks.rs`/`task_control.rs` остались в runtime: диспетчеру нужен только `ProcessRegistry` (`TaskRegistry<Value, Value>`), остальное `TaskService` — фасад `SessionHandle`; обобщение `TaskFamily` не потребовалось; (5) `guide_tool_discovery` переехал в `catalog.rs` вместе с каталогом. `tools/tests.rs` перенесён и переписан под live-модель редактирования из `agentor-tools` (без `snapshot_id`): тесты снятой механики (placeholder-аргументы, `if_unchanged`, auto-merge, snapshot-bound hashline) удалены, их предмет покрыт `agentor-tools/src/builtin/files/tests.rs`. |
| 6 | `agentor-team` | Ввести `TeamHost`/`WorkerSession`; реализовать их в `agentor-runtime` (`RuntimeTeamHost`); перенести §3.5. `UsageMeter` → `agentor-model`. `tools-host` определяет `HostDelegation`, `agentor-team` его реализует. | **Выполнено с отступлениями.** Крейт `agentor-team`: `agents` (`BackgroundAgents`, `AgentHandle`), `team` (`LocalTeam` и persistence доски), `coordination` (+ `coding/*`, `desktop_queue`, `host`), `session` (`WorkerSession`, `WorkerTurn`, `WorkerError`), `host` (`TeamHost`, `DelegationSettings`, `WorkerBootstrap`), `work_item` (`IsolatedWorkItemRun`, публикация/резервирование/восстановление), `worker_view` (`WorkerActivity`, `RestoredTranscript`). `agentor-runtime` реализует хост в `team_host.rs` (`RuntimeTeamHost: TeamHost`, `Worker(SessionHandle): WorkerSession`, `RuntimeDelegation: DelegationSettings`); `Runtime` хранит `Arc<TeamState>`, воркеры получают собственное пустое состояние команды с общим счётчиком usage (`TeamState::fork`). `isolated.rs` (запуск private-сессии в worktree) остаётся в runtime; `IsolatedOptions`/`IsolatedRun`/`IsolatedRunError`/`IsolatedTurnError` — типы team, runtime их переэкспортирует и реализует `TeamHost::run_isolated`. Публичный API клиентов сохранён: `BootstrapOptions` стал псевдонимом `WorkerBootstrap`, `run_work_item` в runtime принимает 3 аргумента. **Отступления от §3.5:** (1) `UsageMeter` остался в runtime — team нужен только `Arc<Mutex<TokenUsage>>`, он уже в `TeamState`; (2) `ModelDelegation` и `TrackedTurn` team-крейта публичны — их использует tools-host через `HostDelegation`; `CoordinationError` получил вариант `Host(Box<dyn Error>)` для ошибок хоста; (3) `desktop_queue/tests.rs` перенесён в `agentor-runtime/src/coordination_tests.rs`, т.к. открывает реальные сессии; для него в team включена feature `test-support` (модуль `testing` и `#[doc(hidden)]` поля `ManagedAgent`). |
| 7 | Документация | Обновить `docs/architecture.md`, `docs/runtime.md`, `docs/README.md` под новые границы. | **Выполнено.** Обновлены `docs/architecture.md` (строка команды и абзац о декомпозиции), `docs/README.md`; `architecture.rs` разрешает рёбра `team → tools-host/executor/journal/workspace-change` и по-прежнему запрещает клиентам прямые зависимости от всех пяти крейтов. |

**Оценка размера:** этапы 2–6 — это перемещение ≈ 24 000 строк с минимальными правками и ≈ 3 000 строк изменений контрактов (этапы 1, 5, 6). Самый рискованный — этап 5 (диспетчер инструментов), самый механический — этапы 2–4.

**Что сознательно не делаем в этом раунде:**
- Не выделяем `context`/`providers` (§3.6) и не трогаем `agentor-core`.
- Не выносим `instructions*`: они зависят только от `agentor_tools::Workspace` (внешний крейт), а не от `crate::tools`, и остаются частью сборки запроса в `runtime` до раунда `context`.
- Не меняем формат журнала, имена инструментов, JSON headless, события `agentor-protocol`.
- Не вводим `dyn` там, где достаточно generics. Исключение — `TeamHost`/`WorkerSession`/`HostDelegation`: их реализации живут в другом крейте, поэтому трейты объектно-безопасные.

## 6. Принятые решения

1. **Гранулярность:** все пять крейтов в одной работе, без промежуточных раундов.
2. **`agentor-team` и `agentor-runtime`:** чистая иерархия. `agentor-team` не зависит от `agentor-runtime`; хост внедряется через `TeamHost`/`WorkerSession` (§3.5). `run_isolated` остаётся в `agentor-runtime`.
3. **Типы `ExternalAction*`** (`ExternalActionKind`, `ExternalActionExecution`, `ExternalActionStatus`, `ExternalAction`, `WorkItemPublication`) поднимаются в `agentor-protocol` и переэкспортируются из `agentor-journal` и `agentor-runtime`.
4. **Порядок:** journal → executor → workspace-change → tools-host → team, в одной работе; каждый крейт доводится до зелёных проверок перед следующим.
5. **`SessionHandle`** не сокращается: клиенты продолжают использовать те же 46 путей `agentor_runtime::*`. Сокращение фасада — после стабилизации новых крейтов.
6. **Коммиты** не создаются; изменения остаются в рабочем дереве.

## 7. Проверки на каждом этапе

- `cargo fmt --all -- --check`
- `cargo lint`
- `cargo test -p <новый крейт> -p agentor-runtime -p agentor --test architecture`
- `cargo test -p agentor-runtime --doc` (запрет импорта внутренних типов остаётся в силе)
- Для этапов 5–6: `cargo test -p agentor-desktop` (модель без окна и `production_dependencies_respect_client_boundaries`)
