//! The sessions of one working root in one Git area: creation, selection,
//! titles, settings, preferences and removal.
//!
//! The catalog owns no session: it leads to the tapes. A session's settings
//! are a state on its tape and their form belongs to the client.

use agentor_protocol::{
    ContextPayload, DialoguePayload, FinishReason, GoalPayload, ModelPayload, Payload, Record,
    RecordKind, RecordSeq, ReplyEdited, RewindCreated, SessionRefWire, SettingsSaved,
};
use agentor_storage::{
    ConversationId, EnvironmentError, GitContext, NewSession, ProjectId, Seq, SessionEntry,
    SessionId, SessionPreferences, SessionScope, TitleSource, WorkspaceId,
};
use agentor_workspace::WorkspaceRoot;

use crate::{
    SessionTape, SharedEnvironment, TapeError,
    tape::{GOAL_STATE, SETTINGS_STATE, TapeEntry, now_ms, poisoned, random_id},
};

/// The state kind holding a session's settings.
const DEFAULT_TITLE: &str = "Default";
const TITLE_CHARS: usize = 72;

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error(transparent)]
    Tape(#[from] TapeError),
    #[error("session unavailable in this workspace or changed by another client")]
    SessionUnavailable,
    /// Only a message can end a copied dialogue.
    #[error("record #{} is not a message of this session", .0.0)]
    NotAMessage(RecordSeq),
    /// The continued operation belongs to the original session.
    #[error("cannot fork a pending question; use the original session or start a new one")]
    ForkPendingQuestion,
    #[error("cannot rewind: incomplete or ambiguous tool batch at record #{}", .0.0)]
    RewindToolBatch(RecordSeq),
    #[error("cannot rewind: ambiguous steering at record #{}", .0.0)]
    RewindSteering(RecordSeq),
    #[error("cannot save an empty assistant reply")]
    EmptyEditedReply,
}

impl From<EnvironmentError> for CatalogError {
    fn from(error: EnvironmentError) -> Self {
        Self::Tape(error.into())
    }
}

/// A clone shares the environment connection.
#[derive(Clone)]
pub struct SessionCatalog {
    store: SharedEnvironment,
    scope: SessionScope,
}

impl SessionCatalog {
    /// The catalog of `root`, which is registered in the environment on first
    /// use as the working root of a project of its own.
    pub fn open(
        store: SharedEnvironment,
        root: &WorkspaceRoot,
        git: GitContext,
    ) -> Result<Self, CatalogError> {
        let workspace = {
            let mut store = store.lock().map_err(|_| poisoned())?;
            match store.workspace_by_path(root.as_path())? {
                Some(binding) => binding.workspace,
                None => {
                    let now = now_ms();
                    let project = ProjectId::new(random_id())?;
                    let name = root.as_path().file_name().map_or_else(
                        || root.as_path().display().to_string(),
                        |name| name.to_string_lossy().into_owned(),
                    );
                    store.create_project(project.clone(), &name, now)?;
                    store
                        .register_workspace(
                            &project,
                            WorkspaceId::new(random_id())?,
                            root.as_path(),
                            now,
                        )?
                        .workspace
                }
            }
        };
        Ok(Self {
            store,
            scope: SessionScope { workspace, git },
        })
    }

    /// The catalog of a working root the environment already knows.
    pub fn find(
        store: SharedEnvironment,
        root: &WorkspaceRoot,
        git: GitContext,
    ) -> Result<Option<Self>, CatalogError> {
        let binding = store
            .lock()
            .map_err(|_| poisoned())?
            .workspace_by_path(root.as_path())?;
        Ok(binding.map(|binding| Self {
            store,
            scope: SessionScope {
                workspace: binding.workspace,
                git,
            },
        }))
    }

    /// The sessions of this area by number.
    pub fn list(&self) -> Result<Vec<SessionEntry>, CatalogError> {
        self.lock()?
            .sessions(&self.scope)?
            .into_iter()
            .map(with_settings)
            .collect()
    }

    pub fn entry(&self, number: i64) -> Result<Option<SessionEntry>, CatalogError> {
        Ok(self
            .list()?
            .into_iter()
            .find(|entry| entry.number == number))
    }

