//! Хранилища Agentor: среда с сессиями, история файлов, байты версий и явные
//! решения о доверии рабочим каталогам.
//!
//! [`EnvironmentStore`] — единственный дом сохранённых сессий: проекты,
//! рабочие корни, каталог сессий, их ленты и неизменяемые объекты
//! (`docs/environment-storage.md`, `docs/session-event-log.md`).
//! [`FileHistoryStore`] ведёт отдельную базу подтверждённых пакетов изменений
//! проекта, [`FileVersionStore`] хранит байты в другой базе и возвращает
//! ссылки для неё. Вызывающий код связывает запись версии с записью изменения
//! и управляет рабочим деревом.

mod database;
mod environment;
mod history;
mod history_store;
mod observation_index;
pub mod project_local;
mod session;
mod version_store;
mod workspace_trust;

pub use history::{
    ChangeSetId, ChangeSetOrigin, FileChange, FileHistoryError, FileRevision, FileVersionId,
    HistoryCoverage, HistoryPath, HistoryWorkspaceId, RecentFileHistory, RecordedFileChange,
};
pub use history_store::FileHistoryStore;
pub use observation_index::ObservationIndex;
pub use session::{InvalidSessionId, SessionId};
pub use version_store::{FileVersionError, FileVersionStore};
pub use workspace_trust::{WorkspaceTrustDecision, WorkspaceTrustError, WorkspaceTrustStore};
mod embedding_cache;
pub use embedding_cache::EmbeddingCache;
pub use environment::{
    AttemptId, CommitId, ConversationFilter, ConversationId, ConversationLock, ConversationRecord,
    ConversationScope, ENVIRONMENT_OVERRIDE, EnvironmentError, EnvironmentRoot, EnvironmentStore,
    GitContext, GitRef, NewSession, NewSessionEntry, NewSessionRecord, NewSessionState, ObjectId,
    ProjectId, ProjectRecord, RecordKind, Seq, SessionEntry, SessionPreferences, SessionRecord,
    SessionScope, SessionStateEntry, SessionTimeline, SettingChange, SettingInitiator,
    SettingNotice, SettingWrite, StateKind, StoredSetting, TitleSource, WorkspaceBinding,
    WorkspaceId,
};
