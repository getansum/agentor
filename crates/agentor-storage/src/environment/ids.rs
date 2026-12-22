use std::fmt;

use super::error::EnvironmentError;

/// Идентификатор проекта в среде. Уникален и не переиспользуется;
/// имя проекта идентичность не определяет.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ProjectId(String);

/// Идентификатор рабочего корня в среде: обычная папка, checkout или worktree.
/// Перенос с подтверждением сохраняет ID и меняет ревизию привязки; копия получает другой ID.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct WorkspaceId(String);

/// Идентификатор диалога. Назначается при создании и не заменяется
/// номером, экземпляром окна или ID команды.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ConversationId(String);

fn validate_environment_id(id: impl Into<String>) -> Option<String> {
    let id = id.into();
    let valid = (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    valid.then_some(id)
}

macro_rules! environment_id {
    ($name:ident, $error:ident) => {
        impl $name {
            /// Принимает 1..=64 символа из `[A-Za-z0-9_-]`, чтобы ID безопасно
            /// участвовал в именах файлов блокировок и не зависел от регистра.
            pub fn new(id: impl Into<String>) -> Result<Self, EnvironmentError> {
                validate_environment_id(id)
                    .map(Self)
                    .ok_or(EnvironmentError::$error)
            }

            /// Возвращает идентификатор без нормализации.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }
    };
}

environment_id!(ProjectId, InvalidProjectId);
environment_id!(WorkspaceId, InvalidWorkspaceId);
environment_id!(ConversationId, InvalidConversationId);

/// Полная ссылка Git, например `refs/heads/main`. Не текущий коммит движущейся ветки,
/// а явная область истории.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct GitRef(String);

impl GitRef {
    /// Принимает полную ссылку с префиксом `refs/` без пробелов и управляющих символов.
    pub fn new(reference: impl Into<String>) -> Result<Self, EnvironmentError> {
        let reference = reference.into();
        let rest = reference
            .strip_prefix("refs/")
            .filter(|rest| !rest.is_empty())
            .ok_or(EnvironmentError::InvalidGitRef)?;
        if reference.len() > 1024
            || rest
                .chars()
                .any(|character| character.is_control() || character == ' ')
        {
            return Err(EnvironmentError::InvalidGitRef);
        }
        Ok(Self(reference))
    }

    /// Возвращает полную ссылку без нормализации.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for GitRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Хеш коммита detached HEAD в канонической строчной шестнадцатеричной записи.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct CommitId(String);

impl CommitId {
    /// Принимает 40..=64 строчные шестнадцатеричные цифры (SHA-1 или SHA-256).
    pub fn new(commit: impl Into<String>) -> Result<Self, EnvironmentError> {
        let commit = commit.into();
        let valid = (40..=64).contains(&commit.len())
            && commit
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
        if !valid {
            return Err(EnvironmentError::InvalidCommitId);
        }
        Ok(Self(commit))
    }

    /// Возвращает хеш коммита без нормализации.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CommitId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Содержимо-адресованный объект в `objects/`: 64 строчные шестнадцатеричные
/// цифры BLAKE3. Идентификатор валиден как путь без `..` и разделителей.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ObjectId(String);

impl ObjectId {
    /// Идентификатор из готового BLAKE3-хеша.
    pub fn from_blake3(hash: &blake3::Hash) -> Self {
        Self(hash.to_hex().to_string())
    }

    /// Принимает ровно 64 строчные шестнадцатеричные цифры; иначе путь
    /// отклоняется до доступа к диску.
    pub fn parse(id: impl AsRef<str>) -> Result<Self, EnvironmentError> {
        let id = id.as_ref();
        let valid = id.len() == 64
            && id
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
        if !valid {
            return Err(EnvironmentError::InvalidObjectId);
        }
        Ok(Self(id.to_owned()))
    }

    /// Возвращает идентификатор без нормализации.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Относительный путь внутри `objects/`: `<первые два символа>/<остаток>`.
    pub(crate) fn relative_path(&self) -> (String, String) {
        (self.0[..2].to_owned(), self.0[2..].to_owned())
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

fn validate_kind_id(id: impl Into<String>) -> Option<String> {
    validate_environment_id(id)
}

/// Попытка хода, внешнего эффекта или вопроса. Связывает записи одной
/// попытки и заменяет связи `parent_id` прежних таблиц.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct AttemptId(String);

impl AttemptId {
    /// Принимает 1..=64 символа из `[A-Za-z0-9_-]`, чтобы ID безопасно
    /// участвовал в именах файлов блокировок и не зависел от регистра.
    pub fn new(id: impl Into<String>) -> Result<Self, EnvironmentError> {
        validate_kind_id(id)
            .map(Self)
            .ok_or(EnvironmentError::InvalidAttemptId)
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

/// Вид записи ленты сессии, например `turn_started` или `tool_result`.
/// Каталог видов принадлежит протоколу; хранилище принимает любые
/// валидные имена, чтобы схема не менялась с каждым новым видом.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct RecordKind(String);

impl RecordKind {
    /// Принимает 1..=64 символа из `[A-Za-z0-9_-]`.
    pub fn new(id: impl Into<String>) -> Result<Self, EnvironmentError> {
        validate_kind_id(id)
            .map(Self)
            .ok_or(EnvironmentError::InvalidRecordKind)
    }

    /// Возвращает имя вида без нормализации.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RecordKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Вид кэшированного состояния сессии, например `queue` или `tasks`.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct StateKind(String);

impl StateKind {
    /// Принимает 1..=64 символа из `[A-Za-z0-9_-]`.
    pub fn new(id: impl Into<String>) -> Result<Self, EnvironmentError> {
        validate_kind_id(id)
            .map(Self)
            .ok_or(EnvironmentError::InvalidStateKind)
    }

    /// Возвращает имя вида без нормализации.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for StateKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Область Git внутри рабочего корня. Хранится явно и не заменяет ID диалога.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum GitContext {
    /// Корень без Git-истории.
    None,
    /// Полная ссылка ветки.
    Branch(GitRef),
    /// Отсоединённый HEAD по коммиту.
    Detached(CommitId),
}

/// Неизменная область диалога: системный диалог без корня либо рабочий корень
/// с явным контекстом Git. Область не меняется при переходах между проектами.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum ConversationScope {
    /// Системный диалог среды, не привязанный к проекту или корню.
    System,
    /// Диалог в рабочем корне и его области Git.
    Workspace {
        workspace: WorkspaceId,
        git: GitContext,
    },
}