    /// The last selected session of this area.
    pub fn selected(&self) -> Result<Option<SessionEntry>, CatalogError> {
        Ok(self.list()?.into_iter().find(|entry| entry.active))
    }

    /// The selected session, or a new one when none was ever selected.
    pub fn selected_or_new(&self) -> Result<SessionEntry, CatalogError> {
        if let Some(entry) = self.selected()? {
            return Ok(entry);
        }
        let entry = self.create(TitleSource::Automatic(Some(DEFAULT_TITLE)), &[])?;
        self.select(&entry)
    }

    /// The session named `id`, created on first use. A name belongs to the
    /// working root: the session is found whichever Git area it began in.
    pub fn named(&self, id: &SessionId) -> Result<SessionEntry, CatalogError> {
        let known = {
            let store = self.lock()?;
            store
                .session(&self.scope.workspace, id)?
                .map(|record| store.session_entry(&record.id))
                .transpose()?
                .flatten()
        };
        match known {
            Some(entry) => with_settings(entry),
            None => self.insert(id, TitleSource::Automatic(Some(id.as_str())), &[]),
        }
    }

    /// A new session whose tape begins with `records`.
    pub fn create(
        &self,
        title: TitleSource<'_>,
        records: &[TapeEntry],
    ) -> Result<SessionEntry, CatalogError> {
        let id = SessionId::new(random_id()).map_err(|_| CatalogError::SessionUnavailable)?;
        self.insert(&id, title, records)
    }

    /// A new session with a copy of `source`'s dialogue: all of it with the
    /// goal, or through the message recorded at `through`, without its future.
    /// Attempts, queued input and settings stay with the source; a question it
    /// stopped at cannot be copied.
    pub fn fork(
        &self,
        source: &SessionEntry,
        title: TitleSource<'_>,
        through: Option<RecordSeq>,
    ) -> Result<SessionEntry, CatalogError> {
        let tape = self.tape(source);
        let mut records = tape.records(Seq(0))?;
        let mut goal = None;
        if let Some(through) = through {
            let end = records
                .iter()
                .position(|record| record.session.seq == through && is_message(&record.payload))
                .ok_or(CatalogError::NotAMessage(through))?;
            records.truncate(end + 1);
        } else {
            let restored = tape.restore()?;
            if restored.question.is_some() {
                return Err(CatalogError::ForkPendingQuestion);
            }
            goal = restored.goal;
        }
        let mut entries = Vec::new();
        for payload in copied_dialogue(records, through.is_some()) {
            entries.push(TapeEntry::dialogue(&payload)?);
        }
        if let Some(goal) = goal {
            entries.push(TapeEntry::state(
                GOAL_STATE,
                None,
                None,
                &Payload::Goal(GoalPayload::Changed(agentor_protocol::GoalChanged { goal })),
            )?);
        }
        self.create(title, &entries)
    }

    /// Creates an independent session before or through a message identified by
    /// its transcript opening record. The original conversation is not written.
    pub fn rewind(
        &self,
        source: &SessionEntry,
        title: TitleSource<'_>,
        anchor: RecordSeq,
        through: bool,
    ) -> Result<SessionEntry, CatalogError> {
        self.rewind_branch(source, title, anchor, through, None)
    }

    /// Branches before a completed assistant reply and saves a user-authored
    /// replacement in its place. The source and its effects are never changed.
    pub fn rewind_edit_reply(
        &self,
        source: &SessionEntry,
        title: TitleSource<'_>,
        anchor: RecordSeq,
        text: String,
    ) -> Result<SessionEntry, CatalogError> {
        if text.trim().is_empty() {
            return Err(CatalogError::EmptyEditedReply);
        }
        self.rewind_branch(source, title, anchor, false, Some(text))
    }

