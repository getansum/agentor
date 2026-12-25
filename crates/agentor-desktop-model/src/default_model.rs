//! The project's model for new conversations as the operator sees it: what is
//! saved, what the model menu may do with it, and the card of a change the
//! session's model proposed. The runtime owns the setting and the proposal;
//! this module only words them and addresses the decision.
use crate::next_model::{Card, Choice, Decision, Target};
use agentor_protocol::{
    ModelSource, ProposalStatus, SessionInstanceId, SettingChanged, SettingProposal, SettingState,
};

/// What the model menu knows about the setting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Props {
    /// The project's own value.
    pub saved: Option<String>,
    /// Whether the saved model can be used now.
    pub available: bool,
    /// The selected model, when it may be saved: it belongs to the connection
    /// this conversation runs on.
    pub candidate: Option<String>,
}

/// A change the operator makes from the model menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Set(String),
    Reset,
}

impl Props {
    /// The line above the actions; `None` when the project has no default.
    pub fn status(&self) -> Option<String> {
        self.saved.as_ref().map(|model| {
            if self.available {
                format!("New chats use {model}")
            } else {
                format!("New chats use {model}, which is not available")
            }
        })
    }

    pub fn actions(&self) -> Vec<(String, Change)> {
        let set = self
            .candidate
            .as_ref()
            .filter(|model| self.saved.as_ref() != Some(model))
            .map(|model| {
                (
                    format!("Use {model} for new chats"),
                    Change::Set(model.clone()),
                )
            });
        let reset = self
            .saved
            .as_ref()
            .map(|_| ("Remove the default for new chats".into(), Change::Reset));
        set.into_iter().chain(reset).collect()
    }
}

/// What the operator is told after a change was saved.
pub fn saved_notice(change: &SettingChanged, state: Option<&SettingState>) -> String {
    let saved = match &change.after {
        Some(model) => format!("Saved: new chats in this project use {model}."),
        None => "New chats in this project have no default model now.".into(),
    };
    let shadowed = state
        .filter(|state| state.forecast.shadowed_by == Some(ModelSource::Profile))
        .and_then(|state| state.forecast.effective.as_ref())
        .map_or_else(String::new, |model| {
            format!(" The selected profile still starts them on {model}.")
        });
    format!("{saved}{shadowed} This chat keeps its model.")
}

/// A proposed change with what the operator needs to decide it. Whole minutes
/// keep the value equal between readings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub target: Target,
    pub proposal: SettingProposal,
    pub minutes_left: Option<u64>,
}

impl Offer {
    pub fn new(instance: SessionInstanceId, mut proposal: SettingProposal) -> Self {
        Self {
            target: Target {
                instance,
                proposal: proposal.proposal_id.clone(),
            },
            minutes_left: proposal
                .expires_in_seconds
                .take()
                .map(|seconds| seconds.div_ceil(60).max(1)),
            proposal,
        }
    }

