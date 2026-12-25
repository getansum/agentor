//! Локальные SQLite-хранилища снимков сессий, истории файлов, байтов версий
//! и явных решений о доверии рабочим каталогам.
//!
//! [`FileHistoryStore`] ведёт отдельную базу подтверждённых пакетов изменений.
//! [`FileVersionStore`] хранит байты в другой базе и возвращает ссылки для
//! журнала. Вызывающий код связывает запись версии с записью изменения и
//! управляет рабочим деревом.
//!
//! Вызывающий код выбирает путь к выделенному файлу базы, присваивает ID сессии
//! и определяет формат её снимка. Хранилище не интерпретирует содержимое.
//! Оно хранит один снимок на ID и поддерживает ограниченный перебор снимков.
//! Отдельные записи внешних действий сохраняют намерение и необязательный итог.
//! Отсутствие итога не подтверждает, был ли внешний эффект совершён.
//! История ревизий, ветвление и восстановление выполнения не входят в этот контракт.
//! Снимок передаётся целиком, его размер ограничен доступной памятью и лимитами SQLite.
//!
//! ```no_run
//! use agentor_storage::{SessionId, SessionPayload, SessionStore, StorageError};
//!
//! fn main() -> Result<(), StorageError> {
//!     let mut store = SessionStore::open("sessions.sqlite3")?;
//!     let id = SessionId::new("session-1")?;
//!     let snapshot = SessionPayload { version: 1, bytes: b"snapshot".to_vec() };
//!     store.save(&id, &snapshot)?;
//!     assert_eq!(store.load(&id)?, Some(snapshot));
//!     Ok(())
//! }
//! ```

mod database;
mod environment;
mod history;
mod history_store;
mod observation_index;
pub mod project_local;
mod session;
mod sqlite;
mod version_store;
mod workspace_trust;

pub use history::{
    ChangeSetId, ChangeSetOrigin, FileChange, FileHistoryError, FileRevision, FileVersionId,
    HistoryCoverage, HistoryPath, HistoryWorkspaceId, RecentFileHistory, RecordedFileChange,
};
pub use history_store::FileHistoryStore;
pub use observation_index::ObservationIndex;
pub use session::{SessionId, SessionPayload, StorageError};
pub use sqlite::{
    DialogueCursor, DialoguePage, DialoguePageStart, DialogueProjection, ExternalActionRecord,
    PendingExternalAction, SessionEntry, SessionStore,
};
pub use version_store::{FileVersionError, FileVersionStore};
pub use workspace_trust::{WorkspaceTrustDecision, WorkspaceTrustError, WorkspaceTrustStore};
mod embedding_cache;
pub use embedding_cache::EmbeddingCache;
pub use environment::{
    AttemptId, CommitId, ConversationFilter, ConversationId, ConversationLock, ConversationRecord,
    ConversationScope, EnvironmentError, EnvironmentRoot, EnvironmentStore, GitContext, GitRef,
    NewSessionRecord, NewSessionState, ObjectId, ProjectId, ProjectRecord, RecordKind, Seq,
    SessionRecord, SessionStateEntry, SessionTimeline, StateKind, WorkspaceBinding, WorkspaceId,
};
