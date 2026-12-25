//! The project's model for new conversations in the console: shows it, changes
//! it by the operator's own command, and carries the decision on a change the
//! session's model proposed.
//!
//! Every write is a command the operator typed. What is typed as chat is never
//! a decision, and no command here changes the model of this conversation.

use std::io::{self, Write};

use agentor_protocol::{
    ModelSource, ProposalDecision, ProposalStatus, SettingChanged, SettingError, SettingKey,
    SettingProposal, SettingRequest, SettingState,
};
use agentor_runtime::SessionHandle;
use agentor_tui::{PromptInput, TerminalEvent, TerminalRenderer};

const KEY: SettingKey = SettingKey::ConversationDefaultModel;
const USAGE: &str = "Usage: /default-model [provider/id|reset|undo|save|keep]";

/// One line about a proposal the operator did not close themselves. The
/// command comes first: a narrow terminal cuts the end.
pub(super) fn notice(proposal: &SettingProposal) -> Option<String> {
    let what = effect(proposal.preview.after.as_deref());
    Some(match proposal.status {
        ProposalStatus::Pending => format!(
            "/default-model · Save for new conversations: {what}?{}",
            time_left(proposal)
        ),
        ProposalStatus::Expired => format!("The offer for new conversations expired: {what}"),
        ProposalStatus::Stale => format!(
            "New conversations stay as they are{}",
            proposal
                .reason
                .map_or_else(String::new, |reason| format!(" · {reason}"))
        ),
        _ => return None,
    })
}

fn time_left(proposal: &SettingProposal) -> String {
    proposal
        .expires_in_seconds
        .map_or_else(String::new, |seconds| {
            format!(" · {} min left", seconds.div_ceil(60).max(1))
        })
}

fn effect(value: Option<&str>) -> String {
    value.map_or_else(|| "no project default".into(), str::to_owned)
}

pub(super) fn handle(
    argument: &str,
    session: &SessionHandle,
    input: &mut impl PromptInput,
    output: &mut impl Write,
) -> io::Result<()> {
    let mut renderer = TerminalRenderer::new(output);
    let argument = argument.trim();
    let request = match argument {
        "" => return show(session, input, &mut renderer),
        "save" => return decide(session, ProposalDecision::Accept, &mut renderer),
        "keep" => return decide(session, ProposalDecision::Reject, &mut renderer),
        "reset" => SettingRequest::Reset {},
        "undo" => match session.setting(KEY) {
            Ok(SettingState {
                last_change: Some(change),
                ..
            }) => SettingRequest::Revert {
                change_id: change.change_id,
            },
            Ok(_) => return renderer.render(TerminalEvent::Result("Nothing to undo.")),
            Err(error) => return refuse(&error, &mut renderer),
        },
        model if model.contains('/') && !model.contains(char::is_whitespace) => {
            SettingRequest::Set {
                value: model.into(),
            }
        }
        _ => return renderer.render(TerminalEvent::Error(USAGE)),
    };
    match session.change_setting(KEY, &request) {
        Ok(Some(changed)) => renderer.render(TerminalEvent::Result(&saved(
            &changed,
            session.setting(KEY).ok().as_ref(),
        ))),
        Ok(None) => renderer.render(TerminalEvent::Result("Already set. Nothing changed.")),
        Err(error) => refuse(&error, &mut renderer),
    }
}

fn show(
    session: &SessionHandle,
    input: &mut impl PromptInput,
    renderer: &mut TerminalRenderer<&mut impl Write>,
) -> io::Result<()> {
    match session.setting(KEY) {
        Ok(state) => renderer.render(TerminalEvent::Result(&describe(&state)))?,
        Err(error) => return refuse(&error, renderer),
    }
    let Some(proposal) = session
        .setting_proposal()
        .filter(|proposal| proposal.status == ProposalStatus::Pending)
    else {
        return Ok(());
    };
    renderer.render(TerminalEvent::Result(&question(&proposal)))?;
    // Piped input is read line by line as chat: print the commands instead.
    if !input.is_interactive() {
        return renderer.render(TerminalEvent::Result(
            "/default-model save  Save it\n/default-model keep  Keep the setting as it is",
        ));
    }
    let choice = super::choose(
        input,
        renderer.output_mut(),
        "New conversations > ",
        vec!["Save it".into(), "Keep the setting as it is".into()],
    )?;
    match choice {
        Some(0) => decide(session, ProposalDecision::Accept, renderer),
        Some(_) => decide(session, ProposalDecision::Reject, renderer),
        None => Ok(()),
    }
}

fn decide(
    session: &SessionHandle,
    decision: ProposalDecision,
    renderer: &mut TerminalRenderer<&mut impl Write>,
) -> io::Result<()> {
    let Some(proposal) = session.setting_proposal() else {
        return renderer.render(TerminalEvent::Result("No change is offered."));
    };
    let proposal = match session.resolve_setting(&proposal.proposal_id, decision) {
        Ok(proposal) => proposal,
        Err(error) => return refuse(&error, renderer),
    };
    let text = match proposal.status {
        ProposalStatus::Applied => {
            let state = session.setting(KEY).ok();
            match state.as_ref().and_then(|state| state.last_change.as_ref()) {
                Some(change) => saved(change, state.as_ref()),
                None => "Saved for new conversations.".into(),
            }
        }
        ProposalStatus::Rejected => "The setting stays as it is.".into(),
        _ => notice(&proposal).unwrap_or_default(),
    };
    renderer.render(TerminalEvent::Result(&text))
}

