use std::{mem, num::NonZeroU32};

use agentor_context::{BudgetError, ContextBudget, HistoryGroup, RequiredContext};
use agentor_model::{AssistantMessage, Message, ModelRequest};
use thiserror::Error;

use crate::{Goal, GoalStatus};

use super::{SessionError, compaction::InstalledSummary, last_turn_start, turns};
pub(super) mod attribution;
mod input;
use input::Counter;

pub(super) type TurnContextSource = dyn Fn(&str) -> Vec<String> + Send + Sync;

const OPTIONAL_CONTEXT_LIMIT: u64 = 4096;

/// Diagnostics for a request assembled by the session, before provider-specific encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextReport {
    /// Serialized sizes of the components in the required request.
    pub breakdown: Option<attribution::Parts>,
    /// Time without meaningful provider progress, only during a live wait.
    pub idle: std::time::Duration,
    /// Transport state while waiting for another attempt. Never stored in history.
    pub retry: Option<(agentor_model::ModelError, std::time::Duration)>,
    /// Sum of the fields reported by the provider since this session was opened.
    pub usage: agentor_model::TokenUsage,
    pub estimated_input_tokens: Option<u64>,
    pub actual_input_tokens: Option<u64>,
    /// Unavailable only if JSON estimation fails for a request sent without a known budget.
    pub estimate: Option<ContextInputEstimate>,
    /// Previous turns retained, possibly with abbreviated tool observations.
    pub included_history_turns: usize,
    /// Previous turns reduced to their mission and any installed summary.
    pub omitted_history_turns: usize,
    /// Omitted turns represented by the installed summary in this request.
    pub summarized_history_turns: usize,
    /// Output cap passed to the provider, even when the model window is unknown.
    pub max_output_tokens: Option<u32>,
    /// `None` means the model window is unknown and no history is trimmed by the budget.
    pub budget: Option<ContextReportBudget>,
}

/// Byte diagnostics are independent of model token estimates.
/// Each part is encoded separately, so these sizes do not equal the provider payload size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextInputEstimate {
    /// The request envelope (including instructions, tools, active goal and installed summary)
    /// plus the active turn.
    pub required_json_bytes: u64,
    /// Sum of the encoded lengths of the selected previous turns, one JSON array per turn.
    pub selected_history_json_bytes: u64,
    /// Estimated additional bytes from optional turn context.
    pub optional_context_json_bytes: u64,
}

/// Configured token limits used for selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextReportBudget {
    pub window_tokens: u64,
    pub response_reserve_tokens: u64,
    pub protocol_reserve_tokens: u64,
    pub available_input_tokens: u64,
}

