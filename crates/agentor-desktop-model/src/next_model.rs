//! The one-time model choice as the operator sees it: what is proposed, for
//! which conversation, what may be decided now, and how it ended. The runtime
//! owns the proposal; this module only words it and addresses the decision.
use agentor_protocol::{ModelProposal, ProposalId, ProposalStatus, SessionInstanceId, StaleReason};

/// Names one proposal of one live session. Proposal identifiers repeat
/// between sessions, so a decision always carries the instance as well.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Target {
    pub instance: SessionInstanceId,
    pub proposal: ProposalId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    /// Use the proposed model for the next message.
    Use,
    /// Keep the conversation's model.
    Keep,
    /// Withdraw an accepted choice before a message used it.
    Cancel,
    /// Save a proposed project setting.
    Save,
    /// Leave the project setting as it is.
    Decline,
    /// Hide how a closed proposal ended.
    Dismiss,
}

impl Choice {
    pub fn label(self) -> &'static str {
        match self {
            Self::Use => "Use for next message",
            Self::Keep => "Keep current model",
            Self::Cancel => "Cancel",
            Self::Save => "Save for new chats",
            Self::Decline => "Don't save",
            Self::Dismiss => "Dismiss",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub target: Target,
    pub choice: Choice,
}

/// A proposal with what the operator needs to decide it. Whole minutes keep
/// the value equal between readings, so a waiting card does not redraw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub target: Target,
    /// The conversation it applies to.
    pub dialogue: String,
    pub from: String,
    pub to: String,
    pub status: ProposalStatus,
    pub reason: Option<StaleReason>,
    pub minutes_left: Option<u64>,
}

/// What the card says and which decisions it offers, the main one last.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Card {
    pub title: String,
    pub detail: String,
    /// The operator still has something to decide or withdraw.
    pub open: bool,
    pub choices: &'static [Choice],
}

impl Offer {
    pub fn new(instance: SessionInstanceId, dialogue: String, proposal: ModelProposal) -> Self {
        Self {
            target: Target {
                instance,
                proposal: proposal.proposal_id,
            },
            dialogue,
            from: proposal.from,
            to: proposal.to,
            status: proposal.status,
            reason: proposal.reason,
            minutes_left: proposal
                .expires_in_seconds
                .map(|seconds| seconds.div_ceil(60).max(1)),
        }
    }

    /// `None` when the operator closed it themselves: there is nothing to tell.
    pub fn card(&self) -> Option<Card> {
        let (from, to) = (&self.from, &self.to);
        let ended = |title: String, detail: String| Card {
            title,
            detail,
            open: false,
            choices: &[Choice::Dismiss],
        };
        let left = self
            .minutes_left
            .map_or_else(String::new, |minutes| format!(" · {minutes} min left"));
        Some(match self.status {
            ProposalStatus::Pending => Card {
                title: format!("Use {to} for one message?"),
                detail: format!(
                    "Now {from} · Connection {} · Chat “{}”{left}\nOnly your next message changes model. Your settings stay the same.",
                    self.connection(),
                    self.dialogue
                ),
                open: true,
                choices: &[Choice::Keep, Choice::Use],
            },
            ProposalStatus::Accepted => Card {
                title: format!("{to} for the next message"),
                detail: format!("Then back to {from}{left}"),
                open: true,
                choices: &[Choice::Cancel],
            },
            ProposalStatus::Applied => ended(
                format!("Message sent to {to}"),
                format!("The next message goes to {from}."),
            ),
            ProposalStatus::Failed => ended(
                format!("{to} could not take the message"),
                format!("Nothing was sent. Send it again to use {from}."),
            ),
            ProposalStatus::Expired => ended(
                format!("The offer to use {to} expired"),
                format!("Messages go to {from}."),
            ),
            ProposalStatus::Stale => ended(
                format!("{to} will not be used"),
                self.reason.map_or_else(
                    || "The offer no longer applies.".into(),
                    |reason| format!("The offer no longer applies: {reason}."),
                ),
            ),
            ProposalStatus::Rejected | ProposalStatus::Cancelled => return None,
        })
    }

