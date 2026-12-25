//! Каталог среды: проекты, рабочие корни и диалоги.
//!
//! Записи читаются и меняются транзакциями внутри хранилища; вызывающий код
//! получает только записи и ошибки. Заголовок и время активности — поля
//! диалога. Повтор регистрации корня не создаёт дубль и не выдаёт доверие.

use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension, TransactionBehavior, params};

use super::EnvironmentStore;
use super::error::EnvironmentError;
use super::ids::{
    CommitId, ConversationId, ConversationScope, GitContext, GitRef, ProjectId, WorkspaceId,
};
use crate::SessionId;

/// Проект: именованная пользователем группа связанных рабочих корней.
/// Имя меняется, ID — нет.
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectRecord {
    pub id: ProjectId,
    pub name: String,
    pub created_at_ms: i64,
}

/// Активная привязка рабочего корня: канонический путь и ревизия привязки.
/// Перенос с подтверждением меняет ревизию, копия получает другой ID.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceBinding {
    pub workspace: WorkspaceId,
    pub project: ProjectId,
    pub canonical_path: PathBuf,
    pub binding_revision: u64,
}

/// Сохранённый диалог с неизменной областью и полями каталога.
#[derive(Clone, Debug, PartialEq)]
pub struct ConversationRecord {
    pub id: ConversationId,
    pub scope: ConversationScope,
    /// Имя сессии, под которым диалог известен в своём рабочем корне.
    /// У диалога без имени (системного, диалога исполнителя) его нет.
    pub session: Option<String>,
    pub title: Option<String>,
    pub activity_at_ms: i64,
    /// Порядок создания внутри среды; порядок сообщений определяется
    /// внутри диалога отдельно.
    pub created_seq: i64,
}

/// Выборка каталога диалогов без чтения тел сообщений.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConversationFilter<'a> {
    All,
    System,
    Workspace(&'a WorkspaceId),
}