#[derive(Debug, Error)]
pub enum RequestBudgetError {
    #[error("cannot estimate request size")]
    Encoding,
    #[error(transparent)]
    Budget(#[from] BudgetError),
}

/// Validates an already assembled standalone request without calling a provider.
/// All messages are required. The request's output cap is used as supplied;
/// an absent cap reserves zero output tokens. An unknown window skips validation.
/// The request remains unchanged on success or error.
pub fn validate_request_budget(
    request: &mut ModelRequest,
    window: Option<NonZeroU32>,
) -> Result<(), RequestBudgetError> {
    let Some(window) = window else {
        return Ok(());
    };
    let budget = model_budget(window, request.generation.max_output_tokens);
    // Count the envelope and turn separately, as the session does, without cloning the request.
    let messages = mem::take(&mut request.messages);
    let cost = Counter::new(&request.model).required(request, &messages);
    request.messages = messages;
    budget.select(
        RequiredContext {
            instructions: request.instructions.as_deref().unwrap_or_default(),
            current_goal: "",
            input_tokens: cost.map_err(|_| RequestBudgetError::Encoding)?,
        },
        &[],
    )?;
    Ok(())
}

pub(super) fn model_budget(window: NonZeroU32, max_output_tokens: Option<u32>) -> ContextBudget {
    let window = u64::from(window.get());
    let response_reserve = u64::from(max_output_tokens.unwrap_or_default());
    ContextBudget {
        window,
        response_reserve,
        protocol_reserve: window.saturating_sub(response_reserve) / 16,
    }
}

/// Keep room for a useful completion without pinning the entire advertised
/// maximum. Standalone requests still validate their exact requested cap.
pub(super) fn session_budget(window: NonZeroU32, output: Option<u32>) -> ContextBudget {
    let reserve = output.map(|n| n.min(8192).min(window.get() / 4));
    model_budget(window, reserve)
}

pub(super) fn build_request(
    full: &ModelRequest,
    goal: Option<&Goal>,
    budget: Option<ContextBudget>,
    summary: Option<&InstalledSummary>,
    turn_context: Option<&TurnContextSource>,
) -> Result<(ModelRequest, ContextReport), SessionError> {
    let (mut request, current_goal) = request_envelope(full, goal, summary, true);
    let (covered_messages, summarized_history_turns) = summary.map_or((0, 0), |summary| {
        (summary.covered_messages, summary.snapshot.covered_turns)
    });
    let tail = &full.messages[covered_messages..];
    let (history, current) = tail.split_at(last_turn_start(tail));
    let max_output_tokens = request.generation.max_output_tokens;

    let Some(budget) = budget else {
        let required = required_cost(&request, current);
        request.messages.extend_from_slice(history);
        let optional_context_json_bytes = include_optional_context(
            &mut request,
            current,
            turn_context,
            goal,
            OPTIONAL_CONTEXT_LIMIT,
        );
        // Diagnostics must not introduce validation or encoding errors on this path.
        let estimate = required
            .and_then(|required_json_bytes| {
                let selected_history_json_bytes = turns(history).try_fold(0_u64, |sum, turn| {
                    Ok::<_, serde_json::Error>(sum.saturating_add(message_cost(turn)?))
                })?;
                Ok(ContextInputEstimate {
                    required_json_bytes,
                    selected_history_json_bytes,
                    optional_context_json_bytes,
                })
            })
            .ok();
        request.messages.extend_from_slice(current);
        return Ok((
            request,
            ContextReport {
                breakdown: None,
                idle: std::time::Duration::ZERO,
                retry: None,
                usage: Default::default(),
                estimated_input_tokens: None,
                actual_input_tokens: None,
                estimate,
                included_history_turns: turns(history).count(),
                omitted_history_turns: summarized_history_turns,
                summarized_history_turns,
                max_output_tokens,
                budget: None,
            },
        ));
    };

    let available_input_tokens = budget
        .window
        .checked_sub(budget.response_reserve)
        .and_then(|left| left.checked_sub(budget.protocol_reserve))
        .ok_or(BudgetError::ReservesExceedWindow)?;
    let counter = Counter::new(&request.model);
    if summary.is_some() && counter.required(&request, current)? > available_input_tokens {
        request = request_envelope(full, goal, summary, false).0;
    }
    // Reduce observations across the entire unsummarized conversation before
    // dropping a turn. The journal and compaction candidate always use originals.
    let (projection, _) = counter.fit(&request, tail, available_input_tokens)?;
    let (history, current) = projection.split_at(history.len());
    let history = turns(history)
        .map(|turn| Ok(HistoryGroup::new(turn, counter.messages(turn)?)?))
        .collect::<Result<Vec<_>, SessionError>>()?;
    // Preserve exact human input from omitted turns only when it fits alongside
    // the current turn. The original prefix remains available to compaction.
    let mut omitted = 0;
    let selected = loop {
        let selected = budget.select(
            RequiredContext {
                instructions: full.instructions.as_deref().unwrap_or_default(),
                current_goal: current_goal.as_deref().unwrap_or_default(),
                input_tokens: counter.required(&request, current)?,
            },
            &history[omitted..],
        )?;
        if selected.omitted_prefix_groups == 0 {
            break selected;
        }
        let end = omitted + selected.omitted_prefix_groups;
        for group in &history[omitted..end] {
            let before = request.messages.len();
            retain_mission(&mut request.messages, group.messages());
            if counter.required(&request, current)? > available_input_tokens {
                request.messages.truncate(before);
            }
        }
        omitted = end;
    };
    let required_json_bytes = required_cost(&request, current)?;
    let selected_history_json_bytes = selected.history.iter().try_fold(0u64, |sum, group| {
        message_cost(group.messages()).map(|bytes| sum.saturating_add(bytes))
    })?;
    request.messages.extend(
        selected
            .history
            .iter()
            .flat_map(|group| group.messages())
            .cloned(),
    );
    let before = request.messages.len();
    let optional_context_json_bytes = include_optional_context(
        &mut request,
        current,
        turn_context,
        goal,
        (available_input_tokens - selected.input_tokens).min(OPTIONAL_CONTEXT_LIMIT),
    );
    let optional_tokens = request.messages[before..]
        .iter()
        .try_fold(0u64, |sum, message| {
            counter
                .messages(std::slice::from_ref(message))
                .map(|tokens| sum.saturating_add(tokens))
        })?;
    request.messages.extend_from_slice(current);
    let used = selected.input_tokens + optional_tokens;
    let remaining = budget
        .window
        .saturating_sub(budget.protocol_reserve)
        .saturating_sub(used);
    let max_output_tokens = max_output_tokens.map(|limit| u64::from(limit).min(remaining) as u32);
    request.generation.max_output_tokens = max_output_tokens;
    Ok((
        request,
        ContextReport {
            breakdown: None,
            idle: std::time::Duration::ZERO,
            retry: None,
            usage: Default::default(),
            estimated_input_tokens: Some(used),
            actual_input_tokens: None,
            estimate: Some(ContextInputEstimate {
                required_json_bytes,
                selected_history_json_bytes,
                optional_context_json_bytes,
            }),
            included_history_turns: selected.history.len(),
            omitted_history_turns: summarized_history_turns + omitted,
            summarized_history_turns,
            max_output_tokens,
            budget: Some(ContextReportBudget {
                window_tokens: budget.window,
                response_reserve_tokens: budget.response_reserve,
                protocol_reserve_tokens: budget.protocol_reserve,
                available_input_tokens,
            }),
        },
    ))
}

/// Preserve authority and ordering: tool answers remain paired with their
/// question, never promoted to user instructions or orphaned in the wire format.
fn retain_mission(out: &mut Vec<Message>, messages: &[Message]) {
    let mut questions = Vec::new();
    for message in messages {
        match message {
            Message::User { .. } | Message::UserMedia { .. } | Message::Steering { .. } => {
                out.push(message.clone())
            }
            Message::Assistant(a) => {
                questions = a
                    .tool_calls
                    .iter()
                    .filter(|c| c.name == "question")
                    .collect();
                if !questions.is_empty() {
                    out.push(Message::Assistant(AssistantMessage {
                        content: None,
                        tool_calls: questions.iter().copied().cloned().collect(),
                    }));
                }
            }
            Message::Tool(result) if questions.iter().any(|q| q.id == result.tool_call_id) => {
                out.push(message.clone())
            }
            _ => {}
        }
    }
}

fn include_optional_context(
    request: &mut ModelRequest,
    current: &[Message],
    source: Option<&TurnContextSource>,
    goal: Option<&Goal>,
    mut remaining: u64,
) -> u64 {
    let Some((source, Message::User { content } | Message::UserMedia { content, .. })) =
        source.zip(current.first())
    else {
        return 0;
    };
    if remaining == 0 {
        return 0;
    }
    let available = remaining;
    let query;
    let query = if let Some(goal) = goal.filter(|goal| goal.status() == GoalStatus::Active) {
        query = format!(
            "{content}\n{}\n{}",
            goal.spec().outcome,
            goal.spec().constraints.join("\n")
        );
        query.as_str()
    } else {
        content.as_str()
    };
    let mut offered = 0;
    let mut included = 0;
    for content in source(query) {
        offered += 1;
        // Retrieved data does not have system or user authority.
        let message = Message::Assistant(AssistantMessage {
            content: Some(content),
            tool_calls: Vec::new(),
        });
        // Encoding one message as an array also covers the comma added to
        // the envelope when it already has messages.
        let Ok(bytes) = message_cost(std::slice::from_ref(&message)) else {
            continue;
        };
        if let Some(after_message) = remaining.checked_sub(bytes) {
            request.messages.push(message);
            remaining = after_message;
            included += 1;
        }
    }
    tracing::debug!(
        event = "optional_context_budget",
        offered,
        included,
        available_bytes = available,
        included_bytes = available - remaining
    );
    available - remaining
}

pub(super) fn validate_compaction_budget(
    full: &ModelRequest,
    goal: Option<&Goal>,
    budget: ContextBudget,
    summary: &InstalledSummary,
    current: &[Message],
    retained_history: &[HistoryGroup<'_>],
) -> Result<(), SessionError> {
    let (envelope, current_goal) = request_envelope(full, goal, Some(summary), false);
    let counter = Counter::new(&envelope.model);
    let input_tokens =
        retained_history
            .iter()
            .try_fold(counter.required(&envelope, current)?, |sum, group| {
                Ok::<_, serde_json::Error>(sum.saturating_add(counter.messages(group.messages())?))
            })?;
    match budget.select(
        RequiredContext {
            instructions: envelope.instructions.as_deref().unwrap_or_default(),
            current_goal: current_goal.as_deref().unwrap_or_default(),
            input_tokens,
        },
        &[],
    ) {
        Ok(_) => Ok(()),
        Err(BudgetError::RequiredContextTooLarge {
            required,
            available,
        }) => Err(SessionError::CompactionSummaryTooLarge {
            required_tokens: required,
            available_input_tokens: available,
        }),
        Err(error) => Err(error.into()),
    }
}

fn request_envelope(
    full: &ModelRequest,
    goal: Option<&Goal>,
    summary: Option<&InstalledSummary>,
    verbatim_overlap: bool,
) -> (ModelRequest, Option<String>) {
    let goal = goal.filter(|goal| goal.status() == GoalStatus::Active);
    let current_goal = goal.map(|goal| {
        let snapshot = goal.snapshot();
        let mut details = serde_json::json!({
            "id": snapshot.id,
            "revision": snapshot.revision,
            "outcome": snapshot.spec.outcome,
            "constraints": snapshot.spec.constraints,
        });
        if !snapshot.progress.is_empty() {
            details["progress"] = serde_json::json!(
                snapshot
                    .progress
                    .iter()
                    .map(|item| (item.criterion_id, item.status))
                    .collect::<Vec<_>>()
            );
        }
        if !snapshot.plan_progress.is_empty() {
            details["plan_progress"] = serde_json::json!(
                snapshot
                    .plan_progress
                    .iter()
                    .map(|item| (item.criterion_id, item.status))
                    .collect::<Vec<_>>()
            );
        }
        if snapshot.acceptance() != &snapshot.spec {
            details["acceptance"] = serde_json::json!(snapshot.acceptance());
        }
        if let Some(verification) = snapshot.verification {
            details["verification_passed"] = serde_json::json!(verification.passed);
        }
        format!("Current user goal:\n{details}")
    });
    let mut request = ModelRequest {
        images: Default::default(),
        model: full.model.clone(),
        instructions: full.instructions.clone(),
        messages: current_goal
            .iter()
            .map(|content| Message::System {
                content: content.clone(),
            })
            .collect(),
        tools: full.tools.clone(),
        generation: full.generation,
    };
    if let Some(summary) = summary {
        if verbatim_overlap {
            retain_mission(
                &mut request.messages,
                &full.messages[summary.verbatim_start..summary.covered_messages],
            );
        }
        request.messages.push(summary.message());
    }
    (request, current_goal)
}

fn required_cost(envelope: &ModelRequest, current: &[Message]) -> Result<u64, serde_json::Error> {
    let envelope_bytes = serde_json::to_vec(envelope)?.len() as u64;
    Ok(envelope_bytes.saturating_add(message_cost(current)?))
}

fn message_cost(messages: &[Message]) -> Result<u64, serde_json::Error> {
    Ok(serde_json::to_vec(messages)?.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GoalId, GoalSpec};
    use agentor_model::GenerationOptions;

    #[test]
    fn optional_turn_context_uses_only_space_left_by_the_goal_and_current_turn() {
        let full = ModelRequest {
            images: Default::default(),
            model: "fixture".into(),
            instructions: Some("Required instructions".into()),
            messages: vec![Message::User {
                content: "Current user request".into(),
            }],
            tools: vec![],
            generation: GenerationOptions::default(),
        };
        let goal = Goal::new(
            GoalId(1),
            GoalSpec {
                outcome: "Active goal".into(),
                constraints: Vec::new(),
            },
        );
        let source = |query: &str| {
            assert_eq!(
                query.lines().collect::<Vec<_>>(),
                ["Current user request", "Active goal"]
            );
            vec!["large option".repeat(100), "small option".into()]
        };
        let (required, report) = build_request(&full, Some(&goal), None, None, None).unwrap();
        let required_json_bytes = report.estimate.unwrap().required_json_bytes;
        let mut budget = ContextBudget {
            window: required_json_bytes,
            response_reserve: 0,
            protocol_reserve: 0,
        };
        let (without_space, report) =
            build_request(&full, Some(&goal), Some(budget), None, Some(&source)).unwrap();
        assert!(without_space == required);
        assert_eq!(report.estimate.unwrap().optional_context_json_bytes, 0);

        budget.window += 128;
        let (with_space, report) =
            build_request(&full, Some(&goal), Some(budget), None, Some(&source)).unwrap();
        assert!(with_space.messages[0] == required.messages[0]);
        assert!(
            matches!(&with_space.messages[1], Message::Assistant(message) if message.content.as_deref() == Some("small option"))
        );
        assert!(with_space.messages[2] == full.messages[0]);
        assert!(report.estimate.unwrap().optional_context_json_bytes > 0);
    }

    #[test]
    fn standalone_preflight_matches_session_at_the_input_budget_boundary() {
        let full = ModelRequest {
            images: Default::default(),
            model: "fixture".into(),
            instructions: Some("test instructions".into()),
            messages: vec![Message::User {
                content: "\"escaped\"\n".repeat(100),
            }],
            tools: vec![],
            generation: GenerationOptions {
                max_output_tokens: Some(64),
                ..GenerationOptions::default()
            },
        };
        let mut standalone = full.clone();

        // The 1479 JSON bytes plus response and protocol reserves exactly fill 1641 tokens.
        for (window, fits) in [(1640, false), (1641, true)] {
            let window = NonZeroU32::new(window).unwrap();
            let budget = model_budget(window, full.generation.max_output_tokens);
            assert_eq!(
                build_request(&full, None, Some(budget), None, None).is_ok(),
                fits
            );
            assert_eq!(
                validate_request_budget(&mut standalone, Some(window)).is_ok(),
                fits
            );
            assert!(standalone == full);
        }
    }

    #[test]
    fn removes_only_old_turns_without_changing_the_full_request() {
        let full = ModelRequest {
            images: Default::default(),
            model: "fixture".into(),
            instructions: Some("Keep these instructions".into()),
            messages: vec![
                Message::User {
                    content: "a".repeat(1000),
                },
                Message::Assistant(AssistantMessage {
                    content: Some("old".into()),
                    tool_calls: vec![],
                }),
                Message::User {
                    content: "current request".into(),
                },
            ],
            tools: vec![],
            generation: GenerationOptions::default(),
        };
        let budget = ContextBudget {
            window: 512,
            response_reserve: 64,
            protocol_reserve: 32,
        };
        let (request, report) = build_request(&full, None, Some(budget), None, None).unwrap();
        assert_eq!(report.omitted_history_turns, 1);
        assert!(request.messages == full.messages[2..]);
        assert_eq!(full.messages.len(), 3);
        assert!(matches!(
            build_request(
                &full,
                None,
                Some(ContextBudget {
                    window: 96,
                    ..budget
                }),
                None,
                None,
            ),
            Err(SessionError::Context(_))
        ));
    }
}