    fn rewind_branch(
        &self,
        source: &SessionEntry,
        title: TitleSource<'_>,
        anchor: RecordSeq,
        through: bool,
        replacement: Option<String>,
    ) -> Result<SessionEntry, CatalogError> {
        use crate::rewind::Cut;

        let source = self
            .entry(source.number)?
            .filter(|entry| entry.conversation == source.conversation)
            .ok_or(CatalogError::SessionUnavailable)?;
        let records = self.tape(&source).records(Seq(0))?;
        let lineage = RewindCreated {
            source: SessionRefWire {
                conversation: source.conversation.as_str().to_owned(),
                seq: anchor,
            },
            source_number: source.number,
            through,
        };
        let cut = match replacement {
            Some(text) => Cut::Edit(ReplyEdited {
                text,
                source: lineage.source.clone(),
            }),
            None if through => Cut::Through,
            None => Cut::Before,
        };
        let mut entries = vec![TapeEntry::record(
            RecordKind::RewindCreated,
            None,
            None,
            &Payload::Context(ContextPayload::RewindCreated(lineage)),
        )?];
        entries.extend(crate::rewind::prefix(&records, anchor, cut)?);
        self.create(title, &entries)
    }

    /// The original session number of this rewind, even if it is now hidden.
    pub fn rewind_source(&self, number: i64) -> Result<Option<i64>, CatalogError> {
        let Some(entry) = self.entry(number)? else {
            return Ok(None);
        };
        Ok(self
            .tape(&entry)
            .records_of(Seq(0), &[RecordKind::RewindCreated])?
            .into_iter()
            .find_map(|record| match record.payload {
                Payload::Context(ContextPayload::RewindCreated(created)) => {
                    Some(created.source_number)
                }
                _ => None,
            }))
    }

    fn insert(
        &self,
        id: &SessionId,
        title: TitleSource<'_>,
        records: &[TapeEntry],
    ) -> Result<SessionEntry, CatalogError> {
        let records: Vec<_> = records.iter().map(|entry| entry.0.clone()).collect();
        with_settings(self.lock()?.create_session(
            &self.scope,
            NewSession {
                conversation: ConversationId::new(random_id())?,
                id,
                title,
                at_ms: now_ms(),
                records: &records,
            },
        )?)
    }

    /// The session's conversation.
    pub fn tape(&self, entry: &SessionEntry) -> SessionTape {
        SessionTape::new(self.store.clone(), entry.conversation.clone())
    }

    /// Makes the session the last selected one of its area.
    pub fn select(&self, entry: &SessionEntry) -> Result<SessionEntry, CatalogError> {
        with_settings(
            self.lock()?
                .select_session(&entry.conversation, now_ms() / 1000)?,
        )
    }

    /// Replaces the settings `entry` was read with. Settings saved since by
    /// another client are kept and the write fails.
    pub fn save_settings(
        &self,
        entry: &SessionEntry,
        settings: &serde_json::Value,
    ) -> Result<SessionEntry, CatalogError> {
        self.save_settings_with(entry, settings, &[])
    }

    /// [`Self::save_settings`] together with `records`, in one transaction.
    pub fn save_settings_with(
        &self,
        entry: &SessionEntry,
        settings: &serde_json::Value,
        records: &[TapeEntry],
    ) -> Result<SessionEntry, CatalogError> {
        self.tape(entry)
            .replace_state_with(
                SETTINGS_STATE,
                entry.settings.as_ref().map(|(seq, _)| *seq),
                &Payload::Context(ContextPayload::SettingsSaved(SettingsSaved {
                    settings: settings.clone(),
                })),
                records,
            )
            .map_err(|error| match error {
                TapeError::StaleState(_) => CatalogError::SessionUnavailable,
                error => error.into(),
            })?;
        self.refresh(entry)
    }

    /// The entry as it is now.
    pub fn refresh(&self, entry: &SessionEntry) -> Result<SessionEntry, CatalogError> {
        self.lock()?
            .session_entry(&entry.conversation)?
            .ok_or(CatalogError::SessionUnavailable)
            .and_then(with_settings)
    }

    /// A name given by the user; suggestions no longer change it.
    pub fn rename(&self, entry: &SessionEntry, title: &str) -> Result<SessionEntry, CatalogError> {
        with_settings(self.lock()?.rename_session(&entry.conversation, title)?)
    }