impl EnvironmentStore {
    /// Создаёт запись проекта. Повтор существующего ID отклоняется.
    pub fn create_project(
        &mut self,
        id: ProjectId,
        name: &str,
        at_ms: i64,
    ) -> Result<ProjectRecord, EnvironmentError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(EnvironmentError::BlankProjectName);
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists = transaction
            .query_row(
                "SELECT 1 FROM projects WHERE id = ?1",
                params![id.as_str()],
                |_| Ok(()),
            )
            .optional()?;
        if exists.is_some() {
            return Err(EnvironmentError::DuplicateProject { id });
        }
        transaction.execute(
            "INSERT INTO projects (id, name, created_at_ms) VALUES (?1, ?2, ?3)",
            params![id.as_str(), name, at_ms],
        )?;
        transaction.commit()?;
        Ok(ProjectRecord {
            id,
            name: name.to_owned(),
            created_at_ms: at_ms,
        })
    }

    /// Каталог проектов, новее выше.
    pub fn projects(&self) -> Result<Vec<ProjectRecord>, EnvironmentError> {
        let mut statement = self.connection.prepare(
            "SELECT id, name, created_at_ms FROM projects ORDER BY created_at_ms DESC, id",
        )?;
        let mut rows = statement.query([])?;
        let mut records = Vec::new();
        while let Some(row) = rows.next()? {
            let id = ProjectId::new(row.get::<_, String>(0)?)?;
            records.push(ProjectRecord {
                id,
                name: row.get(1)?,
                created_at_ms: row.get(2)?,
            });
        }
        Ok(records)
    }

    /// Регистрирует рабочий корень в проекте по каноническому пути.
    ///
    /// Повтор той же привязки возвращает существующую запись без изменений.
    /// Перенос корня в новый канонический путь подтверждается вызывающим
    /// кодом и повышает ревизию привязки. Канонический путь, уже связанный
    /// с другим корнем, и перенос корня в другой проект отклоняются.
    /// Хранилище не канонизирует путь: он приходит проверенным.
    pub fn register_workspace(
        &mut self,
        project: &ProjectId,
        workspace: WorkspaceId,
        canonical_path: &Path,
        at_ms: i64,
    ) -> Result<WorkspaceBinding, EnvironmentError> {
        validate_workspace_path(canonical_path)?;
        let path_bytes = path_bytes(canonical_path).to_vec();
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let project_exists = transaction
            .query_row(
                "SELECT 1 FROM projects WHERE id = ?1",
                params![project.as_str()],
                |_| Ok(()),
            )
            .optional()?;
        if project_exists.is_none() {
            return Err(EnvironmentError::UnknownProject {
                id: project.clone(),
            });
        }
        let existing = transaction
            .query_row(
                "SELECT project_id, canonical_path, binding_revision FROM workspaces WHERE id = ?1",
                params![workspace.as_str()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Vec<u8>>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?;
        if let Some((existing_project, existing_path, revision)) = existing {
            if existing_project != project.as_str() {
                return Err(EnvironmentError::WorkspaceProjectMismatch { workspace });
            }
            let binding = WorkspaceBinding {
                workspace: workspace.clone(),
                project: project.clone(),
                canonical_path: path_from_bytes(&existing_path),
                binding_revision: revision_at(revision)?,
            };
            if existing_path == path_bytes {
                // Re-registration of the same binding: no duplicate, no revision bump.
                return Ok(binding);
            }
            let revision = revision.checked_add(1).ok_or_else(corrupt_record)?;
            transaction.execute(
                "UPDATE workspaces SET canonical_path = ?2, binding_revision = ?3 WHERE id = ?1",
                params![workspace.as_str(), path_bytes, revision],
            )?;
            transaction.commit()?;
            return Ok(WorkspaceBinding {
                canonical_path: canonical_path.to_path_buf(),
                binding_revision: revision_at(revision)?,
                ..binding
            });
        }
        let bound_to = transaction
            .query_row(
                "SELECT id FROM workspaces WHERE canonical_path = ?1",
                params![path_bytes],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if bound_to.is_some() {
            return Err(EnvironmentError::WorkspacePathConflict {
                path: canonical_path.to_path_buf(),
            });
        }
        transaction.execute(
            "INSERT INTO workspaces (id, project_id, canonical_path, binding_revision, created_at_ms)
             VALUES (?1, ?2, ?3, 1, ?4)",
            params![workspace.as_str(), project.as_str(), path_bytes, at_ms],
        )?;
        transaction.commit()?;
        Ok(WorkspaceBinding {
            workspace,
            project: project.clone(),
            canonical_path: canonical_path.to_path_buf(),
            binding_revision: 1,
        })
    }

    /// Привязка корня по ID.
    pub fn workspace(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<Option<WorkspaceBinding>, EnvironmentError> {
        let mut statement = self.connection.prepare(
            "SELECT project_id, canonical_path, binding_revision FROM workspaces WHERE id = ?1",
        )?;
        let mut rows = statement.query(params![workspace.as_str()])?;
        match rows.next()? {
            None => Ok(None),
            Some(row) => {
                let binding =
                    workspace_binding(workspace.clone(), row.get(0)?, row.get(1)?, row.get(2)?)?;
                Ok(Some(binding))
            }
        }
    }

    /// Привязка корня по каноническому пути: повторное открытие папки
    /// использует существующую запись.
    pub fn workspace_by_path(
        &self,
        canonical_path: &Path,
    ) -> Result<Option<WorkspaceBinding>, EnvironmentError> {
        let mut statement = self.connection.prepare(
            "SELECT id, project_id, canonical_path, binding_revision FROM workspaces
             WHERE canonical_path = ?1",
        )?;
        let mut rows = statement.query(params![path_bytes(canonical_path)])?;
        match rows.next()? {
            None => Ok(None),
            Some(row) => {
                let workspace = WorkspaceId::new(row.get::<_, String>(0)?)?;
                let binding = workspace_binding(workspace, row.get(1)?, row.get(2)?, row.get(3)?)?;
                Ok(Some(binding))
            }
        }
    }

    /// Создаёт диалог с неизменной областью. `ConversationId` назначается
    /// при создании и не переиспользуется.
    pub fn create_conversation(
        &mut self,
        id: ConversationId,
        scope: ConversationScope,
        title: Option<&str>,
        at_ms: i64,
    ) -> Result<ConversationRecord, EnvironmentError> {
        self.insert_conversation(id, scope, title, at_ms)
    }

    fn insert_conversation(
        &mut self,
        id: ConversationId,
        scope: ConversationScope,
        title: Option<&str>,
        at_ms: i64,
    ) -> Result<ConversationRecord, EnvironmentError> {
        let title = validated_title(title)?;
        let (kind, workspace, git_kind, git_target) = scope_columns(&scope);
        if let Some(workspace) = workspace {
            let workspace = WorkspaceId::new(workspace.to_owned())?;
            let exists = self
                .connection
                .query_row(
                    "SELECT 1 FROM workspaces WHERE id = ?1",
                    params![workspace.as_str()],
                    |_| Ok(()),
                )
                .optional()?;
            if exists.is_none() {
                return Err(EnvironmentError::UnknownWorkspace { workspace });
            }
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO conversations
                (id, kind, workspace_id, git_kind, git_target, title, activity_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id.as_str(),
                kind,
                workspace,
                git_kind,
                git_target,
                title,
                at_ms,
            ],
        )?;
        let created_seq = transaction.last_insert_rowid();
        transaction.commit()?;
        Ok(ConversationRecord {
            id,
            scope,
            session: None,
            title,
            activity_at_ms: at_ms,
            created_seq,
        })
    }

    /// Диалог сессии `session` рабочего корня `workspace`.
    pub fn session(
        &self,
        workspace: &WorkspaceId,
        session: &SessionId,
    ) -> Result<Option<ConversationRecord>, EnvironmentError> {
        let mut statement = self.connection.prepare(
            "SELECT kind, workspace_id, git_kind, git_target, title, activity_at_ms, created_seq,
                    id, session
             FROM conversations WHERE workspace_id = ?1 AND session = ?2 AND hidden = 0",
        )?;
        let mut rows = statement.query(params![workspace.as_str(), session.as_str()])?;
        match rows.next()? {
            None => Ok(None),
            Some(row) => {
                let id = ConversationId::new(row.get::<_, String>(7)?)?;
                Ok(Some(conversation_row(id, row)?))
            }
        }
    }

    /// Диалог по ID. Открытие истории не требует наличия папки.
    pub fn conversation(
        &self,
        id: &ConversationId,
    ) -> Result<Option<ConversationRecord>, EnvironmentError> {
        let mut statement = self.connection.prepare(
            "SELECT kind, workspace_id, git_kind, git_target, title, activity_at_ms, created_seq,
                    id, session
             FROM conversations WHERE id = ?1",
        )?;
        let mut rows = statement.query(params![id.as_str()])?;
        match rows.next()? {
            None => Ok(None),
            Some(row) => Ok(Some(conversation_row(id.clone(), row)?)),
        }
    }

    /// Меняет заголовок диалога. Пустой и пробельный заголовок отклоняется.
    pub fn rename_conversation(
        &self,
        id: &ConversationId,
        title: Option<&str>,
    ) -> Result<(), EnvironmentError> {
        let title = validated_title(title)?;
        let changed = self.connection.execute(
            "UPDATE conversations SET title = ?2 WHERE id = ?1",
            params![id.as_str(), title],
        )?;
        if changed == 0 {
            return Err(EnvironmentError::UnknownConversation { id: id.clone() });
        }
        Ok(())
    }

    /// Отмечает активность диалога; вызывается вместе с завершением хода.
    pub fn touch_conversation(
        &self,
        id: &ConversationId,
        at_ms: i64,
    ) -> Result<(), EnvironmentError> {
        let changed = self.connection.execute(
            "UPDATE conversations SET activity_at_ms = ?2 WHERE id = ?1",
            params![id.as_str(), at_ms],
        )?;
        if changed == 0 {
            return Err(EnvironmentError::UnknownConversation { id: id.clone() });
        }
        Ok(())
    }

    /// Каталог диалогов без тел сообщений, новее выше. Открытие не запускает
    /// ход и не захватывает право записи.
    pub fn conversations(
        &self,
        filter: ConversationFilter<'_>,
    ) -> Result<Vec<ConversationRecord>, EnvironmentError> {
        let sql = match filter {
            ConversationFilter::All => {
                "SELECT kind, workspace_id, git_kind, git_target, title, activity_at_ms, created_seq,
                        id, session
                 FROM conversations ORDER BY activity_at_ms DESC, created_seq DESC"
            }
            ConversationFilter::System => {
                "SELECT kind, workspace_id, git_kind, git_target, title, activity_at_ms, created_seq,
                        id, session
                 FROM conversations WHERE kind = 'system'
                 ORDER BY activity_at_ms DESC, created_seq DESC"
            }
            ConversationFilter::Workspace(_) => {
                "SELECT kind, workspace_id, git_kind, git_target, title, activity_at_ms, created_seq,
                        id, session
                 FROM conversations WHERE workspace_id = ?1 AND hidden = 0
                 ORDER BY activity_at_ms DESC, created_seq DESC"
            }
        };
        let workspace = match filter {
            ConversationFilter::Workspace(workspace) => Some(workspace.clone()),
            _ => None,
        };
        let mut statement = self.connection.prepare(sql)?;
        let mut rows = match workspace {
            Some(workspace) => statement.query(params![workspace.as_str()])?,
            None => statement.query([])?,
        };
        let mut records = Vec::new();
        while let Some(row) = rows.next()? {
            let id = ConversationId::new(row.get::<_, String>(7)?)?;
            records.push(conversation_row(id, row)?);
        }
        Ok(records)
    }
}

fn conversation_row(
    id: ConversationId,
    row: &rusqlite::Row<'_>,
) -> Result<ConversationRecord, EnvironmentError> {
    let kind: String = row.get(0)?;
    let workspace_id: Option<String> = row.get(1)?;
    let git_kind: Option<String> = row.get(2)?;
    let git_target: Option<String> = row.get(3)?;
    let scope = match kind.as_str() {
        "system" => ConversationScope::System,
        "workspace" => {
            let workspace = WorkspaceId::new(workspace_id.ok_or_else(corrupt_record)?)?;
            ConversationScope::Workspace {
                workspace,
                git: git_from_columns(git_kind, git_target)?,
            }
        }
        _ => return Err(corrupt_record()),
    };
    Ok(ConversationRecord {
        id,
        scope,
        session: row.get(8)?,
        title: row.get(4)?,
        activity_at_ms: row.get(5)?,
        created_seq: row.get(6)?,
    })
}

fn git_from_columns(
    git_kind: Option<String>,
    git_target: Option<String>,
) -> Result<GitContext, EnvironmentError> {
    match (git_kind.as_deref(), git_target) {
        (Some("none"), None) => Ok(GitContext::None),
        (Some("branch"), Some(target)) => Ok(GitContext::Branch(GitRef::new(target)?)),
        (Some("detached"), Some(target)) => Ok(GitContext::Detached(CommitId::new(target)?)),
        _ => Err(corrupt_record()),
    }
}

fn workspace_binding(
    workspace: WorkspaceId,
    project_id: String,
    canonical_path: Vec<u8>,
    binding_revision: i64,
) -> Result<WorkspaceBinding, EnvironmentError> {
    Ok(WorkspaceBinding {
        workspace,
        project: ProjectId::new(project_id)?,
        canonical_path: path_from_bytes(&canonical_path),
        binding_revision: revision_at(binding_revision)?,
    })
}

pub(super) fn scope_columns(
    scope: &ConversationScope,
) -> (
    &'static str,
    Option<&str>,
    Option<&'static str>,
    Option<&str>,
) {
    match scope {
        ConversationScope::System => ("system", None, None, None),
        ConversationScope::Workspace { workspace, git } => match git {
            GitContext::None => ("workspace", Some(workspace.as_str()), Some("none"), None),
            GitContext::Branch(reference) => (
                "workspace",
                Some(workspace.as_str()),
                Some("branch"),
                Some(reference.as_str()),
            ),
            GitContext::Detached(commit) => (
                "workspace",
                Some(workspace.as_str()),
                Some("detached"),
                Some(commit.as_str()),
            ),
        },
    }
}

fn validated_title(title: Option<&str>) -> Result<Option<String>, EnvironmentError> {
    match title {
        None => Ok(None),
        Some(title) if title.trim().is_empty() => Err(EnvironmentError::BlankConversationTitle),
        Some(title) => Ok(Some(title.trim().to_owned())),
    }
}

fn validate_workspace_path(path: &Path) -> Result<(), EnvironmentError> {
    let bytes = path_bytes(path);
    if bytes.is_empty() || bytes.contains(&0) {
        return Err(EnvironmentError::InvalidWorkspacePath {
            path: path.to_path_buf(),
        });
    }
    if !path.is_absolute() {
        return Err(EnvironmentError::RelativeWorkspacePath {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn path_bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_encoded_bytes()
}

fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    // SAFETY: the bytes were produced by `as_encoded_bytes` of a valid path,
    // and the constructor restores exactly that value.
    PathBuf::from(unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(bytes) })
}

fn revision_at(revision: i64) -> Result<u64, EnvironmentError> {
    u64::try_from(revision).map_err(|_| corrupt_record())
}

/// Строка противоречит схеме: ограничения блокируют запись таких значений.
pub(super) fn corrupt_record() -> EnvironmentError {
    EnvironmentError::Sqlite(rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        "environment record violates its schema constraints".into(),
    ))
}
