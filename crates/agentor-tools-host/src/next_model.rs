//! The one-time model choice of a session instance: one proposal at a time,
//! made by the model and decided only by the operator.
//!
//! [`Proposals`] is the state machine. It holds no clock and no session: every
//! operation takes the moment it happens at, so its transitions are tested
//! without waiting. [`NextModel`] is the instance a session's dispatcher and
//! its client handle share; it supplies the monotonic clock. The state lives
//! in memory only and ends with the instance.
//!
//! A proposal never holds the queue or the session while the operator
//! decides: proposing returns at once, and deciding needs no turn.

use std::{
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};

use agentor_protocol::{
    AccessMode, ClientKind, ModelProposal, NextModelOption, ProposalDecision, ProposalError,
    ProposalId, ProposalStatus, SessionProjection, StaleReason,
};
use tokio::sync::watch;

/// How long a proposal may wait for the operator and, once accepted, for the
/// message it applies to. One term covers both; nobody extends it.
pub const LIFETIME: Duration = Duration::from_secs(5 * 60);

/// What a proposal was made under. A change of any of these makes it stale.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conditions {
    client: ClientKind,
    profile: Option<String>,
    /// The key of the model that answers, or `None` when it is not known.
    model: Option<String>,
    access_mode: AccessMode,
    workspace_trusted: bool,
}

impl Conditions {
    pub fn of(projection: &SessionProjection) -> Self {
        Self {
            client: projection.client,
            profile: projection.profile.clone(),
            model: projection.model.key.clone(),
            access_mode: projection.access_mode,
            workspace_trusted: projection.workspace_trusted,
        }
    }
}

/// What the choice bound to a message says when its processing starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Start {
    /// No choice applies: the message runs on the conversation's model.
    Current,
    /// The choice is used now, once, for this message.
    Once(String),
    /// The choice no longer holds. The message must not silently go to
    /// another model than the operator consented to.
    Refused(StaleReason),
}

/// What `propose` answers when it does not refuse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Proposed {
    /// The proposed model already answers; nothing waits for the operator.
    NoChange,
    Receipt(ModelProposal),
}

#[derive(Clone, Debug)]
struct Record {
    id: ProposalId,
    /// The tool call that made the proposal: its repetition is the same proposal.
    call: String,
    conditions: Conditions,
    from: String,
    to: String,
    deadline: Instant,
    status: ProposalStatus,
    reason: Option<StaleReason>,
    /// The command that will use the accepted choice.
    command: Option<u64>,
}

impl Record {
    fn stale(&mut self, reason: StaleReason) {
        self.status = ProposalStatus::Stale;
        self.reason = Some(reason);
    }

    fn view(&self, now: Instant) -> ModelProposal {
        ModelProposal {
            proposal_id: self.id.clone(),
            status: self.status,
            from: self.from.clone(),
            to: self.to.clone(),
            reason: self.reason,
            expires_in_seconds: self
                .status
                .is_open()
                .then(|| self.deadline.saturating_duration_since(now).as_secs()),
        }
    }
}

/// The proposals of one session instance. The latest one stays readable after
/// it closes, until the next takes its place.
#[derive(Debug, Default)]
pub struct Proposals {
    latest: Option<Record>,
    issued: u64,
}

impl Proposals {
    /// Closes a proposal whose term has passed.
    fn refresh(&mut self, now: Instant) {
        if let Some(record) = &mut self.latest
            && now >= record.deadline
        {
            match record.status {
                ProposalStatus::Pending => record.status = ProposalStatus::Expired,
                ProposalStatus::Accepted => record.stale(StaleReason::Expired),
                _ => {}
            }
        }
    }

    fn find(&mut self, id: &ProposalId, now: Instant) -> Result<&mut Record, ProposalError> {
        self.refresh(now);
        self.latest
            .as_mut()
            .filter(|record| record.id == *id)
            .ok_or(ProposalError::NotFound)
    }

    /// Proposes `to` for one message. `allowed` are the keys of the current
    /// connection; any other key is `NotFound`, hidden or absent alike.
    pub fn propose(
        &mut self,
        call: &str,
        conditions: Conditions,
        allowed: &[String],
        to: &str,
        now: Instant,
    ) -> Result<Proposed, ProposalError> {
        self.refresh(now);
        let from = conditions.model.clone().ok_or(ProposalError::Unavailable)?;
        if !allowed.iter().any(|key| key == to) {
            return Err(ProposalError::NotFound);
        }
        // A repetition is recognised only while the proposal is open:
        // providers reuse call identifiers from one response to the next.
        if let Some(record) = &self.latest
            && record.call == call
            && record.status.is_open()
        {
            return if record.to == to && record.conditions == conditions {
                Ok(Proposed::Receipt(record.view(now)))
            } else {
                Err(ProposalError::Conflict)
            };
        }
        if from == to {
            return Ok(Proposed::NoChange);
        }
        if self
            .latest
            .as_ref()
            .is_some_and(|record| record.status.is_open())
        {
            return Err(ProposalError::Busy);
        }
        self.issued += 1;
        let record = Record {
            id: ProposalId(format!("proposal-{}", self.issued)),
            call: call.to_owned(),
            conditions,
            from,
            to: to.to_owned(),
            deadline: now + LIFETIME,
            status: ProposalStatus::Pending,
            reason: None,
            command: None,
        };
        let view = record.view(now);
        self.latest = Some(record);
        Ok(Proposed::Receipt(view))
    }