fn refuse(
    error: &SettingError,
    renderer: &mut TerminalRenderer<&mut impl Write>,
) -> io::Result<()> {
    let text = match error {
        SettingError::NotFound => {
            "Choose a model of this conversation's connection. /models lists them.".into()
        }
        SettingError::NotRevertible => {
            "The setting changed since. Look at /default-model and decide again.".into()
        }
        SettingError::Changed => {
            "The setting just changed. Look at /default-model and try again.".into()
        }
        SettingError::ValueUnavailable(model) => {
            format!("{model} is not available now, so it cannot be restored.")
        }
        SettingError::Unavailable => "This session has no project settings.".into(),
        error => error.to_string(),
    };
    renderer.render(TerminalEvent::Error(&text))
}

/// What a new conversation would use and why.
fn describe(state: &SettingState) -> String {
    let effective = state
        .forecast
        .effective
        .as_deref()
        .unwrap_or("the model you choose then");
    let mut text = match (&state.stored, state.forecast.shadowed_by) {
        (Some(stored), _) if !state.available => format!(
            "New conversations of this project use {stored}, but it is not available now.\n  They will not start until you choose another model or use /default-model reset."
        ),
        (Some(stored), Some(_)) => format!(
            "New conversations start on {effective}: the profile names its own model.\n  Without that profile they use the project default, {stored}."
        ),
        (Some(stored), None) => {
            format!("New conversations of this project start on {stored} (project default).")
        }
        (None, _) => format!(
            "This project has no default model. New conversations start on {effective} ({}).",
            reason(state.forecast.source)
        ),
    };
    if state
        .last_change
        .as_ref()
        .is_some_and(|change| change.revision == state.revision)
    {
        text.push_str("\n  /default-model undo takes back the last change.");
    }
    text
}

fn reason(source: ModelSource) -> &'static str {
    match source {
        ModelSource::Profile => "from the profile",
        ModelSource::Project => "project default",
        ModelSource::Default => "configured or last selected",
        _ => "as in this conversation",
    }
}

/// Everything the operator decides on.
fn question(proposal: &SettingProposal) -> String {
    let preview = &proposal.preview;
    let mut text = format!(
        "Save for new conversations of this project?\n  Now {} → {}{}",
        effect(preview.before.as_deref()),
        effect(preview.after.as_deref()),
        time_left(proposal)
    );
    if let Some(model) = &preview.forecast.effective
        && preview.after.as_ref() != Some(model)
    {
        text.push_str(&format!(
            "\n  They would start on {model} ({}).",
            reason(preview.forecast.source)
        ));
    }
    text.push_str("\n  Open conversations keep their models.");
    text
}

fn saved(change: &SettingChanged, state: Option<&SettingState>) -> String {
    let mut text = format!(
        "New conversations of this project: {} → {}",
        effect(change.before.as_deref()),
        effect(change.after.as_deref()),
    );
    if let Some(forecast) = state.map(|state| &state.forecast)
        && let Some(model) = &forecast.effective
        && change.after.as_ref() != Some(model)
    {
        text.push_str(&format!(
            "\n  They start on {model} ({}).",
            reason(forecast.source)
        ));
    }
    text.push_str("\n  This conversation keeps its model · /default-model undo");
    text
}

#[cfg(test)]
mod tests {
    use agentor_protocol::{ProposalId, SettingForecast, SettingPreview, StaleReason};

    use super::*;

    fn proposal(status: ProposalStatus) -> SettingProposal {
        SettingProposal {
            proposal_id: ProposalId("setting-1".into()),
            status,
            preview: SettingPreview {
                key: KEY,
                before: None,
                after: Some("fixture/other".into()),
                revision: 0,
                forecast: SettingForecast {
                    effective: Some("fixture/base".into()),
                    source: ModelSource::Profile,
                    shadowed_by: Some(ModelSource::Profile),
                },
                reverts: None,
            },
            reason: (status == ProposalStatus::Stale).then_some(StaleReason::SettingChanged),
            expires_in_seconds: status.is_open().then_some(299),
        }
    }

    #[test]
    fn a_question_shows_the_difference_the_effect_and_the_term() {
        let text = question(&proposal(ProposalStatus::Pending));
        for part in [
            "no project default → fixture/other",
            "5 min left",
            "start on fixture/base (from the profile)",
            "Open conversations keep their models",
        ] {
            assert!(text.contains(part), "{part:?} in {text:?}");
        }
        assert!(
            notice(&proposal(ProposalStatus::Pending))
                .unwrap()
                .starts_with("/default-model")
        );
    }

    #[test]
    fn only_what_the_operator_did_not_do_is_announced() {
        for (status, announced) in [
            (ProposalStatus::Pending, true),
            (ProposalStatus::Expired, true),
            (ProposalStatus::Stale, true),
            (ProposalStatus::Applied, false),
            (ProposalStatus::Rejected, false),
        ] {
            assert_eq!(notice(&proposal(status)).is_some(), announced, "{status:?}");
        }
    }

    #[test]
    fn an_unavailable_default_names_the_way_out() {
        let text = describe(&SettingState {
            key: KEY,
            stored: Some("fixture/gone".into()),
            revision: 1,
            forecast: SettingForecast {
                effective: Some("fixture/gone".into()),
                source: ModelSource::Project,
                shadowed_by: None,
            },
            available: false,
            last_change: None,
        });
        assert!(text.contains("not available"), "{text}");
        assert!(text.contains("/default-model reset"), "{text}");
    }
}
