use std::sync::Arc;

use super::*;

fn conditions(model: &str) -> Conditions {
    Conditions {
        client: ClientKind::Cli,
        profile: Some("developer".into()),
        model: Some(model.into()),
        access_mode: AccessMode::ReadOnly,
        workspace_trusted: false,
    }
}

fn allowed() -> Vec<String> {
    vec!["local/X".into(), "local/Y".into()]
}

fn receipt(proposed: Result<Proposed, ProposalError>) -> ModelProposal {
    match proposed {
        Ok(Proposed::Receipt(proposal)) => proposal,
        other => panic!("expected a receipt: {other:?}"),
    }
}

fn propose(
    proposals: &mut Proposals,
    call: &str,
    from: &str,
    to: &str,
    now: Instant,
) -> Result<Proposed, ProposalError> {
    proposals.propose(call, conditions(from), &allowed(), to, now)
}

/// A pending proposal of Y made at `now`.
fn pending(now: Instant) -> (Proposals, ProposalId) {
    let mut proposals = Proposals::default();
    let proposal = receipt(propose(&mut proposals, "call-1", "local/X", "local/Y", now));
    assert_eq!(proposal.status, ProposalStatus::Pending);
    (proposals, proposal.proposal_id)
}

#[test]
fn a_proposal_waits_for_the_operator_for_five_minutes() {
    let now = Instant::now();
    let (mut proposals, id) = pending(now);
    let proposal = proposals
        .status(&id, now + Duration::from_secs(10))
        .unwrap();
    assert_eq!(
        (proposal.from.as_str(), proposal.to.as_str()),
        ("local/X", "local/Y")
    );
    assert_eq!(proposal.expires_in_seconds, Some(290));
    assert_eq!(proposals.accepted(now), None);

    let late = now + LIFETIME;
    let expired = proposals.status(&id, late).unwrap();
    assert_eq!(expired.status, ProposalStatus::Expired);
    assert_eq!(expired.expires_in_seconds, None);
    // A late decision changes nothing.
    let decided = proposals
        .resolve(&id, ProposalDecision::Accept, None, late)
        .unwrap();
    assert_eq!(decided.status, ProposalStatus::Expired);
    assert_eq!(proposals.accepted(late), None);
}

#[test]
fn only_a_model_of_the_connection_can_be_proposed() {
    let now = Instant::now();
    let mut proposals = Proposals::default();
    for hidden in ["other/Z", "local/missing", ""] {
        assert_eq!(
            propose(&mut proposals, "call", "local/X", hidden, now),
            Err(ProposalError::NotFound)
        );
    }
    // The running model is not a change and needs no decision.
    assert_eq!(
        propose(&mut proposals, "call", "local/X", "local/X", now),
        Ok(Proposed::NoChange)
    );
    assert_eq!(proposals.latest(now), None);
    // Without a known running model there is nothing to return to.
    let unknown = Conditions {
        model: None,
        ..conditions("local/X")
    };
    assert_eq!(
        proposals.propose("call", unknown, &allowed(), "local/Y", now),
        Err(ProposalError::Unavailable)
    );
}

