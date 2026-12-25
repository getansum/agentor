use std::{borrow::Cow, mem, num::NonZeroU32};

use agentor_context::{BudgetError, ContextBudget, HistoryGroup, RequiredContext};
use agentor_model::{AssistantMessage, Message, ModelRequest};
use agentor_protocol::ContextPolicy;
use thiserror::Error;

use crate::{Goal, GoalStatus};

use super::{SessionError, compaction::InstalledSummary, last_turn_start, turns};
pub(super) mod attribution;
mod input;
mod pins;
mod plan;
mod scale;
use input::Counter;
pub(super) use input::Reduction;
pub(super) use pins::Pins;
pub(super) use plan::{CompactionPoint, compaction_point, share};
pub(super) use scale::InputScale;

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
    /// Messages represented by the installed summary. Grows without a new turn when the
    /// summary covers completed steps of the active one.
    pub summarized_messages: usize,
    /// Automatic summarization was attempted in this turn but did not cover the omitted history.
    pub automatic_summary_failed: bool,
    /// Output cap passed to the provider, even when the model window is unknown.
    pub max_output_tokens: Option<u32>,
    /// `None` means the model window is unknown and no history is trimmed by the budget.
    pub budget: Option<ContextReportBudget>,
}

impl ContextReport {
    /// Previous turns omitted without an installed summary, even if their user messages fit.
    pub fn unsummarized_history_turns(&self) -> usize {
        self.omitted_history_turns
            .saturating_sub(self.summarized_history_turns)
    }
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
        max_input: None,
    }
}

/// Keep room for a useful completion without pinning the entire advertised
/// maximum. Standalone requests still validate their exact requested cap.
pub(super) fn session_budget(window: NonZeroU32, output: Option<u32>) -> ContextBudget {
    let reserve = output.map(|n| n.min(8192).min(window.get() / 4));
    model_budget(window, reserve)
}

/// Everything one request is assembled from.
#[derive(Clone, Copy)]
pub(super) struct Source<'a> {
    pub full: &'a ModelRequest,
    pub goal: Option<&'a Goal>,
    pub budget: Option<ContextBudget>,
    pub policy: ContextPolicy,
    pub summary: Option<&'a InstalledSummary>,
    /// Optional reference text for the active turn.
    pub notes: &'a [String],
    /// Place the goal after completed turns, for providers that accept a system message there.
    pub late_goal: bool,
    /// Notes on live state delivered with earlier messages and the last one.
    pub pins: &'a Pins,
    /// Start of the active turn in the full history; the last user message when absent.
    pub turn_start: Option<usize>,
    /// Tokens of provider state replayed with each message of the full history.
    pub replay: &'a [u64],
}

/// The unsummarized conversation as it would be sent if nothing were omitted.
struct Projection<'a> {
    counter: Counter,
    messages: Cow<'a, [Message]>,
    /// Where the active turn starts in `messages`.
    active: usize,
    /// Estimated input of the whole request, without optional notes.
    cost: u64,
}

impl<'a> Source<'a> {
    fn covered(&self) -> usize {
        self.summary.map_or(0, |summary| summary.covered_messages)
    }

    fn active_start(&self) -> usize {
        self.turn_start
            .unwrap_or_else(|| last_turn_start(&self.full.messages))
    }

    /// User input of the active turn whose steps are already summarized. It stays
    /// verbatim: a paraphrase must not replace the request being worked on.
    pub(super) fn mission(&self) -> Vec<Message> {
        let mut mission = Vec::new();
        if let Some(summarized) = self.full.messages.get(self.active_start()..self.covered()) {
            retain_mission(&mut mission, summarized);
        }
        mission
    }

    fn replayed(&self, messages: std::ops::Range<usize>) -> u64 {
        let end = messages.end.min(self.replay.len());
        self.replay
            .get(messages.start..end)
            .map_or(0, |tokens| tokens.iter().sum())
    }

    /// `envelope` is everything required except the active turn.
    fn fit(
        &self,
        envelope: &ModelRequest,
        available: u64,
        reduction: &mut Reduction,
    ) -> Result<Projection<'a>, SessionError> {
        let counter = Counter::new(&self.full.model);
        let covered = self.covered();
        let active = self.active_start().saturating_sub(covered);
        let (mut messages, cost) = counter.fit(
            envelope,
            &self.full.messages[covered..],
            input::Space {
                available,
                reduce_at: self.policy.reduce_at,
                fixed: counter
                    .messages(&self.mission())?
                    .saturating_add(counter.count(&self.pins.since(covered))?),
                replay: self.replay.get(covered..).unwrap_or_default(),
            },
            active,
            covered,
            reduction,
        )?;
        self.pins.apply(&mut messages, covered);
        Ok(Projection {
            counter,
            messages,
            active,
            cost,
        })
    }

    fn project(
        &self,
        available: u64,
        reduction: &mut Reduction,
    ) -> Result<Projection<'a>, SessionError> {
        let (envelope, _) = request_envelope(self, false);
        self.fit(&envelope, available, reduction)
    }
}

