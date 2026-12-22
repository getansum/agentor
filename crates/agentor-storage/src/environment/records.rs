//! Записи сессии: append-only `records` с `seq` и токен конкурентного
//! доступа `revision` (механика `docs/session-event-log.md`) на записях
//! среды `docs/environment-storage.md`.
//!
//! Дельты (сообщения, вызовы инструментов, события хода) живут только в
//! `records`; полное состояние (очередь, задачи, настройки) дополнительно
//! кэшируется в `session_state` той же транзакцией, чтобы открытие длинной
//! сессии не читало всю историю. Кэш перестраивается из записей; связь
//! записи с попыткой хода задаёт `attempt_id`, ответ на вопрос или
//! продолжение после остановки ссылается на `parent_attempt_id`.

use rusqlite::OptionalExtension;

use super::EnvironmentStore;
use super::error::EnvironmentError;
use super::ids::{AttemptId, ConversationId, RecordKind, StateKind};

/// Позиция в ленте диалога: порядок внутри диалога, не время.
#[derive(Clone, Copy, Debug, Eq, Ord, Hash, PartialEq, PartialOrd)]
pub struct Seq(pub u64);

/// Упорядоченная запись сессии. Добавляется, но не переписывается.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionRecord {
    pub seq: Seq,
    pub at_ms: i64,
    pub kind: RecordKind,
    /// Попытка хода, эффекта или вопроса, к которой относится запись.
    pub attempt: Option<AttemptId>,
    /// Попытка, которую завершает эта запись (ответ на вопрос, продолжение).
    pub parent_attempt: Option<AttemptId>,
    pub payload: serde_json::Value,
}

/// Кэш текущего значения по виду состояния; перестраивается из `records`.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionStateEntry {
    pub kind: StateKind,
    pub seq: Seq,
    pub payload: serde_json::Value,
}

/// Лента диалога: записи после `after_seq` и токен конкурентного доступа.
/// `next_seq` совпадает с последним `seq`; пустая лента даёт 0.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionTimeline {
    pub revision: u64,
    pub next_seq: Seq,
    pub records: Vec<SessionRecord>,
}