#[test]
fn a_repeated_call_is_the_same_proposal_and_a_second_one_is_busy() {
    let now = Instant::now();
    let (mut proposals, id) = pending(now);
    let later = now + Duration::from_secs(30);
    let again = receipt(propose(
        &mut proposals,
        "call-1",
        "local/X",
        "local/Y",
        later,
    ));
    assert_eq!(again.proposal_id, id);
    assert_eq!(again.expires_in_seconds, Some(270));
    // The same call with other data is a conflict, not a new proposal.
    assert_eq!(
        propose(&mut proposals, "call-1", "local/X", "local/X", later),
        Err(ProposalError::Conflict)
    );
    assert_eq!(
        propose(&mut proposals, "call-2", "local/X", "local/Y", later),
        Err(ProposalError::Busy)
    );
    // An accepted choice still occupies the slot.
    proposals
        .resolve(&id, ProposalDecision::Accept, None, later)
        .unwrap();
    assert_eq!(
        propose(&mut proposals, "call-3", "local/X", "local/Y", later),
        Err(ProposalError::Busy)
    );
    // A closed one frees it, and identifiers are not reused.
    proposals.cancel(&id, later).unwrap();
    let next = receipt(propose(
        &mut proposals,
        "call-3",
        "local/X",
        "local/Y",
        later,
    ));
    assert_ne!(next.proposal_id, id);
    assert_eq!(proposals.status(&id, later), Err(ProposalError::NotFound));
    // Providers reuse call identifiers between responses: once the proposal
    // is closed, the same identifier makes a new one.
    proposals
        .resolve(&next.proposal_id, ProposalDecision::Reject, None, later)
        .unwrap();
    let reused = receipt(propose(
        &mut proposals,
        "call-3",
        "local/X",
        "local/Y",
        later,
    ));
    assert_eq!(reused.status, ProposalStatus::Pending);
    assert_ne!(reused.proposal_id, next.proposal_id);
}

#[test]
fn a_decision_takes_effect_once() {
    let now = Instant::now();
    let (mut proposals, id) = pending(now);
    let current = conditions("local/X");
    let accepted = proposals
        .resolve(&id, ProposalDecision::Accept, Some(&current), now)
        .unwrap();
    assert_eq!(accepted.status, ProposalStatus::Accepted);
    assert_eq!(proposals.accepted(now).as_deref(), Some("local/Y"));
    // A second decision, even the opposite one, reads the state.
    let again = proposals
        .resolve(&id, ProposalDecision::Reject, Some(&current), now)
        .unwrap();
    assert_eq!(again.status, ProposalStatus::Accepted);

    let cancelled = proposals.cancel(&id, now).unwrap();
    assert_eq!(cancelled.status, ProposalStatus::Cancelled);
    assert_eq!(proposals.accepted(now), None);
    assert_eq!(
        proposals.cancel(&id, now).unwrap().status,
        ProposalStatus::Cancelled
    );

    let (mut proposals, id) = pending(now);
    let rejected = proposals
        .resolve(&id, ProposalDecision::Reject, None, now)
        .unwrap();
    assert_eq!(rejected.status, ProposalStatus::Rejected);
    // Cancelling applies to an accepted choice only.
    assert_eq!(
        proposals.cancel(&id, now).unwrap().status,
        ProposalStatus::Rejected
    );
    let unknown = ProposalId("proposal-9".into());
    assert_eq!(
        proposals.resolve(&unknown, ProposalDecision::Accept, None, now),
        Err(ProposalError::NotFound)
    );
}

#[test]
fn an_accepted_choice_does_not_outlive_the_original_term() {
    let now = Instant::now();
    let (mut proposals, id) = pending(now);
    let almost = now + LIFETIME - Duration::from_secs(1);
    proposals
        .resolve(&id, ProposalDecision::Accept, None, almost)
        .unwrap();
    assert_eq!(proposals.accepted(almost).as_deref(), Some("local/Y"));
    assert_eq!(proposals.accepted(now + LIFETIME), None);
    let stale = proposals.status(&id, now + LIFETIME).unwrap();
    assert_eq!(
        (stale.status, stale.reason),
        (ProposalStatus::Stale, Some(StaleReason::Expired))
    );
}