    /// Removes the session from the catalog; its records stay. The selected
    /// session and one another client is working in are refused.
    pub fn remove(&self, entry: &SessionEntry) -> Result<(), CatalogError> {
        let _owner = self.tape(entry).acquire()?;
        Ok(self.lock()?.hide_session(&entry.conversation)?)
    }

    /// The model and mode for new sessions of this area.
    pub fn preferences(&self) -> Result<SessionPreferences, CatalogError> {
        Ok(self.lock()?.session_preferences(&self.scope)?)
    }

    /// Remembers the named preferences; `None` keeps the earlier value.
    pub fn remember(&self, preferences: &SessionPreferences) -> Result<(), CatalogError> {
        Ok(self
            .lock()?
            .remember_preferences(&self.scope, preferences)?)
    }

    /// A change stamp comparable only on this connection.
    pub fn stamp(&self) -> Result<(i64, u64), CatalogError> {
        Ok(self.lock()?.change_stamp()?)
    }

    pub(crate) fn scope(&self) -> &SessionScope {
        &self.scope
    }

    pub(crate) fn lock(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, agentor_storage::EnvironmentStore>, TapeError> {
        self.store.lock().map_err(|_| poisoned())
    }
}

impl SessionTape {
    /// Offers a display title taken from the conversation. Best effort: a
    /// failed suggestion must not undo the work it describes.
    pub fn suggest_title(&self, title: &str) {
        let Some(title) = short_title(title) else {
            return;
        };
        let result = self
            .storage()
            .lock()
            .map_err(|_| poisoned())
            .and_then(|store| Ok(store.suggest_title(self.conversation(), &title)?));
        if let Err(error) = result {
            agentor_diagnostics::warn!(event = "session_title_failed", %error);
        }
    }
}

fn short_title(title: &str) -> Option<String> {
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = title.chars().filter(|c| {
        !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    });
    let mut short: String = chars.by_ref().take(TITLE_CHARS).collect();
    if chars.next().is_some() {
        short.pop();
        short.push('…');
    }
    let short = short.trim();
    (!short.is_empty()).then(|| short.to_owned())
}

/// The storage keeps the settings as their record; clients see the value.
fn with_settings(mut entry: SessionEntry) -> Result<SessionEntry, CatalogError> {
    let decode = |(seq, value): (Seq, serde_json::Value)| -> Result<_, TapeError> {
        match serde_json::from_value(value)? {
            Payload::Context(ContextPayload::SettingsSaved(saved)) => {
                Ok(Some((seq, saved.settings)))
            }
            _ => Ok(None),
        }
    };
    entry.settings = entry.settings.map(decode).transpose()?.flatten();
    Ok(entry)
}

/// Whether the record is a message of the dialogue: what a user can fork from.
fn is_message(payload: &Payload) -> bool {
    matches!(
        payload,
        Payload::Dialogue(
            DialoguePayload::UserMessage(_)
                | DialoguePayload::SteeringAdmitted(_)
                | DialoguePayload::ReplyEdited(_)
        ) | Payload::Model(ModelPayload::StepCompleted(_))
    )
}

/// The records a copied dialogue consists of. The stream, attempts and
/// questions belong to the source. A dialogue `cut` at a model step leaves out
/// the calls the step made, so the provider state that describes them is left
/// out too.
fn copied_dialogue(records: Vec<Record>, cut: bool) -> Vec<Payload> {
    let mut copied: Vec<_> = records
        .into_iter()
        .map(|record| record.payload)
        .filter(|payload| {
            is_message(payload)
                || matches!(
                    payload,
                    Payload::Tools(_)
                        | Payload::Context(
                            ContextPayload::ContinuationUsed(_)
                                | ContextPayload::CompactionInstalled(_)
                                | ContextPayload::CompactionCleared(_)
                        )
                )
        })
        .collect();
    if cut
        && let [
            ..,
            Payload::Context(ContextPayload::ContinuationUsed(_)),
            Payload::Model(ModelPayload::StepCompleted(step)),
        ] = copied.as_slice()
        && step.finish_reason == FinishReason::ToolCalls
    {
        copied.remove(copied.len() - 2);
    }
    copied
}
