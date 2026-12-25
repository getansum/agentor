//! The client's side of a one-time model choice. The session's model proposes
//! through its tools; only the operator decides, and only through these
//! calls. They never wait for a turn and never hold the queue: a decision can
//! be given while the turn that proposed is still running.
//!
//! An accepted choice is bound to the next message at admission. When its
//! processing starts, the session trades its model configuration for the
//! chosen one and takes it back when the turn ends; a turn paused by a
//! question keeps the choice until it is answered. No setting is written.
//!
//! The proposal belongs to this session instance. It is not saved, not moved
//! to another window and ends when the instance closes.

use std::sync::Arc;

use agentor_core::Session;
use agentor_model::ModelProvider;
use agentor_protocol::{
    ModelProposal, ModelSource, ProposalDecision, ProposalError, ProposalId, SessionCommand,
    SessionOrigin, StaleReason,
};
use agentor_tools_host::{
    next_model::{Conditions, ProposalChange, Start},
    tools::Editing,
};
use tokio::sync::watch;

use super::{
    CommandId, LiveSession, PermissionMode, PermissionPolicy, RuntimeError, SessionHandle,
    TurnCommand, usage,
};

/// A model prepared for one message: the configuration to trade for and the
/// connection that serves it.
pub(crate) struct OnceModel {
    pub session: Session,
    pub provider: Arc<dyn ModelProvider>,
    pub editing: Editing,
    pub origin: SessionOrigin,
    /// Whether the model reads images; `None` when it is not known.
    pub vision: Option<bool>,
}

/// Prepares a model of the session's connection by its key, under the policy
/// of the moment, from local configuration only.
pub(crate) type PrepareOnce =
    Arc<dyn Fn(&str, PermissionPolicy) -> Result<OnceModel, String> + Send + Sync>;

/// What a session gave up for one message.
pub(super) struct Displaced {
    session: Session,
    provider: Arc<dyn ModelProvider>,
    editing: Editing,
    origin: SessionOrigin,
}

/// Whether `command` is a new message, the only input a choice applies to.
pub(super) fn is_message(command: &TurnCommand) -> bool {
    matches!(
        command,
        TurnCommand::Client(SessionCommand::Send(_) | SessionCommand::SendImages { .. })
            | TurnCommand::Recoverable(SessionCommand::Send(_) | SessionCommand::SendImages { .. })
    )
}

fn refused(reason: StaleReason) -> RuntimeError {
    RuntimeError::NextModel(reason.to_string())
}

impl LiveSession {
    /// The access or the trust of the idle session just changed: an open
    /// proposal made under other conditions goes stale now, not when the
    /// operator's next message would be refused.
    pub(super) fn observe_conditions(&self) {
        let conditions = self.dispatcher.conditions(None);
        self.dispatcher.next_model().observe(&conditions);
        self.dispatcher.settings().observe(&conditions);
    }

    /// Uses the choice bound to the message `id`, if there is one. On an
    /// error nothing was sent and the session keeps its own model.
    pub(super) fn begin_once(
        &mut self,
        id: CommandId,
        command: &TurnCommand,
        mode: Option<PermissionMode>,
    ) -> Result<(), RuntimeError> {
        if !is_message(command) {
            return Ok(());
        }
        let proposals = self.dispatcher.next_model().clone();
        let key = match proposals.start(id.0, &self.dispatcher.conditions(mode)) {
            Start::Current => return Ok(()),
            Start::Refused(reason) => return Err(refused(reason)),
            Start::Once(key) => key,
        };
        self.trade(&key, command).map_err(|reason| {
            proposals.fail(id.0);
            RuntimeError::NextModel(reason)
        })
    }

    fn trade(&mut self, key: &str, command: &TurnCommand) -> Result<(), String> {
        if self.pending.is_some() || self.displaced.is_some() {
            return Err("the previous turn has not ended".into());
        }
        let prepare = self
            .prepare_once
            .clone()
            .ok_or("this session cannot prepare another model")?;
        let OnceModel {
            mut session,
            provider,
            editing,
            mut origin,
            vision,
        } = prepare(key, self.dispatcher.policy())?;
        origin.client = self.dispatcher.origin().client;
        self.session
            .exchange_configuration(&mut session)
            .map_err(|error| error.to_string())?;
        self.displaced = Some(Displaced {
            session,
            provider: std::mem::replace(&mut self.provider, provider),
            editing: self.dispatcher.editing(),
            origin: self.dispatcher.origin().clone(),
        });
        self.dispatcher.set_model(editing, origin);
        let checked = self
            .serve_model()
            .and_then(|()| self.check_fits(command, vision));
        if checked.is_err() {
            self.settle_once();
        }
        checked
    }