#[test]
fn changed_conditions_make_a_proposal_stale() {
    let now = Instant::now();
    // At the decision, when the caller can read the conditions.
    let (mut proposals, id) = pending(now);
    let widened = Conditions {
        access_mode: AccessMode::ReadWrite,
        ..conditions("local/X")
    };
    let stale = proposals
        .resolve(&id, ProposalDecision::Accept, Some(&widened), now)
        .unwrap();
    assert_eq!(
        (stale.status, stale.reason),
        (ProposalStatus::Stale, Some(StaleReason::ConditionsChanged))
    );
    assert_eq!(proposals.accepted(now), None);

    // At the next request, for an accepted choice too.
    let (mut proposals, id) = pending(now);
    proposals.observe(&conditions("local/X"), now);
    proposals
        .resolve(&id, ProposalDecision::Accept, None, now)
        .unwrap();
    assert_eq!(proposals.accepted(now).as_deref(), Some("local/Y"));
    let other_profile = Conditions {
        profile: None,
        ..conditions("local/X")
    };
    proposals.observe(&other_profile, now);
    assert_eq!(proposals.accepted(now), None);
    assert_eq!(
        proposals.status(&id, now).unwrap().reason,
        Some(StaleReason::ConditionsChanged)
    );
}

#[test]
fn a_message_before_the_decision_makes_the_proposal_stale() {
    let now = Instant::now();
    let (mut proposals, id) = pending(now);
    proposals.message_accepted(now);
    let stale = proposals.status(&id, now).unwrap();
    assert_eq!(
        (stale.status, stale.reason),
        (ProposalStatus::Stale, Some(StaleReason::NewMessage))
    );
    let decided = proposals
        .resolve(&id, ProposalDecision::Accept, None, now)
        .unwrap();
    assert_eq!(decided.status, ProposalStatus::Stale);

    // After consent the message is what the choice waits for.
    let (mut proposals, id) = pending(now);
    proposals
        .resolve(&id, ProposalDecision::Accept, None, now)
        .unwrap();
    proposals.message_accepted(now);
    assert_eq!(
        proposals.status(&id, now).unwrap().status,
        ProposalStatus::Accepted
    );
}

#[test]
fn a_manual_model_choice_supersedes_what_was_open() {
    let now = Instant::now();
    let (mut previous, id) = pending(now);
    previous
        .resolve(&id, ProposalDecision::Accept, None, now)
        .unwrap();
    let mut replacement = Proposals::default();
    replacement.supersede(&previous);
    let stale = replacement.status(&id, now).unwrap();
    assert_eq!(
        (stale.status, stale.reason),
        (ProposalStatus::Stale, Some(StaleReason::ModelChanged))
    );
    assert_eq!(replacement.accepted(now), None);
    let next = receipt(propose(
        &mut replacement,
        "call-2",
        "local/Y",
        "local/X",
        now,
    ));
    assert_ne!(next.proposal_id, id);
}

