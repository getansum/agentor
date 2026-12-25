//! Каталог сессий рабочего корня: номера, заголовки, выбор и предпочтения.
//!
//! Сессия — диалог рабочего корня с именем, уникальным в этом корне, и
//! номером, который корень не выдаёт повторно. Список разделён по области
//! Git ([`SessionScope`]): ветки одного корня не видят сессии друг друга.
//! Настройки сессии — состояние `settings` её ленты; каталог только
//! показывает его. Удаление скрывает сессию: записи остаются.

use rusqlite::{OptionalExtension, Transaction, params};

use super::EnvironmentStore;
use super::catalog::{corrupt_record, scope_columns};
use super::error::EnvironmentError;
use super::ids::{ConversationId, ConversationScope, GitContext, WorkspaceId};
use super::records::{NewSessionEntry, Seq, insert_entries, mirror, parse_payload};
use crate::SessionId;

const UNTITLED: &str = "Untitled";

/// Сессии одного рабочего корня в одной области Git.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionScope {
    pub workspace: WorkspaceId,
    pub git: GitContext,
}

impl SessionScope {
    /// Ключ области Git в таблице выбора.
    fn git_key(&self) -> String {
        match &self.git {
            GitContext::None => "none".into(),
            GitContext::Branch(reference) => format!("branch:{}", reference.as_str()),
            GitContext::Detached(commit) => format!("detached:{}", commit.as_str()),
        }
    }

    fn conversation_scope(&self) -> ConversationScope {
        ConversationScope::Workspace {
            workspace: self.workspace.clone(),
            git: self.git.clone(),
        }
    }
}

/// Строка каталога сессий без тел сообщений.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionEntry {
    /// Номер в рабочем корне; не выдаётся повторно.
    pub number: i64,
    /// Имя сессии в рабочем корне.
    pub id: SessionId,
    pub conversation: ConversationId,
    pub title: String,
    /// Последняя выбранная сессия своей области.
    pub active: bool,
    /// Время последнего выбора, секунды Unix.
    pub last_active: Option<i64>,
    /// Настройки и позиция записи, которая их сохранила.
    pub settings: Option<(Seq, serde_json::Value)>,
}

/// Откуда взят заголовок: автоматический заменяется предложенным, данный
/// пользователем — нет.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TitleSource<'a> {
    /// `None` — заголовка ещё нет.
    Automatic(Option<&'a str>),
    User(&'a str),
}

/// Новая сессия каталога.
pub struct NewSession<'a> {
    pub conversation: ConversationId,
    pub id: &'a SessionId,
    pub title: TitleSource<'a>,
    pub at_ms: i64,
    /// Начальные записи ленты: создаются вместе с сессией.
    pub records: &'a [NewSessionEntry],
}

/// Предпочтения для новых сессий области.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionPreferences {
    pub model: Option<String>,
    pub mode: Option<String>,
}

