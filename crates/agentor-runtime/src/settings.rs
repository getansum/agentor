//! The permanent settings of a project and what they decide.
//!
//! `conversation.default_model` answers one question: which model does a new
//! conversation of this project start on? The order is the same for creating
//! a conversation and for telling what the next one would use, because both
//! call [`ProjectSettings::choose`]: the selected profile's own model, then
//! the project setting, then the ordinary choice. A conversation that already
//! has settings is never computed again.
//!
//! [`saved_default_model`] and [`reset_default_model`] work on the environment
//! alone, so an operator can recover without a model, a provider or a valid
//! configuration.

use std::{
    collections::BTreeSet,
    error::Error,
    path::Path,
    sync::{Arc, PoisonError, RwLock},
};

use agentor_config::Config;
use agentor_protocol::{
    ClientKind, ModelSource, SessionOrigin, SettingChanged, SettingError, SettingForecast,
    SettingKey, SettingPreview, SettingRequest, SettingState,
};
use agentor_storage::{EnvironmentError, EnvironmentRoot, StoredSetting};
use agentor_tools_host::HostSettings;

use crate::{
    WorkspaceRoot, project_data,
    session_store::{CatalogError, SessionCatalog, TapeError, new_change_id},
};

const DEFAULT_MODEL: SettingKey = SettingKey::ConversationDefaultModel;

/// The project's model for new conversations cannot be used. Nothing was
/// created: moving to another model is the operator's decision.
#[derive(Debug, thiserror::Error)]
#[error(
    "New conversations of this project use {model}, which is not available now. Choose another model with /default-model, or run 'agentor default-model --reset'."
)]
pub struct DefaultModelUnavailable {
    pub model: String,
}

/// The model of a new conversation, by the first rule that names one.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NewModel {
    /// The selected profile names its own model.
    Profile(String),
    /// The project setting at this revision.
    Project { model: String, revision: u64 },
    /// Neither: the last model selected by hand, the configured default or the
    /// model of the current conversation.
    Ordinary,
}

/// What the configuration offers now.
struct Models {
    config: Arc<Config>,
    /// Configured models that work over their connection.
    usable: BTreeSet<String>,
}

/// The settings of the project `sessions` belongs to, shared by the client,
/// the sessions it opened and their models.
pub(crate) struct ProjectSettings {
    sessions: SessionCatalog,
    models: RwLock<Arc<Models>>,
}

impl ProjectSettings {
    pub fn new(
        sessions: SessionCatalog,
        config: Arc<Config>,
        catalog: &crate::model_catalog::Catalog,
    ) -> Self {
        Self {
            sessions,
            models: RwLock::new(Models::new(config, catalog).into()),
        }
    }

    /// The configuration or the model catalog was read again.
    pub fn update(&self, config: Arc<Config>, catalog: &crate::model_catalog::Catalog) {
        *self.models.write().unwrap_or_else(PoisonError::into_inner) =
            Models::new(config, catalog).into();
    }

    fn models(&self) -> Arc<Models> {
        self.models
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The model of a conversation about to be created under `profile`.
    pub fn new_model(&self, profile: Option<&str>) -> Result<NewModel, Box<dyn Error>> {
        let models = self.models();
        let chosen = models.choose(profile, &self.sessions.setting(DEFAULT_MODEL)?);
        if let NewModel::Project { model, .. } = &chosen
            && !models.usable.contains(model)
        {
            return Err(DefaultModelUnavailable {
                model: model.clone(),
            }
            .into());
        }
        Ok(chosen)
    }

    /// What the next conversation would use with `stored`, started from a
    /// conversation of `origin`.
    fn forecast(
        &self,
        models: &Models,
        stored: &StoredSetting,
        origin: &SessionOrigin,
    ) -> Result<SettingForecast, SettingError> {
        let (effective, source) = match models.choose(origin.profile.as_deref(), stored) {
            NewModel::Profile(model) => {
                return Ok(SettingForecast {
                    effective: Some(model),
                    source: ModelSource::Profile,
                    shadowed_by: stored.value.as_ref().map(|_| ModelSource::Profile),
                });
            }
            NewModel::Project { model, .. } => (Some(model), ModelSource::Project),
            NewModel::Ordinary => {
                let remembered = self.sessions.preferences().map_err(storage)?.model;
                models.ordinary(remembered, origin)
            }
        };
        Ok(SettingForecast {
            effective,
            source,
            shadowed_by: None,
        })
    }
}

impl Models {
    fn new(config: Arc<Config>, catalog: &crate::model_catalog::Catalog) -> Self {
        let usable = config
            .models()
            .filter(|key| {
                config.model(key).is_some_and(|(model, _)| {
                    catalog.snapshot.check_compatible(&config, model).is_ok()
                })
            })
            .map(str::to_owned)
            .collect();
        Self { config, usable }
    }

