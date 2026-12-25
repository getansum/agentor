//! The one-time model choice in the console: announces what the session's
//! model proposed and carries the operator's decision to the runtime.
//!
//! A decision is always a command the operator types. An announcement never
//! takes over the prompt, so text meant for the chat cannot become consent,
//! and nothing here reads an answer of the model as a decision.

use std::io::{self, Write};

use agentor_protocol::{ModelProposal, ProposalDecision, ProposalError, ProposalStatus};
use agentor_runtime::SessionHandle;
use agentor_tui::{PromptInput, TerminalEvent, TerminalRenderer};

const USAGE: &str = "Usage: /next-model [use|keep|cancel]";

/// One line about the present state; `None` for what the operator did
/// themselves. The command comes first: a narrow terminal cuts the end.
pub(super) fn notice(proposal: &ModelProposal) -> Option<String> {
    let (from, to) = (&proposal.from, &proposal.to);
    Some(match proposal.status {
        ProposalStatus::Pending => format!(
            "/next-model · Use {to} for one message?{}",
            time_left(proposal)
        ),
        ProposalStatus::Applied => {
            format!("Message sent to {to} · the next one goes to {from}")
        }
        ProposalStatus::Expired => format!("The offer to use {to} expired"),
        ProposalStatus::Failed => {
            format!("{to} could not take the message · nothing was sent")
        }
        ProposalStatus::Stale => format!(
            "{to} will not be used{}",
            proposal
                .reason
                .map_or_else(String::new, |reason| format!(" · {reason}"))
        ),
        ProposalStatus::Accepted | ProposalStatus::Rejected | ProposalStatus::Cancelled => {
            return None;
        }
    })
}

fn time_left(proposal: &ModelProposal) -> String {
    proposal
        .expires_in_seconds
        .map_or_else(String::new, |seconds| {
            format!(" · {} min left", seconds.div_ceil(60).max(1))
        })
}

/// The model accepted for the next message, if any.
pub(super) fn accepted(session: &SessionHandle) -> Option<String> {
    session
        .model_proposal()
        .filter(|proposal| proposal.status == ProposalStatus::Accepted)
        .map(|proposal| proposal.to)
}

/// Why a message typed while a turn runs must wait: the turn stays on its
/// model, so the message could not use the accepted choice.
pub(super) fn hold(session: &SessionHandle) -> Option<String> {
    accepted(session).map(|to| {
        format!(
            "Wait for the current answer: {to} takes the next message. Or use /next-model cancel."
        )
    })
}

/// `dialogue` names the conversation the choice applies to.
pub(super) fn handle(
    argument: &str,
    dialogue: &str,
    session: &SessionHandle,
    input: &mut impl PromptInput,
    output: &mut impl Write,
) -> io::Result<()> {
    let mut renderer = TerminalRenderer::new(output);
    let Some(proposal) = session.model_proposal() else {
        return renderer.render(TerminalEvent::Result("No model is offered."));
    };
    let mut action = argument.trim().to_owned();
    if action.is_empty() {
        renderer.render(TerminalEvent::Result(&describe(&proposal, dialogue)))?;
        let options: &[(&str, &str)] = match proposal.status {
            ProposalStatus::Pending => &[
                ("use", "Use it for the next message"),
                ("keep", "Keep the current model"),
            ],
            ProposalStatus::Accepted => &[("cancel", "Cancel the choice")],
            _ => return Ok(()),
        };
        // Piped input is read line by line as chat: print the commands instead.
        if !input.is_interactive() {
            for (name, label) in options {
                renderer.render(TerminalEvent::Result(&format!(
                    "/next-model {name}  {label}"
                )))?;
            }
            return Ok(());
        }
        let labels = options.iter().map(|(_, label)| (*label).into()).collect();
        let Some(index) = super::choose(input, renderer.output_mut(), "Next message > ", labels)?
        else {
            return Ok(());
        };
        action = options[index].0.into();
    }
    let id = &proposal.proposal_id;
    let result = match action.as_str() {
        "use" => session.resolve_proposal(id, ProposalDecision::Accept),
        "keep" => session.resolve_proposal(id, ProposalDecision::Reject),
        "cancel" => session.cancel_proposal(id),
        _ => return renderer.render(TerminalEvent::Error(USAGE)),
    };
    match result {
        Ok(proposal) => renderer.render(TerminalEvent::Result(&describe(&proposal, dialogue))),
        Err(ProposalError::Busy) => renderer.render(TerminalEvent::Error(
            "A message is already waiting. Clear it with /queue, then decide again.",
        )),
        Err(error) => renderer.render(TerminalEvent::Error(&error.to_string())),
    }
}

/// Everything the operator decides on.
fn describe(proposal: &ModelProposal, dialogue: &str) -> String {
    let (from, to) = (&proposal.from, &proposal.to);
    match proposal.status {
        ProposalStatus::Pending => {
            let connection = to.split_once('/').map_or(to.as_str(), |(name, _)| name);
            format!(
                "Use {to} for one message?\n  Now {from} · connection {connection} · {dialogue}{}\n  Only your next message changes model. Your settings stay the same.",
                time_left(proposal)
            )
        }
        ProposalStatus::Accepted => format!(
            "{to} for the next message, then back to {from}{} · /next-model cancel",
            time_left(proposal)
        ),
        ProposalStatus::Rejected | ProposalStatus::Cancelled => {
            format!("Messages go to {from}.")
        }
        _ => notice(proposal).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use agentor_protocol::{ProposalId, StaleReason};

    use super::*;

    fn proposal(status: ProposalStatus) -> ModelProposal {
        ModelProposal {
            proposal_id: ProposalId("proposal-1".into()),
            status,
            from: "fixture/base".into(),
            to: "fixture/other".into(),
            reason: (status == ProposalStatus::Stale).then_some(StaleReason::ModelChanged),
            expires_in_seconds: status.is_open().then_some(299),
        }
    }

    #[test]
    fn a_pending_offer_names_models_connection_chat_and_term() {
        let text = describe(&proposal(ProposalStatus::Pending), "#3 Release");
        for part in [
            "fixture/other",
            "Now fixture/base",
            "connection fixture",
            "#3 Release",
            "5 min left",
        ] {
            assert!(text.contains(part), "{part:?} in {text:?}");
        }
        // The command survives truncation.
        assert!(
            notice(&proposal(ProposalStatus::Pending))
                .unwrap()
                .starts_with("/next-model")
        );
    }

    #[test]
    fn only_what_the_operator_did_not_do_is_announced() {
        for (status, announced) in [
            (ProposalStatus::Pending, true),
            (ProposalStatus::Applied, true),
            (ProposalStatus::Expired, true),
            (ProposalStatus::Stale, true),
            (ProposalStatus::Failed, true),
            (ProposalStatus::Accepted, false),
            (ProposalStatus::Rejected, false),
            (ProposalStatus::Cancelled, false),
        ] {
            let proposal = proposal(status);
            assert_eq!(notice(&proposal).is_some(), announced, "{status:?}");
            assert!(!describe(&proposal, "chat").is_empty(), "{status:?}");
        }
    }
}