    /// The current state of the session's own proposal `id`.
    pub fn status(
        &mut self,
        id: &ProposalId,
        now: Instant,
    ) -> Result<ModelProposal, ProposalError> {
        Ok(self.find(id, now)?.view(now))
    }

    /// The latest proposal, open or closed, for the client that shows it.
    pub fn latest(&mut self, now: Instant) -> Option<ModelProposal> {
        self.refresh(now);
        self.latest.as_ref().map(|record| record.view(now))
    }

    /// The model accepted for the next message, if any.
    pub fn accepted(&mut self, now: Instant) -> Option<String> {
        self.refresh(now);
        self.latest
            .as_ref()
            .filter(|record| record.status == ProposalStatus::Accepted)
            .map(|record| record.to.clone())
    }

    /// The operator's decision. `current` are the conditions at this moment
    /// when the caller can read them: if they differ from the proposal's, it
    /// goes stale instead. A decision on a closed proposal changes nothing and
    /// returns its state.
    pub fn resolve(
        &mut self,
        id: &ProposalId,
        decision: ProposalDecision,
        current: Option<&Conditions>,
        now: Instant,
    ) -> Result<ModelProposal, ProposalError> {
        let record = self.find(id, now)?;
        if record.status == ProposalStatus::Pending {
            if current.is_some_and(|current| *current != record.conditions) {
                record.stale(StaleReason::ConditionsChanged);
            } else {
                record.status = match decision {
                    ProposalDecision::Accept => ProposalStatus::Accepted,
                    ProposalDecision::Reject => ProposalStatus::Rejected,
                };
            }
        }
        Ok(record.view(now))
    }

    /// The operator withdraws an accepted choice before a message used it.
    pub fn cancel(
        &mut self,
        id: &ProposalId,
        now: Instant,
    ) -> Result<ModelProposal, ProposalError> {
        let record = self.find(id, now)?;
        if record.status == ProposalStatus::Accepted {
            record.status = ProposalStatus::Cancelled;
        }
        Ok(record.view(now))
    }

    /// The conditions of a request about to be sent: an open proposal made
    /// under other conditions goes stale.
    pub fn observe(&mut self, conditions: &Conditions, now: Instant) {
        self.refresh(now);
        if let Some(record) = &mut self.latest
            && record.status.is_open()
            && record.conditions != *conditions
        {
            record.stale(StaleReason::ConditionsChanged);
        }
    }

    /// The operator sent a message before deciding: the proposal no longer
    /// describes what they are answering to. An accepted choice stays.
    pub fn message_accepted(&mut self, now: Instant) {
        self.refresh(now);
        if let Some(record) = &mut self.latest
            && record.status == ProposalStatus::Pending
        {
            record.stale(StaleReason::NewMessage);
        }
    }

    /// Binds an accepted choice to the message admitted as `command`. The
    /// caller serializes admission, so one command holds it at a time.
    pub fn bind(&mut self, command: u64, now: Instant) {
        self.refresh(now);
        if let Some(record) = &mut self.latest
            && record.status == ProposalStatus::Accepted
        {
            record.command = Some(command);
        }
    }

    /// The bound message ended before its processing started: the consent
    /// was for that message and goes with it.
    pub fn release(&mut self, command: u64) {
        if let Some(record) = &mut self.latest
            && record.command == Some(command)
            && record.status == ProposalStatus::Accepted
        {
            record.status = ProposalStatus::Cancelled;
        }
    }

    /// Processing of `command` starts under `conditions`: uses the choice
    /// bound to it exactly once.
    pub fn start(&mut self, command: u64, conditions: &Conditions, now: Instant) -> Start {
        self.observe(conditions, now);
        let Some(record) = self
            .latest
            .as_mut()
            .filter(|record| record.command == Some(command))
        else {
            return Start::Current;
        };
        match (record.status, record.reason) {
            (ProposalStatus::Accepted, _) => {
                record.status = ProposalStatus::Applied;
                Start::Once(record.to.clone())
            }
            // The operator has since chosen a model by hand: that choice wins.
            (ProposalStatus::Stale, Some(StaleReason::ModelChanged)) => Start::Current,
            (ProposalStatus::Stale, Some(reason)) => Start::Refused(reason),
            _ => Start::Current,
        }
    }