    fn choose(&self, profile: Option<&str>, stored: &StoredSetting) -> NewModel {
        if let Some(model) = profile
            .and_then(|name| self.config.agent_profile(name))
            .and_then(|profile| profile.model())
        {
            return NewModel::Profile(crate::situation::model_key(model));
        }
        match &stored.value {
            Some(model) => NewModel::Project {
                model: model.clone(),
                revision: stored.revision,
            },
            None => NewModel::Ordinary,
        }
    }

    /// The choice made without the project setting, as the creation of a
    /// conversation makes it.
    fn ordinary(
        &self,
        remembered: Option<String>,
        origin: &SessionOrigin,
    ) -> (Option<String>, ModelSource) {
        // A model that came from the project setting is not carried over.
        let carried = origin
            .model
            .key
            .clone()
            .filter(|_| remembered.is_none() && origin.model.source != ModelSource::Project)
            .map(|key| (key, origin.model.source));
        let remembered = remembered
            .filter(|key| self.config.model(key).is_some())
            .map(|key| (key, ModelSource::Default));
        let default = || {
            self.config
                .default_model()
                .map(|model| (crate::situation::model_key(model), ModelSource::Default))
        };
        let current = || {
            origin
                .model
                .key
                .clone()
                .map(|key| (key, ModelSource::Inherited))
        };
        remembered
            .or(carried)
            .or_else(default)
            .or_else(current)
            .map_or((None, ModelSource::Default), |(key, source)| {
                (Some(key), source)
            })
    }
}

impl HostSettings for ProjectSettings {
    fn state(&self, key: SettingKey, origin: &SessionOrigin) -> Result<SettingState, SettingError> {
        let models = self.models();
        let stored = self.sessions.setting(key).map_err(storage)?;
        Ok(SettingState {
            key,
            forecast: self.forecast(&models, &stored, origin)?,
            available: stored
                .value
                .as_ref()
                .is_none_or(|model| models.usable.contains(model)),
            stored: stored.value,
            revision: stored.revision,
            last_change: self
                .sessions
                .setting_changes(key, None, 1)
                .map_err(storage)?
                .pop(),
        })
    }

    fn preview(
        &self,
        key: SettingKey,
        request: &SettingRequest,
        origin: &SessionOrigin,
    ) -> Result<SettingPreview, SettingError> {
        let models = self.models();
        let stored = self.sessions.setting(key).map_err(storage)?;
        let (after, reverts) = match request {
            SettingRequest::Set { value } => {
                // Another connection is refused like a missing model: the
                // refusal does not tell what the configuration holds.
                if !origin.connection_models.contains(value) || !models.usable.contains(value) {
                    return Err(SettingError::NotFound);
                }
                (Some(value.clone()), None)
            }
            SettingRequest::Reset {} => (None, None),
            SettingRequest::Revert { change_id } => {
                let latest = self
                    .sessions
                    .setting_changes(key, None, 1)
                    .map_err(storage)?
                    .pop()
                    .filter(|change| {
                        change.change_id == *change_id && change.revision == stored.revision
                    })
                    .ok_or(SettingError::NotRevertible)?;
                if let Some(model) = latest
                    .before
                    .as_ref()
                    .filter(|model| !models.usable.contains(*model))
                {
                    return Err(SettingError::ValueUnavailable(model.clone()));
                }
                (latest.before, Some(change_id.clone()))
            }
        };
        let next = StoredSetting {
            value: after.clone(),
            revision: stored.revision,
        };
        Ok(SettingPreview {
            key,
            forecast: self.forecast(&models, &next, origin)?,
            before: stored.value,
            after,
            revision: stored.revision,
            reverts,
        })
    }

