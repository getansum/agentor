//! The client's side of project settings: read one, change it by the
//! operator's own command, and decide on a change the session's model
//! proposed. None of these calls waits for a turn, and none changes the model
//! of a conversation that is already open.

use agentor_protocol::{
    ProposalDecision, ProposalId, SettingChanged, SettingError, SettingKey, SettingProposal,
    SettingRequest, SettingState,
};
use agentor_tools_host::next_model::{Conditions, ProposalChange};
use tokio::sync::watch;

use super::SessionHandle;

impl SessionHandle {
    /// The present value of a project setting and what the next new
    /// conversation would use, for the profile and the model of this one.
    pub fn setting(&self, key: SettingKey) -> Result<SettingState, SettingError> {
        self.inner.settings.read(key)
    }

    /// The saved changes of a setting, latest first: at most `limit` older
    /// than the revision `before`.
    pub fn setting_changes(
        &self,
        key: SettingKey,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<SettingChanged>, SettingError> {
        self.inner.settings.changes(key, before, limit)
    }

    /// Saves the operator's own change; asking for it by hand is its
    /// confirmation. `None` when the setting already says this. A proposal of
    /// the model that still waits goes stale.
    pub fn change_setting(
        &self,
        key: SettingKey,
        request: &SettingRequest,
    ) -> Result<Option<SettingChanged>, SettingError> {
        self.inner.settings.change(key, request)
    }

    /// The latest change the session's model proposed, open or closed.
    pub fn setting_proposal(&self) -> Option<SettingProposal> {
        self.inner.settings.latest()
    }

    /// Wakes the client when the latest proposal changes; expiry is noticed
    /// by reading [`Self::setting_proposal`].
    pub fn subscribe_setting_proposal(&self) -> watch::Receiver<Option<ProposalChange>> {
        self.inner.settings.subscribe()
    }

    /// The operator's decision on the change `id`. Accepting saves it at once,
    /// unless the session, the setting or the effect is no longer what the
    /// proposal showed. On [`SettingError::Storage`] the decision may be
    /// repeated: it never saves the change twice.
    pub fn resolve_setting(
        &self,
        id: &ProposalId,
        decision: ProposalDecision,
    ) -> Result<SettingProposal, SettingError> {
        // A running turn has already stated its conditions.
        let current = self.inner.state.try_lock().ok().and_then(|state| {
            state
                .as_ref()
                .map(|state| Conditions::of(&state.dispatcher.session_projection()))
        });
        self.inner.settings.resolve(id, decision, current.as_ref())
    }
}