    /// The connection both models belong to: the part of the key before the alias.
    fn connection(&self) -> &str {
        self.to.split_once('/').map_or(&self.to, |(name, _)| name)
    }

    /// The decision, if this offer still allows it.
    pub fn decide(&self, choice: Choice) -> Option<Decision> {
        self.card()?.choices.contains(&choice).then(|| Decision {
            target: self.target.clone(),
            choice,
        })
    }
}

/// Every state the card shows, with long names, for the gallery and tests.
pub fn examples() -> Vec<Offer> {
    let offer = |index: usize, status, reason, minutes_left| Offer {
        target: Target {
            instance: SessionInstanceId(1),
            proposal: ProposalId(format!("proposal-{index}")),
        },
        dialogue: "Review the release checklist and the migration notes".into(),
        from: "example/long-context-instruct-preview".into(),
        to: "example/very-long-reasoning-model-name-2026-12-preview".into(),
        status,
        reason,
        minutes_left,
    };
    vec![
        offer(1, ProposalStatus::Pending, None, Some(5)),
        offer(2, ProposalStatus::Accepted, None, Some(3)),
        offer(3, ProposalStatus::Applied, None, None),
        offer(4, ProposalStatus::Expired, None, None),
        offer(
            5,
            ProposalStatus::Stale,
            Some(StaleReason::ModelChanged),
            None,
        ),
        offer(6, ProposalStatus::Failed, None, None),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(status: ProposalStatus) -> Offer {
        Offer {
            status,
            ..examples().remove(0)
        }
    }

    #[test]
    fn a_pending_offer_names_both_models_the_chat_the_connection_and_the_term() {
        let card = offer(ProposalStatus::Pending).card().unwrap();
        let text = format!("{}\n{}", card.title, card.detail);
        for part in [
            "example/very-long-reasoning-model-name-2026-12-preview",
            "Now example/long-context-instruct-preview",
            "Connection example",
            "“Review the release checklist and the migration notes”",
            "5 min left",
        ] {
            assert!(text.contains(part), "{part:?} in {text:?}");
        }
        assert!(card.open);
    }

    #[test]
    fn each_status_allows_only_its_own_decisions() {
        use Choice::*;
        for (status, allowed) in [
            (ProposalStatus::Pending, &[Keep, Use][..]),
            (ProposalStatus::Accepted, &[Cancel]),
            (ProposalStatus::Applied, &[Dismiss]),
            (ProposalStatus::Failed, &[Dismiss]),
            (ProposalStatus::Expired, &[Dismiss]),
            (ProposalStatus::Stale, &[Dismiss]),
            (ProposalStatus::Rejected, &[]),
            (ProposalStatus::Cancelled, &[]),
        ] {
            let offer = offer(status);
            assert_eq!(offer.card().is_some(), !allowed.is_empty(), "{status:?}");
            for choice in [Use, Keep, Cancel, Dismiss] {
                let decision = offer.decide(choice);
                assert_eq!(decision.is_some(), allowed.contains(&choice), "{status:?}");
                if let Some(decision) = decision {
                    assert_eq!(decision.target, offer.target);
                }
            }
        }
    }

    #[test]
    fn the_term_is_shown_in_whole_minutes_and_never_as_zero() {
        for (seconds, minutes) in [(300, 5), (299, 5), (60, 1), (1, 1), (0, 1)] {
            let offer = Offer::new(
                SessionInstanceId(1),
                "Chat".into(),
                ModelProposal {
                    proposal_id: ProposalId("proposal-1".into()),
                    status: ProposalStatus::Pending,
                    from: "a/x".into(),
                    to: "a/y".into(),
                    reason: None,
                    expires_in_seconds: Some(seconds),
                },
            );
            assert_eq!(offer.minutes_left, Some(minutes));
        }
    }
}