    fn receipt(&self, key: SettingKey, id: &str) -> Result<Option<SettingChanged>, SettingError> {
        self.sessions.setting_change(key, id).map_err(storage)
    }

    fn changes(
        &self,
        key: SettingKey,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<SettingChanged>, SettingError> {
        self.sessions
            .setting_changes(key, before, limit)
            .map_err(storage)
    }

    fn apply(
        &self,
        preview: &SettingPreview,
        id: &str,
        proposed_by_model: bool,
        origin: &SessionOrigin,
    ) -> Result<SettingChanged, SettingError> {
        self.sessions
            .change_setting(preview, id, proposed_by_model, origin.client)
            .map_err(storage)
    }
}

/// A conflict keeps its meaning; any other failure is the environment's.
fn storage(error: CatalogError) -> SettingError {
    match &error {
        CatalogError::Tape(TapeError::Storage(EnvironmentError::SettingConflict { .. })) => {
            SettingError::Changed
        }
        CatalogError::Tape(TapeError::Storage(EnvironmentError::OperationConflict { .. })) => {
            SettingError::Conflict
        }
        _ => SettingError::Storage(error.to_string()),
    }
}

/// The saved default model of the project behind a directory.
pub struct SavedDefaultModel {
    pub root: WorkspaceRoot,
    pub model: Option<String>,
    /// The saved changes, latest first.
    pub changes: Vec<SettingChanged>,
}

/// Reads the default model of the project behind `directory` without loading
/// its configuration. A project the environment does not know has none.
pub fn saved_default_model(
    environment: &EnvironmentRoot,
    directory: &Path,
    changes: usize,
) -> Result<SavedDefaultModel, Box<dyn Error>> {
    let root = project_data::workspace(directory, false)?;
    let sessions = project_data::saved_catalog(environment, &root)?;
    Ok(match sessions {
        Some(sessions) => SavedDefaultModel {
            model: sessions.setting(DEFAULT_MODEL)?.value,
            changes: sessions.setting_changes(DEFAULT_MODEL, None, changes)?,
            root,
        },
        None => SavedDefaultModel {
            root,
            model: None,
            changes: Vec::new(),
        },
    })
}

/// Removes the default model of the project behind `directory`, by the
/// operator's own command, without a model or a provider. `None` when the
/// project has none.
pub fn reset_default_model(
    environment: &EnvironmentRoot,
    directory: &Path,
    client: ClientKind,
) -> Result<Option<SettingChanged>, Box<dyn Error>> {
    let root = project_data::workspace(directory, false)?;
    let Some(sessions) = project_data::saved_catalog(environment, &root)? else {
        return Ok(None);
    };
    let stored = sessions.setting(DEFAULT_MODEL)?;
    if stored.value.is_none() {
        return Ok(None);
    }
    let preview = SettingPreview {
        key: DEFAULT_MODEL,
        before: stored.value,
        after: None,
        revision: stored.revision,
        // Without the configuration the next model is not known; the forecast
        // is not saved.
        forecast: SettingForecast {
            effective: None,
            source: ModelSource::Unknown,
            shadowed_by: None,
        },
        reverts: None,
    };
    Ok(Some(sessions.change_setting(
        &preview,
        &new_change_id(),
        false,
        client,
    )?))
}