    /// `None` when the operator closed it themselves by refusing.
    pub fn card(&self) -> Option<Card> {
        let preview = &self.proposal.preview;
        let after = preview.after.as_deref();
        let ended = |title: &str, detail: String| Card {
            title: title.into(),
            detail,
            open: false,
            choices: &[Choice::Dismiss],
        };
        Some(match self.proposal.status {
            ProposalStatus::Pending => {
                let left = self
                    .minutes_left
                    .map_or_else(String::new, |minutes| format!(" · {minutes} min left"));
                let mut detail = format!(
                    "Now {} · This project{left}",
                    preview.before.as_deref().unwrap_or("no default")
                );
                if let Some(model) = &preview.forecast.effective
                    && after != Some(model)
                {
                    detail.push_str(&format!("\nNew chats would start on {model}."));
                }
                detail.push_str("\nOpen chats keep their models.");
                Card {
                    title: after.map_or_else(
                        || "Remove the default model for new chats?".into(),
                        |model| format!("Use {model} for new chats?"),
                    ),
                    detail,
                    open: true,
                    choices: &[Choice::Decline, Choice::Save],
                }
            }
            ProposalStatus::Applied => ended(
                "Saved for new chats",
                after.map_or_else(
                    || "This project has no default model now.".into(),
                    |model| format!("They use {model}. This chat keeps its model."),
                ),
            ),
            ProposalStatus::Expired => ended(
                "The offer for new chats expired",
                "Nothing was saved.".into(),
            ),
            ProposalStatus::Rejected => return None,
            _ => ended(
                "Nothing was saved for new chats",
                self.proposal.reason.map_or_else(
                    || "The offer no longer applies.".into(),
                    |reason| format!("The offer no longer applies: {reason}."),
                ),
            ),
        })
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
    use agentor_protocol::{ProposalId, SettingForecast, SettingKey, SettingPreview, StaleReason};
    let long = "example/very-long-reasoning-model-name-2026-12-preview";
    let offer = |index: usize, after: Option<&str>, status: ProposalStatus, reason| {
        let effective = after.unwrap_or("example/fast").to_owned();
        Offer::new(
            SessionInstanceId(1),
            SettingProposal {
                proposal_id: ProposalId(format!("setting-{index}")),
                status,
                preview: SettingPreview {
                    key: SettingKey::ConversationDefaultModel,
                    before: after.is_none().then(|| long.into()),
                    after: after.map(str::to_owned),
                    revision: 1,
                    forecast: SettingForecast {
                        effective: Some(effective),
                        source: ModelSource::Project,
                        shadowed_by: None,
                    },
                    reverts: None,
                },
                reason,
                expires_in_seconds: status.is_open().then_some(300),
            },
        )
    };
    vec![
        offer(1, Some(long), ProposalStatus::Pending, None),
        offer(2, None, ProposalStatus::Pending, None),
        offer(3, Some(long), ProposalStatus::Applied, None),
        offer(4, Some(long), ProposalStatus::Expired, None),
        offer(
            5,
            Some(long),
            ProposalStatus::Stale,
            Some(StaleReason::SettingChanged),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_menu_offers_only_what_would_change_something() {
        let props = |saved: Option<&str>, candidate: Option<&str>| Props {
            saved: saved.map(str::to_owned),
            available: true,
            candidate: candidate.map(str::to_owned),
        };
        let actions = |props: Props| {
            props
                .actions()
                .into_iter()
                .map(|(_, change)| change)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            actions(props(None, Some("a/x"))),
            [Change::Set("a/x".into())]
        );
        assert_eq!(
            actions(props(Some("a/y"), Some("a/x"))),
            [Change::Set("a/x".into()), Change::Reset]
        );
        assert_eq!(actions(props(Some("a/x"), Some("a/x"))), [Change::Reset]);
        assert_eq!(actions(props(None, None)), []);
        // A saved model that is gone can still be removed.
        let gone = Props {
            available: false,
            ..props(Some("a/x"), None)
        };
        assert!(gone.status().unwrap().contains("not available"));
        assert_eq!(actions(gone), [Change::Reset]);
    }

    #[test]
    fn a_pending_offer_names_the_difference_and_the_term() {
        let card = examples()[0].card().unwrap();
        let text = format!("{}\n{}", card.title, card.detail);
        for part in [
            "example/very-long-reasoning-model-name-2026-12-preview",
            "Now no default",
            "5 min left",
            "Open chats keep their models",
        ] {
            assert!(text.contains(part), "{part:?} in {text:?}");
        }
        let removal = examples()[1].card().unwrap();
        assert!(
            removal
                .detail
                .contains("New chats would start on example/fast")
        );
    }

    #[test]
    fn a_closed_offer_can_only_be_dismissed() {
        for offer in examples() {
            let open = offer.proposal.status == ProposalStatus::Pending;
            for choice in [Choice::Save, Choice::Decline] {
                assert_eq!(offer.decide(choice).is_some(), open);
            }
            assert_eq!(offer.decide(Choice::Dismiss).is_some(), !open);
            assert!(offer.decide(Choice::Use).is_none());
        }
    }
}
