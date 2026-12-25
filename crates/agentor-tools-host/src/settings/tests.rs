use std::time::Duration;

use agentor_protocol::{
    AccessMode, ClientKind, ControlMode, ModelSelection, SessionProjection, SessionRole,
    SessionScope, SettingForecast,
};

use super::*;

const KEY: SettingKey = SettingKey::ConversationDefaultModel;

/// One project setting in memory.
#[derive(Default)]
pub(crate) struct Host {
    state: Mutex<Saved>,
}

#[derive(Default)]
struct Saved {
    value: Option<String>,
    changes: Vec<SettingChanged>,
    /// The next write is saved, but its answer is lost.
    lose_answer: bool,
}

impl HostSettings for Host {
    fn state(&self, key: SettingKey, origin: &SessionOrigin) -> Result<SettingState, SettingError> {
        let preview = self.preview(key, &SettingRequest::Reset {}, origin)?;
        let saved = self.state.lock().unwrap();
        Ok(SettingState {
            key,
            stored: saved.value.clone(),
            revision: preview.revision,
            forecast: forecast(saved.value.as_deref(), origin),
            available: true,
            last_change: saved.changes.last().cloned(),
        })
    }

    fn preview(
        &self,
        key: SettingKey,
        request: &SettingRequest,
        origin: &SessionOrigin,
    ) -> Result<SettingPreview, SettingError> {
        let saved = self.state.lock().unwrap();
        let (after, reverts) = match request {
            SettingRequest::Set { value } if origin.connection_models.contains(value) => {
                (Some(value.clone()), None)
            }
            SettingRequest::Set { .. } => return Err(SettingError::NotFound),
            SettingRequest::Reset {} => (None, None),
            SettingRequest::Revert { change_id } => {
                let last = saved
                    .changes
                    .last()
                    .filter(|change| change.change_id == *change_id)
                    .ok_or(SettingError::NotRevertible)?;
                (last.before.clone(), Some(change_id.clone()))
            }
        };
        Ok(SettingPreview {
            key,
            before: saved.value.clone(),
            forecast: forecast(after.as_deref(), origin),
            after,
            revision: saved.changes.len() as u64,
            reverts,
        })
    }

    fn receipt(&self, _: SettingKey, id: &str) -> Result<Option<SettingChanged>, SettingError> {
        let saved = self.state.lock().unwrap();
        Ok(saved
            .changes
            .iter()
            .find(|change| change.change_id == id)
            .cloned())
    }

    fn changes(
        &self,
        _: SettingKey,
        _: Option<u64>,
        _: usize,
    ) -> Result<Vec<SettingChanged>, SettingError> {
        Ok(self.state.lock().unwrap().changes.clone())
    }

    fn apply(
        &self,
        preview: &SettingPreview,
        id: &str,
        proposed_by_model: bool,
        _: &SessionOrigin,
    ) -> Result<SettingChanged, SettingError> {
        let mut saved = self.state.lock().unwrap();
        let changed = SettingChanged {
            change_id: id.into(),
            before: saved.value.clone(),
            after: preview.after.clone(),
            revision: preview.revision + 1,
            at_ms: 1,
            proposed_by_model,
            reverts: preview.reverts.clone(),
        };
        saved.value.clone_from(&preview.after);
        saved.changes.push(changed.clone());
        if std::mem::take(&mut saved.lose_answer) {
            return Err(SettingError::Storage("answer lost".into()));
        }
        Ok(changed)
    }
}

fn forecast(stored: Option<&str>, origin: &SessionOrigin) -> SettingForecast {
    SettingForecast {
        effective: stored
            .map(str::to_owned)
            .or_else(|| origin.model.key.clone()),
        source: stored.map_or(ModelSource::Default, |_| ModelSource::Project),
        shadowed_by: None,
    }
}

fn origin() -> SessionOrigin {
    SessionOrigin {
        client: ClientKind::Cli,
        profile: None,
        model: ModelSelection {
            key: Some("local/X".into()),
            source: ModelSource::Default,
        },
        control: ControlMode::Settings,
        connection_models: vec!["local/X".into(), "local/Y".into()],
    }
}

fn conditions(access_mode: AccessMode) -> Conditions {
    let origin = origin();
    Conditions::of(&SessionProjection {
        version: SessionProjection::VERSION,
        client: origin.client,
        scope: SessionScope::Project,
        role: SessionRole::Primary,
        profile: origin.profile,
        model: origin.model,
        workspace_trusted: false,
        access_mode,
        next_model: None,
    })
}

fn settings() -> (Settings, Arc<Host>) {
    let (settings, host) = (Settings::default(), Arc::new(Host::default()));
    settings.attach(host.clone());
    settings.set_origin(&origin());
    (settings, host)
}

fn set(value: &str) -> SettingRequest {
    SettingRequest::Set {
        value: value.into(),
    }
}

fn propose(
    settings: &Settings,
    call: &str,
    request: SettingRequest,
) -> Result<Proposed, SettingError> {
    settings.propose(call, conditions(AccessMode::ReadOnly), KEY, request)
}

fn receipt(proposed: Result<Proposed, SettingError>) -> SettingProposal {
    match proposed {
        Ok(Proposed::Receipt(proposal)) => *proposal,
        other => panic!("expected a receipt: {other:?}"),
    }
}

