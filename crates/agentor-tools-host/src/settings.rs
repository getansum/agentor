//! Changes of a permanent project setting: one proposal at a time made by the
//! session's model and decided only by the operator, and the operator's own
//! changes through the same handler.
//!
//! [`Settings`] is shared by the dispatcher that serves the model's calls and
//! the handle through which the client decides. The host reads, computes and
//! writes the setting; this module owns the order of a decision: what the
//! operator saw is computed again before it is saved, and any difference
//! needs a new proposal. Unlike a one-time choice, a new message does not
//! close a proposal: it does not depend on what the message says.
//!
//! The proposal lives in memory and ends with the session instance. A saved
//! change does not.

use std::{
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::Instant,
};

use agentor_protocol::{
    ModelSource, ProposalDecision, ProposalId, ProposalStatus, SessionOrigin, SettingChanged,
    SettingError, SettingKey, SettingPreview, SettingProposal, SettingRequest, SettingState,
    StaleReason,
};
use tokio::sync::watch;

use crate::{
    host::HostSettings,
    next_model::{Conditions, LIFETIME, ProposalChange},
};

/// What `propose` answers when it does not refuse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Proposed {
    /// The setting already says this; nothing waits for the operator.
    NoChange,
    Receipt(Box<SettingProposal>),
}

#[derive(Clone, Debug)]
struct Record {
    id: ProposalId,
    call: String,
    conditions: Conditions,
    request: SettingRequest,
    preview: SettingPreview,
    /// The identity the change is saved under. A repeated decision after a
    /// lost answer finds the receipt instead of writing twice.
    change: String,
    deadline: Instant,
    status: ProposalStatus,
    reason: Option<StaleReason>,
}

impl Record {
    fn stale(&mut self, reason: StaleReason) {
        self.status = ProposalStatus::Stale;
        self.reason = Some(reason);
    }

    fn view(&self, now: Instant) -> SettingProposal {
        SettingProposal {
            proposal_id: self.id.clone(),
            status: self.status,
            preview: self.preview.clone(),
            reason: self.reason,
            expires_in_seconds: self
                .status
                .is_open()
                .then(|| self.deadline.saturating_duration_since(now).as_secs()),
        }
    }
}

#[derive(Default)]
struct State {
    /// The conversation's own origin; a one-time model does not replace it.
    origin: SessionOrigin,
    latest: Option<Record>,
    issued: u64,
}

impl State {
    fn refresh(&mut self, now: Instant) {
        if let Some(record) = self.open()
            && now >= record.deadline
        {
            record.status = ProposalStatus::Expired;
        }
    }

    fn open(&mut self) -> Option<&mut Record> {
        self.latest
            .as_mut()
            .filter(|record| record.status.is_open())
    }

    fn invalidate(&mut self, reason: StaleReason) {
        if let Some(record) = self.open() {
            record.stale(reason);
        }
    }
}

/// The settings a live session instance may read and change.
#[derive(Default)]
pub struct Settings {
    host: OnceLock<Arc<dyn HostSettings>>,
    state: Mutex<State>,
    changed: watch::Sender<Option<ProposalChange>>,
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Settings")
            .field("attached", &self.is_attached())
            .finish_non_exhaustive()
    }
}

impl Settings {
    /// Gives the session access to the settings of its project, once.
    pub fn attach(&self, host: Arc<dyn HostSettings>) {
        // A session belongs to one project; a second host would be the same.
        let _ = self.host.set(host);
    }

    pub fn is_attached(&self) -> bool {
        self.host.get().is_some()
    }

    fn host(&self) -> Result<&dyn HostSettings, SettingError> {
        self.host
            .get()
            .map(AsRef::as_ref)
            .ok_or(SettingError::Unavailable)
    }