    /// The model must take the conversation as it is: one message does not
    /// summarize or drop history that the conversation's own model reads.
    fn check_fits(&mut self, command: &TurnCommand, vision: Option<bool>) -> Result<(), String> {
        let (report, history_images) = self
            .session
            .preview_next_turn(true)
            .map_err(|error| error.to_string())?;
        if report.unsummarized_history_turns() > 0 {
            return Err("the conversation does not fit the chosen model".into());
        }
        let images = history_images
            || matches!(
                command,
                TurnCommand::Client(SessionCommand::SendImages { images, .. })
                    | TurnCommand::Recoverable(SessionCommand::SendImages { images, .. })
                    if !images.is_empty()
            );
        if images && vision == Some(false) {
            return Err("the chosen model cannot read images in this conversation".into());
        }
        Ok(())
    }

    /// The catalog and MCP sampling follow the model that answers.
    fn serve_model(&mut self) -> Result<(), String> {
        self.dispatcher.sampling = Some((self.provider.clone(), self.session.model().to_owned()));
        self.dispatcher
            .install_catalog(&mut self.session)
            .map_err(|error| error.to_string())
    }

    /// Returns the conversation's own model after the turn that used a
    /// one-time choice. A question keeps the choice: its answer continues the
    /// same turn. If the model cannot be returned safely, the session must be
    /// reopened before another request.
    pub(super) fn settle_once(&mut self) {
        if self.pending.is_some() || self.failed {
            return;
        }
        let Some(mut displaced) = self.displaced.take() else {
            return;
        };
        // The operator selected a model by hand during the turn: it stays.
        if self.dispatcher.origin().model.source != ModelSource::Once {
            return;
        }
        if self
            .session
            .exchange_configuration(&mut displaced.session)
            .is_err()
        {
            self.failed = true;
            return;
        }
        self.provider = displaced.provider;
        self.dispatcher
            .set_model(displaced.editing, displaced.origin);
        if self.serve_model().is_err() {
            self.failed = true;
        }
    }
}

impl SessionHandle {
    /// Lets this session run one message on another model of its connection.
    pub(crate) fn set_prepare_once(&self, prepare: PrepareOnce) -> Result<(), RuntimeError> {
        let supervisor = self.inner.view.supervisor.clone();
        let totals = self.runtime.coordination.usage();
        let metered: PrepareOnce = Arc::new(move |key, policy| {
            let mut model = prepare(key, policy)?;
            model.provider = Arc::new(usage::Metered {
                supervisor: supervisor.clone(),
                inner: model.provider,
                totals: totals.clone(),
            });
            Ok(model)
        });
        self.inner
            .state
            .try_lock()
            .map_err(|_| RuntimeError::Busy)?
            .as_mut()
            .ok_or(RuntimeError::Closed)?
            .prepare_once = Some(metered);
        Ok(())
    }

    /// The latest model proposal of this session, open or closed, with the
    /// models it names and the time left. `None` when nothing was proposed.
    /// A client that missed an event reads the state here.
    pub fn model_proposal(&self) -> Option<ModelProposal> {
        self.inner.next_model.latest()
    }

    /// Wakes the client when the latest proposal changes; the state itself is
    /// read with [`Self::model_proposal`]. Expiry is noticed by reading, so a
    /// client that shows the remaining time also reads on its own clock.
    pub fn subscribe_model_proposal(&self) -> watch::Receiver<Option<ProposalChange>> {
        self.inner.next_model.subscribe()
    }

    /// The operator changed by hand, in the client, a setting that will apply
    /// with their next message. That choice wins at once: an open proposal
    /// goes stale for `reason` instead of refusing the message later.
    pub fn invalidate_proposal(&self, reason: StaleReason) {
        self.inner.next_model.invalidate(reason);
    }

    /// The operator's decision on a pending proposal. When the session is
    /// idle its present conditions are compared with the proposal's, and a
    /// difference makes it stale instead; a running turn has already stated
    /// its conditions. A repeated decision changes nothing and returns the
    /// state. `Busy` when a message already waits in the queue: consent is for
    /// a message sent after it, and the proposal stays pending.
    pub fn resolve_proposal(
        &self,
        id: &ProposalId,
        decision: ProposalDecision,
    ) -> Result<ModelProposal, ProposalError> {
        if decision == ProposalDecision::Accept
            && (self.inner.queue.has_waiting() || !self.pending_input().snapshot().1.is_empty())
        {
            return Err(ProposalError::Busy);
        }
        let current = self.inner.state.try_lock().ok().and_then(|state| {
            state
                .as_ref()
                .map(|state| Conditions::of(&state.dispatcher.session_projection()))
        });
        self.inner
            .next_model
            .resolve(id, decision, current.as_ref())
    }

    /// Withdraws an accepted choice before a message used it.
    pub fn cancel_proposal(&self, id: &ProposalId) -> Result<ModelProposal, ProposalError> {
        self.inner.next_model.cancel(id)
    }
}