impl EnvironmentStore {
    /// Создаёт сессию с начальными записями одной транзакцией. Имя, занятое в
    /// корне, отклоняется с [`EnvironmentError::SessionExists`]: в разных
    /// корнях одно имя называет разные диалоги.
    pub fn create_session(
        &mut self,
        scope: &SessionScope,
        session: NewSession<'_>,
    ) -> Result<SessionEntry, EnvironmentError> {
        let transaction = self.immediate()?;
        let taken: bool = transaction.query_row(
            "SELECT EXISTS (SELECT 1 FROM conversations
                WHERE workspace_id = ?1 AND session = ?2 AND hidden = 0)",
            params![scope.workspace.as_str(), session.id.as_str()],
            |row| row.get(0),
        )?;
        if taken {
            return Err(EnvironmentError::SessionExists {
                session: session.id.as_str().to_owned(),
            });
        }
        let number: i64 = transaction
            .query_row(
                "UPDATE workspaces SET last_number = last_number + 1 WHERE id = ?1
                 RETURNING last_number",
                [scope.workspace.as_str()],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| EnvironmentError::UnknownWorkspace {
                workspace: scope.workspace.clone(),
            })?;
        let (title, pinned) = match session.title {
            TitleSource::Automatic(title) => (title, false),
            TitleSource::User(title) => (Some(title), true),
        };
        let title = title.map(str::trim).filter(|title| !title.is_empty());
        if pinned && title.is_none() {
            return Err(EnvironmentError::BlankConversationTitle);
        }
        let conversation_scope = scope.conversation_scope();
        let (kind, workspace, git_kind, git_target) = scope_columns(&conversation_scope);
        transaction.execute(
            "INSERT INTO conversations
                (id, kind, workspace_id, git_kind, git_target, title, activity_at_ms, session,
                 number, title_pinned)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                session.conversation.as_str(),
                kind,
                workspace,
                git_kind,
                git_target,
                title,
                session.at_ms,
                session.id.as_str(),
                number,
                pinned
            ],
        )?;
        let positions = insert_entries(&transaction, &session.conversation, session.records)?;
        let entry = entry(&transaction, &session.conversation)?;
        transaction.commit()?;
        mirror(&session.conversation, session.records, &positions);
        Ok(entry)
    }

    /// Сессии области по возрастанию номера.
    pub fn sessions(&self, scope: &SessionScope) -> Result<Vec<SessionEntry>, EnvironmentError> {
        let conversation_scope = scope.conversation_scope();
        let (_, workspace, git_kind, git_target) = scope_columns(&conversation_scope);
        let mut statement = self.connection.prepare(&format!(
            "{ENTRY} WHERE c.workspace_id = ?1 AND c.git_kind = ?2 AND c.git_target IS ?3
                AND c.number IS NOT NULL AND c.hidden = 0
             ORDER BY c.number"
        ))?;
        let mut rows = statement.query(params![workspace, git_kind, git_target])?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next()? {
            entries.push(entry_row(row)?);
        }
        Ok(entries)
    }

    /// Строка каталога диалога-сессии; скрытая сессия неизвестна.
    pub fn session_entry(
        &self,
        conversation: &ConversationId,
    ) -> Result<Option<SessionEntry>, EnvironmentError> {
        entry_of(&self.connection, conversation)
    }

    /// Делает сессию последней выбранной в её области.
    pub fn select_session(
        &mut self,
        conversation: &ConversationId,
        at: i64,
    ) -> Result<SessionEntry, EnvironmentError> {
        let transaction = self.immediate()?;
        let scope = scope_of(&transaction, conversation)?;
        transaction.execute(
            "INSERT INTO session_focus (workspace_id, git, selected) VALUES (?1, ?2, ?3)
             ON CONFLICT(workspace_id, git) DO UPDATE SET selected = excluded.selected",
            params![
                scope.workspace.as_str(),
                scope.git_key(),
                conversation.as_str()
            ],
        )?;
        transaction.execute(
            "UPDATE conversations SET selected_at = ?2 WHERE id = ?1",
            params![conversation.as_str(), at],
        )?;
        let entry = entry(&transaction, conversation)?;
        transaction.commit()?;
        Ok(entry)
    }

    /// Предлагает заголовок. Пустое предложение и сессия, названная
    /// пользователем, ничего не меняют.
    pub fn suggest_title(
        &self,
        conversation: &ConversationId,
        title: &str,
    ) -> Result<bool, EnvironmentError> {
        let title = title.trim();
        if title.is_empty() {
            return Ok(false);
        }
        Ok(self.connection.execute(
            "UPDATE conversations SET title = ?2
             WHERE id = ?1 AND title_pinned = 0 AND title IS NOT ?2 AND number IS NOT NULL",
            params![conversation.as_str(), title],
        )? == 1)
    }

    /// Заголовок, данный пользователем: предложения его больше не меняют,
    /// даже если он совпал с прежним.
    pub fn rename_session(
        &self,
        conversation: &ConversationId,
        title: &str,
    ) -> Result<SessionEntry, EnvironmentError> {
        let title = title.trim();
        if title.is_empty() {
            return Err(EnvironmentError::BlankConversationTitle);
        }
        self.connection.execute(
            "UPDATE conversations SET title = ?2, title_pinned = 1
             WHERE id = ?1 AND number IS NOT NULL AND hidden = 0",
            params![conversation.as_str(), title],
        )?;
        entry(&self.connection, conversation)
    }

    /// Убирает сессию из каталога и освобождает её имя. Записи остаются, номер
    /// не выдаётся снова. Выбранная сессия отклоняется с
    /// [`EnvironmentError::SessionSelected`].
    pub fn hide_session(&mut self, conversation: &ConversationId) -> Result<(), EnvironmentError> {
        let transaction = self.immediate()?;
        if entry(&transaction, conversation)?.active {
            return Err(EnvironmentError::SessionSelected {
                id: conversation.clone(),
            });
        }
        transaction.execute(
            "UPDATE conversations SET hidden = 1 WHERE id = ?1",
            [conversation.as_str()],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Предпочтения для новых сессий области.
    pub fn session_preferences(
        &self,
        scope: &SessionScope,
    ) -> Result<SessionPreferences, EnvironmentError> {
        Ok(self
            .connection
            .query_row(
                "SELECT model, mode FROM session_focus WHERE workspace_id = ?1 AND git = ?2",
                params![scope.workspace.as_str(), scope.git_key()],
                |row| {
                    Ok(SessionPreferences {
                        model: row.get(0)?,
                        mode: row.get(1)?,
                    })
                },
            )
            .optional()?
            .unwrap_or_default())
    }

    /// Запоминает названные предпочтения; `None` оставляет прежнее значение.
    pub fn remember_preferences(
        &self,
        scope: &SessionScope,
        preferences: &SessionPreferences,
    ) -> Result<(), EnvironmentError> {
        self.connection.execute(
            "INSERT INTO session_focus (workspace_id, git, model, mode) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(workspace_id, git) DO UPDATE SET
                model = coalesce(excluded.model, model), mode = coalesce(excluded.mode, mode)",
            params![
                scope.workspace.as_str(),
                scope.git_key(),
                preferences.model,
                preferences.mode
            ],
        )?;
        Ok(())
    }

    /// Отметка изменений, сравнимая только в этом соединении. Чужие коммиты
    /// меняют `data_version`, свои записи — счётчик изменений. Посторонняя
    /// запись тоже может её сдвинуть.
    pub fn change_stamp(&self) -> Result<(i64, u64), EnvironmentError> {
        let external = self
            .connection
            .query_row("PRAGMA data_version", [], |row| row.get(0))?;
        Ok((external, self.connection.total_changes()))
    }
}

const ENTRY: &str = "SELECT c.number, c.session, c.id, c.title, c.selected_at,
        EXISTS (SELECT 1 FROM session_focus f WHERE f.selected = c.id),
        s.seq, s.payload
     FROM conversations c
     LEFT JOIN session_state s ON s.conversation_id = c.id AND s.kind = 'settings'";

fn entry(
    connection: &rusqlite::Connection,
    conversation: &ConversationId,
) -> Result<SessionEntry, EnvironmentError> {
    entry_of(connection, conversation)?.ok_or_else(|| EnvironmentError::UnknownConversation {
        id: conversation.clone(),
    })
}

fn entry_of(
    connection: &rusqlite::Connection,
    conversation: &ConversationId,
) -> Result<Option<SessionEntry>, EnvironmentError> {
    let mut statement = connection.prepare(&format!(
        "{ENTRY} WHERE c.id = ?1 AND c.number IS NOT NULL AND c.hidden = 0"
    ))?;
    let mut rows = statement.query([conversation.as_str()])?;
    rows.next()?.map(entry_row).transpose()
}

fn entry_row(row: &rusqlite::Row<'_>) -> Result<SessionEntry, EnvironmentError> {
    let settings = match (
        row.get::<_, Option<i64>>(6)?,
        row.get::<_, Option<String>>(7)?,
    ) {
        (Some(seq), Some(payload)) => Some((
            Seq(u64::try_from(seq).map_err(|_| corrupt_record())?),
            parse_payload(&payload)?,
        )),
        _ => None,
    };
    Ok(SessionEntry {
        number: row.get(0)?,
        id: SessionId::new(row.get::<_, String>(1)?).map_err(|_| corrupt_record())?,
        conversation: ConversationId::new(row.get::<_, String>(2)?)?,
        title: row
            .get::<_, Option<String>>(3)?
            .unwrap_or_else(|| UNTITLED.into()),
        last_active: row.get(4)?,
        active: row.get(5)?,
        settings,
    })
}

fn scope_of(
    transaction: &Transaction<'_>,
    conversation: &ConversationId,
) -> Result<SessionScope, EnvironmentError> {
    use super::ids::{CommitId, GitRef};
    let (workspace, kind, target) = transaction
        .query_row(
            "SELECT workspace_id, git_kind, git_target FROM conversations
             WHERE id = ?1 AND number IS NOT NULL AND hidden = 0",
            [conversation.as_str()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| EnvironmentError::UnknownConversation {
            id: conversation.clone(),
        })?;
    Ok(SessionScope {
        workspace: WorkspaceId::new(workspace)?,
        git: match (kind.as_str(), target) {
            ("none", None) => GitContext::None,
            ("branch", Some(target)) => GitContext::Branch(GitRef::new(target)?),
            ("detached", Some(target)) => GitContext::Detached(CommitId::new(target)?),
            _ => return Err(corrupt_record()),
        },
    })
}