    /// Every transition leaves plain consistent data, so a poisoned lock
    /// stays usable.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn update<T>(&self, now: Instant, transition: impl FnOnce(&mut State) -> T) -> T {
        let mut state = self.lock();
        state.refresh(now);
        let result = transition(&mut state);
        let change = state
            .latest
            .as_ref()
            .map(|record| (record.id.clone(), record.status));
        self.changed.send_if_modified(|last| {
            let changed = *last != change;
            *last = change;
            changed
        });
        result
    }

    /// Notifies about every change of the latest proposal. Expiry is noticed
    /// by the next reading.
    pub fn subscribe(&self) -> watch::Receiver<Option<ProposalChange>> {
        self.changed.subscribe()
    }

    /// The conversation runs under `origin` from now on. A one-time model
    /// leaves the conversation's own conditions as they are.
    pub fn set_origin(&self, origin: &SessionOrigin) {
        if origin.model.source != ModelSource::Once {
            self.lock().origin = origin.clone();
        }
    }

    pub fn read(&self, key: SettingKey) -> Result<SettingState, SettingError> {
        let origin = self.lock().origin.clone();
        self.host()?.state(key, &origin)
    }

    /// The changes of a setting, latest first, older than `before`.
    pub fn changes(
        &self,
        key: SettingKey,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<SettingChanged>, SettingError> {
        self.host()?.changes(key, before, limit)
    }

    pub fn latest(&self) -> Option<SettingProposal> {
        let now = Instant::now();
        self.update(now, |state| {
            state.latest.as_ref().map(|record| record.view(now))
        })
    }

    /// Proposes `request` to the operator. `call` is the tool call: while the
    /// proposal is open its repetition is the same proposal.
    pub fn propose(
        &self,
        call: &str,
        conditions: Conditions,
        key: SettingKey,
        request: SettingRequest,
    ) -> Result<Proposed, SettingError> {
        self.propose_at(call, conditions, key, request, Instant::now())
    }

    fn propose_at(
        &self,
        call: &str,
        conditions: Conditions,
        key: SettingKey,
        request: SettingRequest,
        now: Instant,
    ) -> Result<Proposed, SettingError> {
        let host = self.host()?;
        self.update(now, |state| {
            if let Some(record) = state.open() {
                return if record.call != call {
                    Err(SettingError::Busy)
                } else if record.request == request
                    && record.preview.key == key
                    && record.conditions == conditions
                {
                    Ok(Proposed::Receipt(record.view(now).into()))
                } else {
                    Err(SettingError::Conflict)
                };
            }
            let preview = host.preview(key, &request, &state.origin)?;
            if !preview.changes() {
                return Ok(Proposed::NoChange);
            }
            state.issued += 1;
            let record = Record {
                id: ProposalId(format!("setting-{}", state.issued)),
                call: call.to_owned(),
                conditions,
                request,
                preview,
                change: agentor_session_store::new_change_id(),
                deadline: now + LIFETIME,
                status: ProposalStatus::Pending,
                reason: None,
            };
            let view = record.view(now);
            state.latest = Some(record);
            Ok(Proposed::Receipt(view.into()))
        })
    }

    /// The operator's decision. Accepting saves the change at once. `current`
    /// are the session's conditions when the caller can read them; if they,
    /// the setting or the effect differ from what the proposal showed, it goes
    /// stale instead. When the environment fails the proposal stays pending
    /// and the same decision may be repeated. A decision on a closed proposal
    /// changes nothing and returns its state.
    pub fn resolve(
        &self,
        id: &ProposalId,
        decision: ProposalDecision,
        current: Option<&Conditions>,
    ) -> Result<SettingProposal, SettingError> {
        self.resolve_at(id, decision, current, Instant::now())
    }

    fn resolve_at(
        &self,
        id: &ProposalId,
        decision: ProposalDecision,
        current: Option<&Conditions>,
        now: Instant,
    ) -> Result<SettingProposal, SettingError> {
        let host = self.host()?;
        self.update(now, |state| {
            let State { origin, latest, .. } = state;
            let record = latest
                .as_mut()
                .filter(|record| record.id == *id)
                .ok_or(SettingError::NotFound)?;
            if record.status == ProposalStatus::Pending {
                match decision {
                    ProposalDecision::Reject => record.status = ProposalStatus::Rejected,
                    ProposalDecision::Accept => accept(record, current, host, origin)?,
                }
            }
            Ok(record.view(now))
        })
    }

    /// The operator's own change, confirmed by asking for it. `None` when the
    /// setting already says this. A proposal still open goes stale: the
    /// operator's change is the later decision.
    pub fn change(
        &self,
        key: SettingKey,
        request: &SettingRequest,
    ) -> Result<Option<SettingChanged>, SettingError> {
        let host = self.host()?;
        self.update(Instant::now(), |state| {
            let preview = host.preview(key, request, &state.origin)?;
            if !preview.changes() {
                return Ok(None);
            }
            let changed = host.apply(
                &preview,
                &agentor_session_store::new_change_id(),
                false,
                &state.origin,
            )?;
            state.invalidate(StaleReason::SettingChanged);
            Ok(Some(changed))
        })
    }

    /// The conditions of a request about to be sent: an open proposal made
    /// under other conditions goes stale.
    pub fn observe(&self, conditions: &Conditions) {
        self.update(Instant::now(), |state| {
            if state
                .open()
                .is_some_and(|record| record.conditions != *conditions)
            {
                state.invalidate(StaleReason::ConditionsChanged);
            }
        });
    }

    pub fn invalidate(&self, reason: StaleReason) {
        self.update(Instant::now(), |state| state.invalidate(reason));
    }

    /// Continues after `previous`, the instance this one replaces when the
    /// operator selects another model or profile: what was open is stale and
    /// identifiers are not reused.
    pub fn supersede(&self, previous: &Self) {
        // Only the replacement reads its predecessor, never the reverse.
        let previous = previous.lock();
        self.update(Instant::now(), |state| {
            state.issued = previous.issued;
            state.latest.clone_from(&previous.latest);
            state.invalidate(StaleReason::ModelChanged);
        });
    }
}

/// Saves the change of a pending `record`, or closes it when it no longer
/// describes what would happen. An error leaves it pending.
fn accept(
    record: &mut Record,
    current: Option<&Conditions>,
    host: &dyn HostSettings,
    origin: &SessionOrigin,
) -> Result<(), SettingError> {
    // The answer to an earlier decision was lost, but the change was saved.
    if host.receipt(record.preview.key, &record.change)?.is_some() {
        record.status = ProposalStatus::Applied;
        return Ok(());
    }
    if current.is_some_and(|current| *current != record.conditions) {
        record.stale(StaleReason::ConditionsChanged);
        return Ok(());
    }
    match host.preview(record.preview.key, &record.request, origin) {
        Ok(preview) if preview == record.preview => {}
        Ok(preview)
            if (&preview.before, preview.revision)
                == (&record.preview.before, record.preview.revision) =>
        {
            record.stale(StaleReason::ConditionsChanged);
            return Ok(());
        }
        Ok(_) | Err(SettingError::NotRevertible) => {
            record.stale(StaleReason::SettingChanged);
            return Ok(());
        }
        Err(SettingError::NotFound | SettingError::ValueUnavailable(_)) => {
            record.stale(StaleReason::ConditionsChanged);
            return Ok(());
        }
        Err(error) => return Err(error),
    }
    match host.apply(&record.preview, &record.change, true, origin) {
        Ok(_) => record.status = ProposalStatus::Applied,
        // Another client was faster between the two reads.
        Err(SettingError::Changed) => record.stale(StaleReason::SettingChanged),
        Err(error) => return Err(error),
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