    /// The model of the choice `command` just started could not be prepared.
    pub fn fail(&mut self, command: u64) {
        if let Some(record) = &mut self.latest
            && record.command == Some(command)
            && record.status == ProposalStatus::Applied
        {
            record.status = ProposalStatus::Failed;
        }
    }

    /// The operator changed by hand what the proposal was made under: what
    /// was open is stale for `reason`.
    pub fn invalidate(&mut self, reason: StaleReason, now: Instant) {
        self.refresh(now);
        if let Some(record) = &mut self.latest
            && record.status.is_open()
        {
            record.stale(reason);
        }
    }

    /// Continues after `previous`, the proposals of the instance this one
    /// replaces when the operator selects a model by hand: the manual choice
    /// wins, so what was open is stale, and identifiers are not reused.
    pub fn supersede(&mut self, previous: &Self) {
        self.issued = previous.issued;
        self.latest = previous.latest.clone();
        if let Some(record) = &mut self.latest
            && record.status.is_open()
        {
            record.stale(StaleReason::ModelChanged);
        }
    }
}

/// The models of the current connection the session may propose.
pub fn options(allowed: &[String], current: Option<&str>) -> Vec<NextModelOption> {
    allowed
        .iter()
        .map(|key| NextModelOption {
            key: key.clone(),
            label: key
                .split_once('/')
                .map_or(key.as_str(), |(_, alias)| alias)
                .to_owned(),
            current: current == Some(key.as_str()),
        })
        .collect()
}

/// The proposals of a live session instance, shared by the dispatcher that
/// serves the model's calls and the handle through which the client decides.
#[derive(Debug, Default)]
pub struct NextModel {
    proposals: Mutex<Proposals>,
    changed: watch::Sender<Option<ProposalChange>>,
}

/// Which proposal is the latest and what became of it. A notification only:
/// the state itself is read with [`NextModel::latest`].
pub type ProposalChange = (ProposalId, ProposalStatus);

impl NextModel {
    /// A poisoned lock means a panic inside a transition; the state is plain
    /// data and every transition leaves it consistent, so it stays usable.
    fn lock(&self) -> MutexGuard<'_, Proposals> {
        self.proposals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Runs one transition and tells the subscribers when it changed the
    /// proposal. Reading closes an expired one, so it is a transition too.
    fn update<T>(&self, transition: impl FnOnce(&mut Proposals, Instant) -> T) -> T {
        let mut proposals = self.lock();
        let result = transition(&mut proposals, Instant::now());
        let change = proposals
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

    /// Notifies about every change of the latest proposal. Expiry has no
    /// event of its own: it is noticed by the next reading.
    pub fn subscribe(&self) -> watch::Receiver<Option<ProposalChange>> {
        self.changed.subscribe()
    }

    pub fn propose(
        &self,
        call: &str,
        conditions: Conditions,
        allowed: &[String],
        to: &str,
    ) -> Result<Proposed, ProposalError> {
        self.update(|proposals, now| proposals.propose(call, conditions, allowed, to, now))
    }

    pub fn status(&self, id: &ProposalId) -> Result<ModelProposal, ProposalError> {
        self.update(|proposals, now| proposals.status(id, now))
    }

    pub fn latest(&self) -> Option<ModelProposal> {
        self.update(|proposals, now| proposals.latest(now))
    }

    pub fn accepted(&self) -> Option<String> {
        self.update(|proposals, now| proposals.accepted(now))
    }

    pub fn resolve(
        &self,
        id: &ProposalId,
        decision: ProposalDecision,
        current: Option<&Conditions>,
    ) -> Result<ModelProposal, ProposalError> {
        self.update(|proposals, now| proposals.resolve(id, decision, current, now))
    }

    pub fn cancel(&self, id: &ProposalId) -> Result<ModelProposal, ProposalError> {
        self.update(|proposals, now| proposals.cancel(id, now))
    }

    pub fn observe(&self, conditions: &Conditions) {
        self.update(|proposals, now| proposals.observe(conditions, now));
    }

    pub fn message_accepted(&self) {
        self.update(|proposals, now| proposals.message_accepted(now));
    }

    pub fn bind(&self, command: u64) {
        self.update(|proposals, now| proposals.bind(command, now));
    }

    pub fn release(&self, command: u64) {
        self.update(|proposals, _| proposals.release(command));
    }

    pub fn start(&self, command: u64, conditions: &Conditions) -> Start {
        self.update(|proposals, now| proposals.start(command, conditions, now))
    }

    pub fn fail(&self, command: u64) {
        self.update(|proposals, _| proposals.fail(command));
    }

    pub fn invalidate(&self, reason: StaleReason) {
        self.update(|proposals, now| proposals.invalidate(reason, now));
    }

    pub fn supersede(&self, previous: &Self) {
        // Two instances are never locked in the opposite order: only the
        // replacement reads its predecessor.
        let previous = previous.lock();
        self.update(|proposals, _| proposals.supersede(&previous));
    }
}

#[cfg(test)]
mod tests;
