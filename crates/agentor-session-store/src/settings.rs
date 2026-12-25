//! The settings of the project a catalog belongs to. The catalog derives the
//! project from its working root, so a caller cannot name another one.

use agentor_protocol::{ClientKind, SettingChanged, SettingKey, SettingPreview};
use agentor_storage::{
    EnvironmentError, ProjectId, SettingChange, SettingInitiator, SettingWrite, StoredSetting,
};

use crate::{
    CatalogError, SessionCatalog,
    tape::{now_ms, random_id},
};

/// A new identity of a setting change. Saving the same change under it again
/// returns the first receipt.
pub fn new_change_id() -> String {
    random_id()
}

impl SessionCatalog {
    pub fn setting(&self, key: SettingKey) -> Result<StoredSetting, CatalogError> {
        let project = self.project()?;
        Ok(self.lock()?.project_setting(&project, key.as_str())?)
    }

    /// The receipt of the change `id` of this setting, if it was saved.
    pub fn setting_change(
        &self,
        key: SettingKey,
        id: &str,
    ) -> Result<Option<SettingChanged>, CatalogError> {
        let project = self.project()?;
        Ok(self
            .lock()?
            .project_setting_change(&project, key.as_str(), id)?
            .map(receipt))
    }

    /// The changes of a setting, latest first: at most `limit` older than the
    /// revision `before`.
    pub fn setting_changes(
        &self,
        key: SettingKey,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<SettingChanged>, CatalogError> {
        let project = self.project()?;
        Ok(self
            .lock()?
            .project_setting_changes(&project, key.as_str(), before, limit)?
            .into_iter()
            .map(receipt)
            .collect())
    }

    /// Saves the change the operator confirmed in `client`, against the
    /// revision it was computed for. A setting changed since is kept and the
    /// write fails with [`EnvironmentError::SettingConflict`].
    pub fn change_setting(
        &self,
        preview: &SettingPreview,
        id: &str,
        proposed_by_model: bool,
        client: ClientKind,
    ) -> Result<SettingChanged, CatalogError> {
        let project = self.project()?;
        let change = self.lock()?.change_project_setting(
            &project,
            preview.key.as_str(),
            SettingWrite {
                operation: id,
                value: preview.after.as_deref(),
                expected_revision: preview.revision,
                initiator: if proposed_by_model {
                    SettingInitiator::Model
                } else {
                    SettingInitiator::Operator
                },
                confirmed_by: client.as_str(),
                activation: preview.key.descriptor().activation,
                at_ms: now_ms(),
                reverts: preview.reverts.as_deref(),
            },
        )?;
        Ok(receipt(change))
    }

    fn project(&self) -> Result<ProjectId, CatalogError> {
        let workspace = &self.scope().workspace;
        let binding = self.lock()?.workspace(workspace)?.ok_or_else(|| {
            EnvironmentError::UnknownWorkspace {
                workspace: workspace.clone(),
            }
        })?;
        Ok(binding.project)
    }
}

fn receipt(change: SettingChange) -> SettingChanged {
    SettingChanged {
        change_id: change.operation,
        before: change.before,
        after: change.after,
        revision: change.revision,
        at_ms: change.at_ms,
        proposed_by_model: change.initiator == SettingInitiator::Model,
        reverts: change.reverts,
    }
}