#[test]
fn nothing_is_written_before_the_operator_accepts() {
    let (settings, _) = settings();
    let proposal = receipt(propose(&settings, "call", set("local/Y")));
    assert_eq!(proposal.status, ProposalStatus::Pending);
    assert_eq!(settings.read(KEY).unwrap().stored, None);
    // The same call is the same proposal; another one waits.
    assert_eq!(
        receipt(propose(&settings, "call", set("local/Y"))).proposal_id,
        proposal.proposal_id
    );
    assert_eq!(
        propose(&settings, "call", set("local/X")),
        Err(SettingError::Conflict)
    );
    assert_eq!(
        propose(&settings, "other", set("local/X")),
        Err(SettingError::Busy)
    );

    let applied = settings
        .resolve(&proposal.proposal_id, ProposalDecision::Accept, None)
        .unwrap();
    assert_eq!(applied.status, ProposalStatus::Applied);
    let state = settings.read(KEY).unwrap();
    assert_eq!(state.stored.as_deref(), Some("local/Y"));
    assert!(state.last_change.unwrap().proposed_by_model);

    // A repeated or a changed mind decides nothing more.
    for decision in [ProposalDecision::Accept, ProposalDecision::Reject] {
        let again = settings
            .resolve(&proposal.proposal_id, decision, None)
            .unwrap();
        assert_eq!(again.status, ProposalStatus::Applied);
    }
    assert_eq!(settings.read(KEY).unwrap().revision, 1);
    assert_eq!(
        propose(&settings, "same", set("local/Y")),
        Ok(Proposed::NoChange)
    );
}

#[test]
fn a_refusal_and_the_term_write_nothing() {
    let (settings, _) = settings();
    let rejected = receipt(propose(&settings, "one", set("local/Y")));
    settings
        .resolve(&rejected.proposal_id, ProposalDecision::Reject, None)
        .unwrap();
    let late = receipt(propose(&settings, "two", set("local/Y")));
    let expired = settings
        .resolve_at(
            &late.proposal_id,
            ProposalDecision::Accept,
            None,
            Instant::now() + LIFETIME + Duration::from_secs(1),
        )
        .unwrap();
    assert_eq!(expired.status, ProposalStatus::Expired);
    assert_eq!(settings.read(KEY).unwrap().revision, 0);
    assert_eq!(
        settings.resolve(&rejected.proposal_id, ProposalDecision::Accept, None),
        Err(SettingError::NotFound)
    );
}

#[test]
fn what_changed_after_the_proposal_needs_a_new_one() {
    // The setting, by another client.
    let (settings, host) = settings();
    let proposal = receipt(propose(&settings, "one", set("local/Y")));
    let foreign = host.preview(KEY, &set("local/X"), &origin()).unwrap();
    host.apply(&foreign, "foreign", false, &origin()).unwrap();
    let stale = settings
        .resolve(&proposal.proposal_id, ProposalDecision::Accept, None)
        .unwrap();
    assert_eq!(
        (stale.status, stale.reason),
        (ProposalStatus::Stale, Some(StaleReason::SettingChanged))
    );
    assert_eq!(
        settings.read(KEY).unwrap().stored.as_deref(),
        Some("local/X")
    );

    // The setting, by the operator in this client: closed at once.
    receipt(propose(&settings, "two", set("local/Y")));
    settings.change(KEY, &SettingRequest::Reset {}).unwrap();
    assert_eq!(
        settings.latest().unwrap().reason,
        Some(StaleReason::SettingChanged)
    );

    // The access.
    let proposal = receipt(propose(&settings, "three", set("local/Y")));
    let stale = settings
        .resolve(
            &proposal.proposal_id,
            ProposalDecision::Accept,
            Some(&conditions(AccessMode::ReadWrite)),
        )
        .unwrap();
    assert_eq!(stale.reason, Some(StaleReason::ConditionsChanged));

    // The catalog no longer holds the value.
    let proposal = receipt(propose(&settings, "four", set("local/Y")));
    settings.set_origin(&SessionOrigin {
        connection_models: vec!["local/X".into()],
        ..origin()
    });
    let stale = settings
        .resolve(&proposal.proposal_id, ProposalDecision::Accept, None)
        .unwrap();
    assert_eq!(stale.reason, Some(StaleReason::ConditionsChanged));
    assert_eq!(settings.read(KEY).unwrap().stored, None);
}

#[test]
fn a_lost_answer_does_not_write_twice() {
    let (settings, host) = settings();
    let proposal = receipt(propose(&settings, "one", set("local/Y")));
    host.state.lock().unwrap().lose_answer = true;
    let accept = || settings.resolve(&proposal.proposal_id, ProposalDecision::Accept, None);
    assert!(matches!(accept(), Err(SettingError::Storage(_))));
    assert_eq!(settings.latest().unwrap().status, ProposalStatus::Pending);
    assert_eq!(accept().unwrap().status, ProposalStatus::Applied);
    assert_eq!(settings.read(KEY).unwrap().revision, 1);
}

#[test]
fn a_one_time_model_does_not_change_what_the_setting_is_computed_for() {
    let (settings, _) = settings();
    settings.set_origin(&SessionOrigin {
        model: ModelSelection {
            key: Some("local/Y".into()),
            source: ModelSource::Once,
        },
        ..origin()
    });
    assert_eq!(
        settings.read(KEY).unwrap().forecast.effective.as_deref(),
        Some("local/X")
    );
}

#[test]
fn a_replaced_instance_continues_the_identifiers_and_closes_the_proposal() {
    let (previous, _) = settings();
    receipt(propose(&previous, "one", set("local/Y")));
    let (next, _) = settings();
    next.supersede(&previous);
    assert_eq!(
        next.latest().unwrap().reason,
        Some(StaleReason::ModelChanged)
    );
    assert_eq!(
        receipt(propose(&next, "one", set("local/Y"))).proposal_id.0,
        "setting-2"
    );
}

#[test]
fn a_session_without_a_host_refuses() {
    let settings = Settings::default();
    assert_eq!(settings.read(KEY), Err(SettingError::Unavailable));
    assert_eq!(
        settings.change(KEY, &SettingRequest::Reset {}),
        Err(SettingError::Unavailable)
    );
}