impl EnvironmentStore {
    /// Добавляет запись и продвигает `revision` одной транзакцией.
    ///
    /// `expected` — токен из последнего чтения; несовпадение даёт
    /// [`EnvironmentError::RevisionConflict`] и запись не выполняется.
    /// Позиция записи назначается хранилищем и возвращается.
    pub fn append_record(
        &mut self,
        conversation: &ConversationId,
        expected: u64,
        record: NewSessionRecord,
    ) -> Result<SessionRecord, EnvironmentError> {
        let payload = payload_object(&record.payload)?;
        let transaction = self.immediate()?;
        require_conversation(&transaction, conversation)?;
        let head = conversation_head(&transaction, conversation)?;
        let revision = conversation_revision(&transaction, conversation)?;
        if revision != expected {
            return Err(EnvironmentError::RevisionConflict {
                expected,
                found: revision,
            });
        }
        let seq = head
            .seq
            .0
            .checked_add(1)
            .and_then(|seq| i64::try_from(seq).ok())
            .ok_or_else(corrupt_record)?;
        transaction.execute(
            "INSERT INTO session_records
                (conversation_id, seq, at_ms, kind, attempt_id, parent_attempt_id, payload)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                conversation.as_str(),
                seq,
                record.at_ms,
                record.kind.as_str(),
                record.attempt.as_ref().map(AttemptId::as_str),
                record.parent_attempt.as_ref().map(AttemptId::as_str),
                payload.to_string(),
            ],
        )?;
        transaction.execute(
            "UPDATE conversations
             SET revision = revision + 1, head_seq = ?2
             WHERE id = ?1",
            rusqlite::params![conversation.as_str(), seq],
        )?;
        transaction.commit()?;
        Ok(SessionRecord {
            seq: Seq(u64::try_from(seq).map_err(|_| corrupt_record())?),
            at_ms: record.at_ms,
            kind: record.kind,
            attempt: record.attempt,
            parent_attempt: record.parent_attempt,
            payload,
        })
    }

    /// Лента от `after_seq` до текущей головы с актуальным токеном.
    pub fn timeline(
        &self,
        conversation: &ConversationId,
        after_seq: Seq,
    ) -> Result<SessionTimeline, EnvironmentError> {
        let mut statement = self.connection.prepare(
            "SELECT seq, at_ms, kind, attempt_id, parent_attempt_id, payload
             FROM session_records WHERE conversation_id = ?1 AND seq > ?2 ORDER BY seq",
        )?;
        let mut records = Vec::new();
        let mut rows = statement.query(rusqlite::params![
            conversation.as_str(),
            i64::try_from(after_seq.0).map_err(|_| corrupt_record())?
        ])?;
        while let Some(row) = rows.next()? {
            records.push(record_row(row)?);
        }
        let head = self.connection.query_row(
            "SELECT revision, head_seq FROM conversations WHERE id = ?1",
            rusqlite::params![conversation.as_str()],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )?;
        let revision = revision_at(head.0)?;
        let head_seq = revision_at(head.1)?;
        Ok(SessionTimeline {
            revision,
            next_seq: Seq(head_seq),
            records,
        })
    }

    /// Более ранние записи страницей, от `before_seq` назад. Для прокрутки
    /// истории без чтения всей ленты.
    pub fn timeline_before(
        &self,
        conversation: &ConversationId,
        before_seq: Seq,
        limit: u32,
    ) -> Result<Vec<SessionRecord>, EnvironmentError> {
        let mut statement = self.connection.prepare(
            "SELECT seq, at_ms, kind, attempt_id, parent_attempt_id, payload
             FROM session_records
             WHERE conversation_id = ?1 AND seq < ?2
             ORDER BY seq DESC LIMIT ?3",
        )?;
        let mut rows = statement.query(rusqlite::params![
            conversation.as_str(),
            i64::try_from(before_seq.0).map_err(|_| corrupt_record())?,
            limit
        ])?;
        let mut records = Vec::new();
        while let Some(row) = rows.next()? {
            records.push(record_row(row)?);
        }
        // The query returned the page newest-first; history reads oldest-first.
        records.reverse();
        Ok(records)
    }

    /// Записывает состояние и обновляет кэш `session_state` той же
    /// транзакцией. `expected` — токен конкурентного доступа.
    pub fn put_state(
        &mut self,
        conversation: &ConversationId,
        expected: u64,
        state: NewSessionState,
    ) -> Result<SessionStateEntry, EnvironmentError> {
        let payload = payload_value(&state.payload)?;
        let transaction = self.immediate()?;
        require_conversation(&transaction, conversation)?;
        let revision = conversation_revision(&transaction, conversation)?;
        if revision != expected {
            return Err(EnvironmentError::RevisionConflict {
                expected,
                found: revision,
            });
        }
        let head = conversation_head(&transaction, conversation)?;
        let seq = head
            .seq
            .0
            .checked_add(1)
            .and_then(|seq| i64::try_from(seq).ok())
            .ok_or_else(corrupt_record)?;
        transaction.execute(
            "INSERT INTO session_records
                (conversation_id, seq, at_ms, kind, attempt_id, parent_attempt_id, payload)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                conversation.as_str(),
                seq,
                state.at_ms,
                state.kind.as_str(),
                state.attempt.as_ref().map(AttemptId::as_str),
                state.parent_attempt.as_ref().map(AttemptId::as_str),
                payload.to_string(),
            ],
        )?;
        transaction.execute(
            "INSERT INTO session_state (conversation_id, kind, seq, payload)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(conversation_id, kind) DO UPDATE SET seq = ?3, payload = ?4",
            rusqlite::params![
                conversation.as_str(),
                state.kind.as_str(),
                seq,
                payload.to_string(),
            ],
        )?;
        transaction.execute(
            "UPDATE conversations SET revision = revision + 1, head_seq = ?2 WHERE id = ?1",
            rusqlite::params![conversation.as_str(), seq],
        )?;
        transaction.commit()?;
        Ok(SessionStateEntry {
            kind: state.kind,
            seq: Seq(u64::try_from(seq).map_err(|_| corrupt_record())?),
            payload,
        })
    }

    /// Текущие значения состояния из кэша `session_state`.
    pub fn state(
        &self,
        conversation: &ConversationId,
    ) -> Result<Vec<SessionStateEntry>, EnvironmentError> {
        let mut statement = self.connection.prepare(
            "SELECT kind, seq, payload FROM session_state
             WHERE conversation_id = ?1 ORDER BY kind",
        )?;
        let mut rows = statement.query(rusqlite::params![conversation.as_str()])?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next()? {
            let kind = StateKind::new(row.get::<_, String>(0)?)?;
            let seq = Seq(revision_at(row.get::<_, i64>(1)?)?);
            let payload = parse_payload(&row.get::<_, String>(2)?)?;
            entries.push(SessionStateEntry { kind, seq, payload });
        }
        Ok(entries)
    }

    /// Текущий токен конкурентного доступа и позиция следующей записи.
    pub fn session_head(
        &self,
        conversation: &ConversationId,
    ) -> Result<(u64, Seq), EnvironmentError> {
        let head = self.connection.query_row(
            "SELECT revision, head_seq FROM conversations WHERE id = ?1",
            rusqlite::params![conversation.as_str()],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )?;
        Ok((revision_at(head.0)?, Seq(revision_at(head.1)?)))
    }

    /// Пересобирает кэш `session_state` из `records` (приёмка этапа 2:
    /// состояние восстанавливается из ленты). Переписывает кэш целиком.
    ///
    /// Для одного вида состояния побеждает запись с большим `seq`. Виды,
    /// у которых последняя запись — не запись состояния (например обычное
    /// сообщение), в кэш не попадают.
    pub fn rebuild_state(
        &mut self,
        conversation: &ConversationId,
        kinds: &[StateKind],
    ) -> Result<(), EnvironmentError> {
        let transaction = self.immediate()?;
        require_conversation(&transaction, conversation)?;
        transaction.execute(
            "DELETE FROM session_state WHERE conversation_id = ?1",
            rusqlite::params![conversation.as_str()],
        )?;
        for kind in kinds {
            transaction.execute(
                "INSERT INTO session_state (conversation_id, kind, seq, payload)
                 SELECT conversation_id, kind, seq, payload FROM session_records
                 WHERE conversation_id = ?1 AND kind = ?2
                 ORDER BY seq DESC LIMIT 1
                 ON CONFLICT(conversation_id, kind) DO UPDATE SET seq = excluded.seq, payload = excluded.payload",
                rusqlite::params![conversation.as_str(), kind.as_str()],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }
}

/// Новая запись без позиции: `seq` назначает хранилище.
#[derive(Clone, Debug, PartialEq)]
pub struct NewSessionRecord {
    pub at_ms: i64,
    pub kind: RecordKind,
    pub attempt: Option<AttemptId>,
    pub parent_attempt: Option<AttemptId>,
    pub payload: serde_json::Value,
}

/// Новое значение состояния: запись добавляется и кэш обновляется вместе.
#[derive(Clone, Debug, PartialEq)]
pub struct NewSessionState {
    pub at_ms: i64,
    pub kind: StateKind,
    pub attempt: Option<AttemptId>,
    pub parent_attempt: Option<AttemptId>,
    pub payload: serde_json::Value,
}

fn record_row(row: &rusqlite::Row<'_>) -> Result<SessionRecord, EnvironmentError> {
    let attempt = row
        .get::<_, Option<String>>(3)?
        .map(AttemptId::new)
        .transpose()?;
    let parent_attempt = row
        .get::<_, Option<String>>(4)?
        .map(AttemptId::new)
        .transpose()?;
    Ok(SessionRecord {
        seq: Seq(revision_at(row.get::<_, i64>(0)?)?),
        at_ms: row.get(1)?,
        kind: RecordKind::new(row.get::<_, String>(2)?)?,
        attempt,
        parent_attempt,
        payload: parse_payload(&row.get::<_, String>(5)?)?,
    })
}

fn parse_payload(text: &str) -> Result<serde_json::Value, EnvironmentError> {
    serde_json::from_str(text).map_err(EnvironmentError::RecordPayloadCorrupt)
}

fn payload_object(payload: &serde_json::Value) -> Result<serde_json::Value, EnvironmentError> {
    if !payload.is_object() {
        return Err(EnvironmentError::RecordPayloadNotObject);
    }
    Ok(payload.clone())
}

fn payload_value(payload: &serde_json::Value) -> Result<serde_json::Value, EnvironmentError> {
    // State payloads may be any JSON value; the record log keeps objects.
    if payload.is_object() {
        Ok(payload.clone())
    } else {
        Err(EnvironmentError::RecordPayloadNotObject)
    }
}

struct ConversationHead {
    seq: Seq,
}

fn require_conversation(
    transaction: &rusqlite::Transaction<'_>,
    conversation: &ConversationId,
) -> Result<(), EnvironmentError> {
    let exists = transaction
        .query_row(
            "SELECT 1 FROM conversations WHERE id = ?1",
            rusqlite::params![conversation.as_str()],
            |_| Ok(()),
        )
        .optional()?;
    if exists.is_none() {
        return Err(EnvironmentError::UnknownConversation {
            id: conversation.clone(),
        });
    }
    Ok(())
}

fn conversation_head(
    transaction: &rusqlite::Transaction<'_>,
    conversation: &ConversationId,
) -> Result<ConversationHead, EnvironmentError> {
    let head = transaction.query_row(
        "SELECT head_seq FROM conversations WHERE id = ?1",
        rusqlite::params![conversation.as_str()],
        |row| row.get::<_, i64>(0),
    )?;
    Ok(ConversationHead {
        seq: Seq(revision_at(head)?),
    })
}

fn conversation_revision(
    transaction: &rusqlite::Transaction<'_>,
    conversation: &ConversationId,
) -> Result<u64, EnvironmentError> {
    let revision = transaction.query_row(
        "SELECT revision FROM conversations WHERE id = ?1",
        rusqlite::params![conversation.as_str()],
        |row| row.get::<_, i64>(0),
    )?;
    revision_at(revision)
}

fn revision_at(revision: i64) -> Result<u64, EnvironmentError> {
    u64::try_from(revision).map_err(|_| corrupt_record())
}

/// Строка противоречит схеме: ограничения блокируют запись таких значений.
fn corrupt_record() -> EnvironmentError {
    EnvironmentError::Sqlite(rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        "environment record violates its schema constraints".into(),
    ))
}