#[test]
fn concurrent_decisions_have_one_effect() {
    let shared = Arc::new(NextModel::default());
    let proposal = receipt(shared.propose("call-1", conditions("local/X"), &allowed(), "local/Y"));
    let id = proposal.proposal_id;
    let decisions = [ProposalDecision::Accept, ProposalDecision::Reject];
    let outcomes: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|index| {
                let (shared, id) = (&shared, &id);
                scope.spawn(move || {
                    shared
                        .resolve(id, decisions[index % 2], None)
                        .unwrap()
                        .status
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect()
    });
    // Whichever decision came first is the only one that took effect.
    let settled = shared.status(&id).unwrap().status;
    assert!(matches!(
        settled,
        ProposalStatus::Accepted | ProposalStatus::Rejected
    ));
    assert!(outcomes.iter().all(|status| *status == settled));
}

#[test]
fn options_name_the_models_of_the_connection_and_mark_the_current() {
    let listed = options(&allowed(), Some("local/Y"));
    assert_eq!(
        listed
            .iter()
            .map(|option| (option.key.as_str(), option.label.as_str(), option.current))
            .collect::<Vec<_>>(),
        [("local/X", "X", false), ("local/Y", "Y", true)]
    );
}

/// An accepted choice of Y bound to the message admitted as command 7.
fn bound(now: Instant) -> (Proposals, ProposalId) {
    let (mut proposals, id) = pending(now);
    proposals
        .resolve(&id, ProposalDecision::Accept, None, now)
        .unwrap();
    proposals.bind(7, now);
    (proposals, id)
}

#[test]
fn a_bound_choice_is_used_once_by_its_own_message() {
    let now = Instant::now();
    let current = conditions("local/X");
    let (mut proposals, id) = bound(now);
    assert_eq!(proposals.start(6, &current, now), Start::Current);
    assert_eq!(
        proposals.start(7, &current, now),
        Start::Once("local/Y".into())
    );
    assert_eq!(
        proposals.status(&id, now).unwrap().status,
        ProposalStatus::Applied
    );
    assert_eq!(proposals.start(7, &current, now), Start::Current);
    assert_eq!(proposals.accepted(now), None);
    // Too late to withdraw, and the next message does not find it.
    assert_eq!(
        proposals.cancel(&id, now).unwrap().status,
        ProposalStatus::Applied
    );
    proposals.bind(8, now);
    assert_eq!(proposals.start(8, &current, now), Start::Current);

    // A choice that is only pending binds to nothing.
    let (mut proposals, _) = pending(now);
    proposals.bind(7, now);
    assert_eq!(proposals.start(7, &current, now), Start::Current);
}

#[test]
fn a_bound_choice_ends_with_a_message_that_never_started() {
    let now = Instant::now();
    let (mut proposals, id) = bound(now);
    proposals.release(6);
    assert_eq!(proposals.accepted(now).as_deref(), Some("local/Y"));
    proposals.release(7);
    assert_eq!(
        proposals.status(&id, now).unwrap().status,
        ProposalStatus::Cancelled
    );

    let (mut proposals, id) = bound(now);
    assert!(matches!(
        proposals.start(7, &conditions("local/X"), now),
        Start::Once(_)
    ));
    proposals.fail(7);
    assert_eq!(
        proposals.status(&id, now).unwrap().status,
        ProposalStatus::Failed
    );
}

#[test]
fn a_choice_that_no_longer_holds_is_refused_not_replaced() {
    let now = Instant::now();
    let current = conditions("local/X");
    let (mut proposals, _) = bound(now);
    assert_eq!(
        proposals.start(7, &current, now + LIFETIME),
        Start::Refused(StaleReason::Expired)
    );
    let (mut proposals, _) = bound(now);
    let widened = Conditions {
        access_mode: AccessMode::Bypass,
        ..current.clone()
    };
    assert_eq!(
        proposals.start(7, &widened, now),
        Start::Refused(StaleReason::ConditionsChanged)
    );
    // The operator's own actions are not refusals.
    let (mut proposals, _) = bound(now);
    proposals.invalidate(StaleReason::ModelChanged, now);
    assert_eq!(proposals.start(7, &current, now), Start::Current);
    let (mut proposals, id) = bound(now);
    proposals.cancel(&id, now).unwrap();
    assert_eq!(proposals.start(7, &current, now), Start::Current);
}

/// Subscribers wake on a change of the proposal, not on a reading of it.
#[test]
fn a_change_wakes_the_client_and_a_reading_does_not() {
    let shared = NextModel::default();
    let mut changes = shared.subscribe();
    let receipt = receipt(shared.propose("call", conditions("local/X"), &allowed(), "local/Y"));
    assert!(changes.has_changed().unwrap());
    assert_eq!(
        *changes.borrow_and_update(),
        Some((receipt.proposal_id.clone(), ProposalStatus::Pending))
    );
    assert!(shared.latest().is_some());
    assert!(!changes.has_changed().unwrap());
    shared.invalidate(StaleReason::ConditionsChanged);
    assert_eq!(
        *changes.borrow_and_update(),
        Some((receipt.proposal_id, ProposalStatus::Stale))
    );
    shared.invalidate(StaleReason::ModelChanged);
    assert!(
        !changes.has_changed().unwrap(),
        "a closed proposal stays closed"
    );
}