#[cfg(test)]
pub(super) fn build_request(
    full: &ModelRequest,
    goal: Option<&Goal>,
    budget: Option<ContextBudget>,
    summary: Option<&InstalledSummary>,
    notes: &[String],
) -> Result<(ModelRequest, ContextReport), SessionError> {
    build_projected_request(
        &Source {
            full,
            goal,
            budget,
            policy: ContextPolicy::default(),
            summary,
            notes,
            late_goal: false,
            pins: &Pins::default(),
            turn_start: None,
            replay: &[],
        },
        &mut Reduction::default(),
    )
}

/// `reduction` carries the reduced results of earlier requests and is updated when
/// this request had to reduce more.
pub(super) fn build_projected_request(
    source: &Source<'_>,
    reduction: &mut Reduction,
) -> Result<(ModelRequest, ContextReport), SessionError> {
    let Source {
        full,
        budget,
        summary,
        notes,
        late_goal,
        ..
    } = *source;
    let (mut request, current_goal) = request_envelope(source, true);
    // Count the goal as required before selecting history, then move only it, not
    // the summary or any dialogue messages.
    let place_goal = |request: &mut ModelRequest| {
        if late_goal && current_goal.is_some() {
            let goal = request.messages.remove(0);
            request.messages.push(goal);
        }
    };
    let covered_messages = source.covered();
    let summarized_history_turns = summary.map_or(0, |summary| summary.covered_turns);
    let tail = &full.messages[covered_messages..];
    let active = source.active_start().saturating_sub(covered_messages);
    let mission = source.mission();
    let max_output_tokens = request.generation.max_output_tokens;

    let Some(budget) = budget else {
        let mut view = input::presentation::project(tail, tail.into());
        source.pins.apply(&mut view, covered_messages);
        let (history, current) = view.split_at(active);
        let current = &with_mission(&mission, current)[..];
        let required = required_cost(&request, current);
        request.messages.extend_from_slice(history);
        place_goal(&mut request);
        let optional_context_json_bytes =
            include_optional_context(&mut request, notes, OPTIONAL_CONTEXT_LIMIT);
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
                summarized_messages: covered_messages,
                automatic_summary_failed: false,
                max_output_tokens,
                budget: None,
            },
        ));
    };

    let available_input_tokens = budget.available_input()?;
    let active_replay = source.replayed(covered_messages + active..full.messages.len());
    if summary.is_some() {
        let counter = Counter::new(&request.model);
        let current = &tail[active..];
        let mut view = input::presentation::project(current, current.into());
        source.pins.apply(&mut view, covered_messages + active);
        let required = counter
            .required(&request, &with_mission(&mission, &view))?
            .saturating_add(active_replay);
        if required > available_input_tokens {
            request = request_envelope(source, false).0;
        }
    }
    // Reduce observations across the entire unsummarized conversation before
    // dropping a turn. The journal and compaction candidate always use originals.
    let Projection {
        counter, messages, ..
    } = source.fit(&request, available_input_tokens, reduction)?;
    let (history, current) = messages.split_at(active);
    let current = &with_mission(&mission, current)[..];
    let required = |request: &ModelRequest| -> serde_json::Result<u64> {
        Ok(counter
            .required(request, current)?
            .saturating_add(active_replay))
    };
    let mut start = covered_messages;
    let history = turns(history)
        .map(|turn| {
            let end = start + turn.len();
            let tokens = counter
                .messages(turn)?
                .saturating_add(source.replayed(start..end));
            start = end;
            Ok(HistoryGroup::new(turn, tokens)?)
        })
        .collect::<Result<Vec<_>, SessionError>>()?;
    // Preserve exact human input from omitted turns only when it fits alongside
    // the current turn. The original prefix remains available to compaction.
    let mut omitted = 0;
    let selected = loop {
        let selected = budget.select(
            RequiredContext {
                instructions: full.instructions.as_deref().unwrap_or_default(),
                current_goal: current_goal.as_deref().unwrap_or_default(),
                input_tokens: required(&request)?,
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
            if required(&request)? > available_input_tokens {
                request.messages.truncate(before);
            }
        }
        omitted = end;
    };
    // Warn without displacing already selected history or exact user input.
    let notice = Message::System {
        content: "Earlier turns omitted without a summary. Verify missing details before relying on them.".into(),
    };
    let notice_tokens = counter.messages(std::slice::from_ref(&notice))?;
    let show_notice =
        omitted > 0 && notice_tokens <= available_input_tokens - selected.input_tokens;
    let notice_index = if late_goal {
        request.messages.len()
    } else {
        usize::from(current_goal.is_some())
    };
    if show_notice {
        request.messages.insert(notice_index, notice);
    }
    let required_json_bytes = required_cost(&request, current)?;
    let required_tokens = selected.input_tokens + if show_notice { notice_tokens } else { 0 };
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
    if show_notice && late_goal {
        let notice = request.messages.remove(notice_index);
        place_goal(&mut request);
        request.messages.push(notice);
    } else {
        place_goal(&mut request);
    }
    let before = request.messages.len();
    let optional_context_json_bytes = include_optional_context(
        &mut request,
        notes,
        (available_input_tokens - required_tokens).min(OPTIONAL_CONTEXT_LIMIT),
    );
    let optional_tokens = request.messages[before..]
        .iter()
        .try_fold(0u64, |sum, message| {
            counter
                .messages(std::slice::from_ref(message))
                .map(|tokens| sum.saturating_add(tokens))
        })?;
    request.messages.extend_from_slice(current);
    let used = required_tokens + optional_tokens;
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
            summarized_messages: covered_messages,
            automatic_summary_failed: false,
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
                if questions.len() == a.tool_calls.len() && !questions.is_empty() {
                    // Unchanged, so that its provider state still belongs to it.
                    out.push(message.clone());
                } else if !questions.is_empty() {
                    out.push(Message::Assistant(AssistantMessage {
                        content: None,
                        tool_calls: questions.iter().copied().cloned().collect(),
                        continuation: None,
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

/// The text optional context is retrieved for: the user message of the active turn
/// with the active goal. `None` when the turn has no user message.
pub(super) fn retrieval_query(current: &[Message], goal: Option<&Goal>) -> Option<String> {
    let Some(Message::User { content } | Message::UserMedia { content, .. }) = current.first()
    else {
        return None;
    };
    Some(
        match goal.filter(|goal| goal.status() == GoalStatus::Active) {
            Some(goal) => format!(
                "{content}\n{}\n{}",
                goal.spec().outcome,
                goal.spec().constraints.join("\n")
            ),
            None => content.clone(),
        },
    )
}

fn include_optional_context(
    request: &mut ModelRequest,
    notes: &[String],
    mut remaining: u64,
) -> u64 {
    if notes.is_empty() || remaining == 0 {
        return 0;
    }
    let available = remaining;
    let mut offered = 0;
    let mut included = 0;
    for content in notes.iter().cloned() {
        offered += 1;
        // Retrieved data does not have system or user authority.
        let message = Message::Assistant(AssistantMessage {
            content: Some(content),
            tool_calls: Vec::new(),
            continuation: None,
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
    agentor_diagnostics::debug!(
        event = "optional_context_budget",
        offered,
        included,
        available_bytes = available,
        included_bytes = available - remaining
    );
    available - remaining
}

pub(super) fn is_too_large<T>(result: &Result<T, SessionError>) -> bool {
    matches!(
        result,
        Err(SessionError::Context(
            BudgetError::RequiredContextTooLarge { .. }
        ))
    )
}

/// Whether an assembled request leaves so little room that a summary may be due.
pub(super) fn under_pressure(
    result: &Result<(ModelRequest, ContextReport), SessionError>,
    policy: ContextPolicy,
) -> bool {
    match result {
        Ok((_, report)) => {
            report.unsummarized_history_turns() > 0
                || report
                    .estimated_input_tokens
                    .zip(report.budget)
                    .is_some_and(|(used, budget)| {
                        used > share(budget.available_input_tokens, policy.compact_at)
                    })
        }
        Err(_) => is_too_large(result),
    }
}

/// Checks that a proposed summary can be used in the request assembled from `source`.
/// `keep_history` also requires every turn after the summary to fit, so that a longer
/// summary cannot displace turns the request would otherwise include.
pub(super) fn validate_compaction(
    source: &Source<'_>,
    reduction: &Reduction,
    keep_history: bool,
) -> Result<(), SessionError> {
    let Some(budget) = source.budget else {
        return Ok(());
    };
    let too_large = |required_tokens, available_input_tokens| {
        Err(SessionError::CompactionSummaryTooLarge {
            required_tokens,
            available_input_tokens,
        })
    };
    match build_projected_request(source, &mut reduction.clone()) {
        Ok((_, report)) if keep_history && report.unsummarized_history_turns() > 0 => {
            let available = budget.available_input()?;
            let cost = source.project(available, &mut reduction.clone())?.cost;
            too_large(cost, available)
        }
        Ok(_) => Ok(()),
        Err(SessionError::Context(BudgetError::RequiredContextTooLarge {
            required,
            available,
        })) => too_large(required, available),
        Err(error) => Err(error),
    }
}

/// The part of the active goal that changes as work proceeds. It travels with the
/// request status, so that progress does not move the definition of the goal.
/// Tells the model how to treat messages the user sent while it was working. The note is
/// part of the last of adjacent messages in every request: one that moved along with the
/// conversation would announce the same guidance again and rewrite the end of every
/// cached request.
pub(super) fn explain_guidance(request: &mut Cow<'_, ModelRequest>) {
    let is_guidance = |message: &Message| matches!(message, Message::Steering { .. });
    let messages = &request.messages;
    let last_of_group: Vec<_> = (0..messages.len())
        .filter(|&at| is_guidance(&messages[at]) && !messages.get(at + 1).is_some_and(is_guidance))
        .collect();
    for at in last_of_group {
        if let Message::Steering { content, .. } = &mut request.to_mut().messages[at] {
            pins::append(
                content,
                "The user sent the message above while you were working. Apply it once, keep compatible requirements and completed work, and briefly explain a significant change of direction. Answer questions and continue unless asked to stop.",
            );
        }
    }
}

pub(super) fn goal_status(goal: Option<&Goal>) -> Option<String> {
    let goal = goal.filter(|goal| goal.status() == GoalStatus::Active)?;
    let snapshot = goal.snapshot();
    let mut details = serde_json::json!({});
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
    if let Some(verification) = snapshot.verification {
        details["verification_passed"] = serde_json::json!(verification.passed);
    }
    let empty = details.as_object().is_some_and(serde_json::Map::is_empty);
    (!empty).then(|| format!("Current goal progress: {details}"))
}

/// The active turn with its already summarized user input in front.
fn with_mission<'a>(mission: &[Message], current: &'a [Message]) -> Cow<'a, [Message]> {
    if mission.is_empty() {
        current.into()
    } else {
        [mission, current].concat().into()
    }
}

fn request_envelope(source: &Source<'_>, verbatim_overlap: bool) -> (ModelRequest, Option<String>) {
    let full = source.full;
    let goal = source
        .goal
        .filter(|goal| goal.status() == GoalStatus::Active);
    let current_goal = goal.map(|goal| {
        let snapshot = goal.snapshot();
        let mut details = serde_json::json!({
            "id": snapshot.id,
            "revision": snapshot.revision,
            "outcome": snapshot.spec.outcome,
            "constraints": snapshot.spec.constraints,
        });
        if snapshot.acceptance() != &snapshot.spec {
            details["acceptance"] = serde_json::json!(snapshot.acceptance());
        }
        format!("Current user goal:\n{details}")
    });
    let mut request = ModelRequest {
        images: Default::default(),
        cache_key: full.cache_key.clone(),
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
    if let Some(summary) = source.summary {
        // The active turn keeps its own input next to its remaining steps.
        let end = summary.covered_messages.min(source.active_start());
        if verbatim_overlap && let Some(recent) = full.messages.get(summary.verbatim_start..end) {
            retain_mission(&mut request.messages, recent);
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
    fn changing_status_keeps_completed_history_and_counts_as_required() {
        let full = ModelRequest {
            cache_key: None,
            images: Default::default(),
            model: "fixture".into(),
            instructions: Some("Stable rules".into()),
            tools: vec![],
            generation: GenerationOptions::default(),
            messages: vec![
                Message::User {
                    content: "previous".into(),
                },
                Message::Assistant(agentor_model::AssistantMessage {
                    content: Some("done".into()),
                    tool_calls: vec![],
                    continuation: None,
                }),
                Message::User {
                    content: "current".into(),
                },
            ],
        };
        // The session appends the status after the active turn.
        let with_status = |team: &str| {
            let mut full = full.clone();
            full.messages.push(Message::System {
                content: team.into(),
            });
            full
        };
        let late = |full: &ModelRequest, goal: &Goal, budget| {
            build_projected_request(
                &Source {
                    full,
                    goal: Some(goal),
                    budget,
                    policy: ContextPolicy::default(),
                    summary: None,
                    notes: &[],
                    late_goal: true,
                    pins: &Pins::default(),
                    turn_start: None,
                    replay: &[],
                },
                &mut Reduction::default(),
            )
        };
        for budget in [
            None,
            Some(ContextBudget {
                window: 8192,
                response_reserve: 128,
                protocol_reserve: 32,
                max_input: None,
            }),
        ] {
            for (outcome, team) in [
                ("old", "Team inbox: 1 unread"),
                ("new", "Team inbox: 2 unread"),
            ] {
                let goal = Goal::new(
                    GoalId(1),
                    GoalSpec {
                        outcome: outcome.into(),
                        constraints: vec!["Keep logs".into()],
                    },
                );
                let (request, report) = late(&with_status(team), &goal, budget).unwrap();
                assert_eq!(request.instructions, full.instructions);
                assert!(request.messages[..2] == full.messages[..2]);
                assert!(
                    matches!(&request.messages[2], Message::System { content } if content.contains(outcome) && content.contains("Keep logs"))
                );
                assert!(
                    matches!(&request.messages[4], Message::System { content } if content == team)
                );
                assert!(request.messages[3] == full.messages[2]);
                let (plain, _) = build_request(&full, Some(&goal), budget, None, &[]).unwrap();
                assert!(matches!(&plain.messages[0], Message::System { .. }));
                let (without_team, bare) = late(&full, &goal, budget).unwrap();
                assert!(without_team.messages[..2] == full.messages[..2]);
                assert!(
                    report.estimate.unwrap().required_json_bytes
                        > bare.estimate.unwrap().required_json_bytes
                );
            }
        }
    }

    #[test]
    fn optional_turn_context_uses_only_space_left_by_the_goal_and_current_turn() {
        let full = ModelRequest {
            cache_key: None,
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
        let query = retrieval_query(&full.messages, Some(&goal)).unwrap();
        assert_eq!(
            query.lines().collect::<Vec<_>>(),
            ["Current user request", "Active goal"]
        );
        let notes = ["large option".repeat(100), "small option".into()];
        let (required, _) = build_request(&full, Some(&goal), None, None, &[]).unwrap();
        let mut envelope = required.clone();
        let current = envelope.messages.split_off(envelope.messages.len() - 1);
        let mut budget = ContextBudget {
            window: Counter::new(&required.model)
                .required(&envelope, &current)
                .unwrap(),
            response_reserve: 0,
            protocol_reserve: 0,
            max_input: None,
        };
        let (without_space, report) =
            build_request(&full, Some(&goal), Some(budget), None, &notes).unwrap();
        assert!(without_space == required);
        assert_eq!(report.estimate.unwrap().optional_context_json_bytes, 0);

        budget.window += 128;
        let (with_space, report) =
            build_request(&full, Some(&goal), Some(budget), None, &notes).unwrap();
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
            cache_key: None,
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

        let mut envelope = full.clone();
        let current = std::mem::take(&mut envelope.messages);
        let input = Counter::new(&full.model)
            .required(&envelope, &current)
            .unwrap();
        let boundary = (1..u32::MAX)
            .find(|&window| {
                let budget = model_budget(
                    NonZeroU32::new(window).unwrap(),
                    full.generation.max_output_tokens,
                );
                budget
                    .window
                    .saturating_sub(budget.response_reserve)
                    .saturating_sub(budget.protocol_reserve)
                    >= input
            })
            .unwrap();
        for (window, fits) in [(boundary - 1, false), (boundary, true)] {
            let window = NonZeroU32::new(window).unwrap();
            let budget = model_budget(window, full.generation.max_output_tokens);
            assert_eq!(
                build_request(&full, None, Some(budget), None, &[]).is_ok(),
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
            cache_key: None,
            images: Default::default(),
            model: "fixture".into(),
            instructions: Some("Keep these instructions".into()),
            messages: vec![
                Message::User {
                    content: "a".repeat(5000),
                },
                Message::Assistant(AssistantMessage {
                    content: Some("old".into()),
                    tool_calls: vec![],
                    continuation: None,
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
            max_input: None,
        };
        let (request, report) = build_request(&full, None, Some(budget), None, &[]).unwrap();
        assert_eq!(report.omitted_history_turns, 1);
        assert_eq!(report.unsummarized_history_turns(), 1);
        assert!(!report.automatic_summary_failed);
        assert!(
            matches!(&request.messages[0], Message::System { content } if content.contains("omitted without a summary"))
        );
        assert!(request.messages[1..] == full.messages[2..]);
        let (unbounded, report) = build_request(&full, None, None, None, &[]).unwrap();
        assert!(report.budget.is_none());
        assert_eq!(report.unsummarized_history_turns(), 0);
        assert!(!report.automatic_summary_failed);
        assert!(unbounded.messages == full.messages);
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
                &[],
            ),
            Err(SessionError::Context(_))
        ));
    }
}
