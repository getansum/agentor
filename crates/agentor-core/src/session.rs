use std::borrow::Cow;
use std::collections::{HashSet, VecDeque};
use std::io;
use std::num::NonZeroU32;
use std::sync::Arc;

use agentor_context::{HistoryGroup, HistoryGroupError};
use agentor_model::{
    CancellationToken, Continuation, FinishReason, GenerationOptions, Message, ModelError,
    ModelEvent, ModelProvider, ModelRequest, StreamExt, ToolCall, ToolDefinition, ToolResult,
};
use thiserror::Error;

use crate::Goal;

mod checkpoint;
mod compaction;
mod context;
mod environment;
mod projection;
mod status;

#[cfg(test)]
mod projection_tests;

pub use compaction::{CompactionCandidate, CompactionClearOutcome, CompactionSnapshot};
pub use context::{
    ContextInputEstimate, ContextReport, ContextReportBudget, RequestBudgetError,
    validate_request_budget,
};
pub use environment::EnvironmentFact;
pub use projection::{
    DialogueProjection, InterruptedTurn, ProjectionError, RestoredHistory, RestoredSession,
    SavedQuestion, project,
};

const MAX_SELECTED_TOOLS: usize = 12;
/// Discarded answers in a row before the turn pauses.
const MAX_REASONING_LOOPS: u8 = 2;
type LiveNotesSource = dyn Fn() -> Vec<String> + Send + Sync;
type ScopedInstructions = dyn Fn(&[Message]) -> io::Result<String> + Send + Sync;
type Summarizer = for<'a> fn(
    &'a dyn ModelProvider,
    &'a str,
    &'a CompactionCandidate,
    NonZeroU32,
    &'a CancellationToken,
)
    -> std::pin::Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>>;

#[cfg(test)]
mod tests;

/// Coordinator-visible work for one step. No worker-authored text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TeamWorkCounts {
    pub open: usize,
    pub assigned: usize,
    pub failed: usize,
    pub submitted: usize,
}

/// Owns the conversation and its current goal, and accepts tool results in call order.
pub struct Session {
    summarizer: Option<Summarizer>,
    /// In memory only: a restored session learns it again.
    input_scale: context::InputScale,
    context_policy: agentor_protocol::ContextPolicy,
    request: ModelRequest,
    /// State reported for the response being streamed; stored with its message once it completes.
    pending_continuation: Option<Arc<Continuation>>,
    project_start: usize,
    deferred_tools: Vec<ToolDefinition>,
    /// Discovered schemas, most recently selected first. They stay advertised for the
    /// life of the session: a changed tool list makes the provider re-read everything.
    selected_tools: VecDeque<String>,
    /// The order the selected schemas are sent in: append-only while they stay.
    selected_order: Vec<String>,
    goal: Option<Goal>,
    pending: VecDeque<ToolCall>,
    /// While a turn is active, the message count to retain if it is aborted.
    abort_boundary: Option<usize>,
    context_budget: Option<agentor_context::ContextBudget>,
    last_context_report: Option<ContextReport>,
    compaction: compaction::CompactionState,
    turn_context: Option<Box<context::TurnContextSource>>,
    scoped_instructions: Option<Box<ScopedInstructions>>,
    /// Why a turn without a user message runs. Sent for the whole turn.
    wakeup_notice: Option<String>,
    /// Sent until the model answers once.
    control_notice: Option<String>,
    /// Answers discarded in a row because their reasoning only repeated itself.
    reasoning_loops: u8,
    skill_context: String,
    turn_instructions: Option<String>,
    live_notes: Option<Box<LiveNotesSource>>,
    /// Optional context retrieved for the active turn, fixed until the next one.
    turn_notes: Option<Vec<String>>,
    /// Reduced results the model has already been shown.
    reduction: context::Reduction,
    pins: context::Pins,
    unread_messages: usize,
    pending_work: TeamWorkCounts,
    environment: environment::EnvironmentState,
    context_limit_observer: Option<Box<dyn Fn(NonZeroU32) + Send + Sync>>,
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("a turn is already active")]
    TurnActive,
    #[error("no turn is active")]
    NoTurn,
    #[error("the model is waiting for tool results")]
    PendingTools,
    #[error("the tool result does not match the next pending call")]
    UnexpectedResult,
    #[error("assignment remains active: {0}")]
    IncompleteAssignment(&'static str),
    #[error("turn paused: {0}")]
    NoProgress(&'static str),
    #[error("model stopped with an inconsistent response")]
    InvalidResponse,
    #[error("conversation is not waiting for the specified question")]
    InvalidQuestionCheckpoint,
    #[error("invalid saved conversation: {0}")]
    InvalidHistory(#[from] HistoryGroupError),
    #[error("compaction candidate is stale or belongs to another session")]
    StaleCompactionCandidate,
    #[error("compaction summary is empty")]
    EmptyCompactionSummary,
    #[error(
        "required context with the proposed compaction summary is estimated at {required_tokens} tokens, exceeding the input budget of {available_input_tokens} tokens"
    )]
    CompactionSummaryTooLarge {
        required_tokens: u64,
        available_input_tokens: u64,
    },
    #[error(transparent)]
    Compaction(#[from] agentor_context::CompactionError),
    #[error(transparent)]
    Context(#[from] agentor_context::BudgetError),
    #[error("cannot estimate request size: {0}")]
    ContextEncoding(#[from] serde_json::Error),
    #[error("could not load scoped instructions: {0}")]
    ScopedInstructions(#[source] io::Error),
    #[error(transparent)]
    Model(#[from] ModelError),
    /// A host could not save what the turn did; the turn cannot continue.
    #[error("{0}")]
    Persistence(String),
    #[error("could not deliver output: {0}")]
    Output(#[from] std::io::Error),
}

#[derive(Debug, PartialEq, Eq)]
pub enum SessionProgress {
    ToolsRequested,
    Finished(FinishReason),
    /// The reasoning only repeated itself and the answer was discarded. The history is
    /// unchanged; the next step asks the model again with a notice.
    ReasoningLooped,
}

impl Session {
    pub fn new(model: String, instructions: String, tools: Vec<ToolDefinition>) -> Self {
        Self {
            project_start: instructions.len(),
            request: ModelRequest {
                images: Default::default(),
                cache_key: cache_key(),
                model,
                instructions: Some(instructions),
                messages: Vec::new(),
                tools,
                generation: GenerationOptions::default(),
            },
            pending_continuation: None,
            goal: None,
            deferred_tools: Vec::new(),
            selected_tools: VecDeque::new(),
            selected_order: Vec::new(),
            pending: VecDeque::new(),
            abort_boundary: None,
            summarizer: None,
            input_scale: context::InputScale::default(),
            context_policy: Default::default(),
            context_budget: None,
            last_context_report: None,
            compaction: compaction::CompactionState::default(),
            turn_context: None,
            scoped_instructions: None,
            wakeup_notice: None,
            control_notice: None,
            reasoning_loops: 0,
            skill_context: String::new(),
            turn_instructions: None,
            live_notes: None,
            turn_notes: None,
            reduction: context::Reduction::default(),
            pins: context::Pins::default(),
            unread_messages: 0,
            pending_work: TeamWorkCounts::default(),
            environment: environment::EnvironmentState::default(),
            context_limit_observer: None,
        }
    }

    /// Mark a trailing project block for diagnostics only. Ignore invalid UTF-8 offsets.
    pub fn with_project_instruction_start(mut self, offset: usize) -> Self {
        if self
            .request
            .instructions
            .as_ref()
            .is_some_and(|s| s.is_char_boundary(offset))
        {
            self.project_start = offset;
        }
        self
    }

    /// Installs a goal and returns the previous one, if any.
    /// Use [`Self::goal_mut`] to revise an installed goal through its revision checks.
    pub fn set_goal(&mut self, goal: Goal) -> Option<Goal> {
        self.goal.replace(goal)
    }

    /// Returns the installed goal, including when it is completed or cancelled.
    pub fn goal(&self) -> Option<&Goal> {
        self.goal.as_ref()
    }

    /// Allows the caller to revise the goal or change its status using the `Goal` API.
    /// Changes apply to the next model request, even if a turn is already active.
    pub fn goal_mut(&mut self) -> Option<&mut Goal> {
        self.goal.as_mut()
    }

    /// Returns the configured model identifier used by this session.
    pub fn model(&self) -> &str {
        &self.request.model
    }

    /// Sets the explicit effort for every inference request in this session.
    pub fn set_reasoning_effort(&mut self, effort: Option<agentor_protocol::ReasoningEffort>) {
        self.request.generation.reasoning_effort = effort;
    }

    /// Sets the sampling parameters of later requests. `None` leaves a parameter
    /// to the provider default.
    pub fn set_sampling(&mut self, temperature: Option<f32>, top_p: Option<f32>) {
        self.request.generation.temperature = temperature;
        self.request.generation.top_p = top_p;
    }

    /// Returns the configured context window, when known.
    pub fn model_context_window(&self) -> Option<NonZeroU32> {
        self.context_budget
            .and_then(|budget| u32::try_from(budget.window).ok())
            .and_then(NonZeroU32::new)
    }

    /// Replace the tool catalog between turns, keeping the conversation and its limits.
    pub fn replace_tools(&mut self, tools: Vec<ToolDefinition>) -> Result<(), SessionError> {
        self.replace_tool_catalog(tools, Vec::new())
    }

    /// Replaces the always-advertised and discoverable tool schemas together.
    /// A response already received keeps its pending calls; the host must
    /// authorize those calls against its current policy before executing them.
    pub fn replace_tool_catalog(
        &mut self,
        tools: Vec<ToolDefinition>,
        deferred: Vec<ToolDefinition>,
    ) -> Result<(), SessionError> {
        self.request.tools = tools;
        self.deferred_tools = deferred;
        self.retain_selected_tools();
        Ok(())
    }

    pub(crate) fn select_tools(&mut self, names: Vec<String>) {
        for name in &names {
            if !self.selected_order.contains(name) {
                self.selected_order.push(name.clone());
            }
        }
        for name in names.into_iter().rev() {
            if self.deferred_tools.iter().any(|tool| tool.name == name) {
                self.selected_tools.retain(|selected| *selected != name);
                self.selected_tools.push_front(name);
            }
        }
        self.selected_tools.truncate(MAX_SELECTED_TOOLS);
        self.selected_order
            .retain(|name| self.selected_tools.contains(name));
    }

    /// Keeps the discovered schemas the current catalog still offers.
    fn retain_selected_tools(&mut self) {
        let offered = |name: &String| self.deferred_tools.iter().any(|tool| tool.name == *name);
        self.selected_tools.retain(offered);
        self.selected_order.retain(offered);
    }

    /// Returns the configured model window, if known.
    pub fn context_window_tokens(&self) -> Option<u64> {
        self.context_budget.map(|budget| budget.window)
    }

    /// Report only explicit provider limits learned before any output was published.
    pub fn on_context_limit(&mut self, observer: impl Fn(NonZeroU32) + Send + Sync + 'static) {
        self.context_limit_observer = Some(Box::new(observer));
    }

    /// Sets model limits. Without a known window, no history is trimmed by the budget.
    pub fn with_model_limits(
        mut self,
        window: Option<NonZeroU32>,
        max_output_tokens: Option<NonZeroU32>,
    ) -> Self {
        let output_limit = max_output_tokens
            .or_else(|| window.and_then(|window| NonZeroU32::new(window.get() / 4)));
        self.request.generation.max_output_tokens = output_limit.map(NonZeroU32::get);
        self.context_budget = window.map(|window| {
            context::session_budget(window, self.request.generation.max_output_tokens)
        });
        self
    }

    /// Sets when old results are reduced and history is summarized. The thresholds need a
    /// limit: the model's window or the policy's own `max_input_tokens`.
    pub fn with_context_policy(mut self, policy: agentor_protocol::ContextPolicy) -> Self {
        self.context_policy = policy;
        self
    }

    /// The model limits narrowed by the context policy.
    fn input_budget(&self) -> Option<agentor_context::ContextBudget> {
        let max_input = self
            .context_policy
            .max_input_tokens
            .map(|max| max.get().into());
        let budget = match (self.context_budget, max_input) {
            (Some(budget), _) => budget,
            // An unknown window does not limit the answer.
            (None, Some(max)) => {
                let output = self
                    .request
                    .generation
                    .max_output_tokens
                    .unwrap_or_default();
                agentor_context::ContextBudget {
                    window: u64::from(output).saturating_add(max),
                    response_reserve: output.into(),
                    protocol_reserve: 0,
                    max_input,
                }
            }
            (None, None) => return None,
        };
        Some(agentor_context::ContextBudget {
            max_input,
            ..budget
        })
    }

    /// Estimated provider state replayed with each message of the history.
    fn replayed_tokens(&self) -> Vec<u64> {
        self.request
            .messages
            .iter()
            .map(|message| match message {
                Message::Assistant(message) => message
                    .continuation
                    .as_ref()
                    .map_or(0, |state| state.estimated_tokens(&self.request.model)),
                _ => 0,
            })
            .collect()
    }

    /// Returns diagnostics for the last request this session assembled for a provider.
    /// Later provider, stream or output errors (including cancellation) do not clear the
    /// report. An attempt that fails before assembling a request leaves it unchanged.
    /// The report is in memory only; restoring history does not reconstruct it.
    pub fn last_context_report(&self) -> Option<&ContextReport> {
        self.last_context_report.as_ref()
    }

    /// Attaches a source of optional context for the latest user message.
    /// It returns ranked reference text for assistant-role messages. The source is
    /// called once per turn, before its first provider request; it should perform a
    /// bounded lookup and return no items if unavailable. Its output is never saved
    /// in history.
    pub fn set_turn_context_source(
        &mut self,
        source: impl Fn(&str) -> Vec<String> + Send + Sync + 'static,
    ) {
        self.turn_context = Some(Box::new(source));
    }

    /// Attaches a source of live state, such as running processes. It is called
    /// before every provider request. Its bounded, host-authored notes follow the last
    /// message when they change, so they must not contain running counters. They are
    /// dropped if the request does not fit otherwise.
    pub fn set_live_notes_source(
        &mut self,
        source: impl Fn() -> Vec<String> + Send + Sync + 'static,
    ) {
        self.live_notes = Some(Box::new(source));
    }

    /// Installs a host-validated source of additional project instructions. It sees only
    /// the active turn, with all requested results submitted, and may return empty text.
    /// The instructions count toward the required request budget and are not journaled.
    pub fn set_scoped_instructions(
        &mut self,
        source: impl Fn(&[Message]) -> io::Result<String> + Send + Sync + 'static,
    ) {
        self.scoped_instructions = Some(Box::new(source));
    }

    /// The current turn, including host-produced tool results.
    pub fn active_turn_messages(&self) -> &[Message] {
        if self.abort_boundary.is_some() {
            &self.request.messages[self.active_turn_start()..]
        } else {
            &[]
        }
    }

    fn active_turn_start(&self) -> usize {
        last_turn_start(&self.request.messages)
    }

    /// Attach request-only skill discovery metadata, not conversation history.
    pub fn set_skill_context(&mut self, context: String) {
        self.skill_context = context;
    }

    /// Text the user activated for the active turn. Request-only: it is delivered
    /// with the user message of the turn and not saved in history.
    pub fn set_turn_instructions(&mut self, text: Option<String>) {
        self.turn_instructions = text;
    }

    /// Set a tool-free callback for completed turns displaced by a model step.
    pub fn set_summarizer(&mut self, summarizer: Summarizer) {
        self.summarizer = Some(summarizer);
    }

    /// A newly admitted prompt or a fully submitted tool batch is safe to
    /// journal without ending the active turn.
    pub fn history_for_save(&self) -> Result<&[Message], SessionError> {
        if self.abort_boundary.is_some()
            && (matches!(
                self.request.messages.last(),
                Some(Message::User { .. } | Message::UserMedia { .. } | Message::Steering { .. })
            ) || (self.pending.is_empty()
                && self.abort_boundary == Some(self.request.messages.len())
                && matches!(self.request.messages.last(), Some(Message::Tool(_)))))
        {
            return Ok(&self.request.messages);
        }
        self.history()
    }

    pub fn start_turn(&mut self, content: String) -> Result<(), SessionError> {
        self.start_with_images(content, Vec::new())
    }

    pub fn start_with_images(
        &mut self,
        content: String,
        images: Vec<agentor_model::ImageRef>,
    ) -> Result<(), SessionError> {
        self.begin_turn(None)?;
        self.request.messages.push(if images.is_empty() {
            Message::User { content }
        } else {
            Message::UserMedia { content, images }
        });
        Ok(())
    }

    /// Start a fresh turn from an idle session without attributing the wakeup
    /// to the user. The harness notice is request-only, not part of history.
    pub fn start_wakeup(&mut self, notice: String) -> Result<(), SessionError> {
        self.begin_turn(Some(notice))
    }

    fn begin_turn(&mut self, notice: Option<String>) -> Result<(), SessionError> {
        if self.abort_boundary.is_some() {
            return Err(SessionError::TurnActive);
        }
        self.abort_boundary = Some(self.request.messages.len());
        self.retry_failed_compaction();
        self.wakeup_notice = notice;
        self.control_notice = None;
        self.reasoning_loops = 0;
        self.turn_notes = None;
        Ok(())
    }

    /// Append user guidance only between complete tool batches. Like a completed
    /// batch, admitted guidance survives interruption of the next model step.
    pub fn steer(&mut self, content: String) -> Result<(), SessionError> {
        self.steer_with_images(content, Vec::new())
    }

    /// Like [`Self::steer`], with durable project image references.
    pub fn steer_with_images(
        &mut self,
        content: String,
        images: Vec<agentor_model::ImageRef>,
    ) -> Result<(), SessionError> {
        if self.abort_boundary.is_none() {
            return Err(SessionError::NoTurn);
        }
        if !self.pending.is_empty() {
            return Err(SessionError::PendingTools);
        }
        self.request
            .messages
            .push(Message::Steering { content, images });
        self.abort_boundary = Some(self.request.messages.len());
        Ok(())
    }

    /// Change model configuration at a model-request boundary while retaining
    /// conversation history, pending tool results, goal and request observers.
    pub fn reconfigure(&mut self, configured: Session) -> Result<(), SessionError> {
        if !self.pending.is_empty() {
            return Err(SessionError::PendingTools);
        }
        self.request.model = configured.request.model;
        self.request.instructions = configured.request.instructions;
        self.request.tools = configured.request.tools;
        self.request.generation = configured.request.generation;
        self.deferred_tools = configured.deferred_tools;
        self.retain_selected_tools();
        self.reduction = context::Reduction::default();
        self.context_budget = configured.context_budget;
        self.input_scale = configured.input_scale;
        self.context_policy = configured.context_policy;
        self.last_context_report = None;
        self.scoped_instructions = configured.scoped_instructions;
        self.project_start = configured.project_start;
        Ok(())
    }

    /// Trades the model configuration with `other`, leaving both histories in
    /// place: a turn may run under another model and give the original back
    /// with a second exchange. Everything learned about a model (its limits
    /// and input estimate) travels with its configuration.
    pub fn exchange_configuration(&mut self, other: &mut Session) -> Result<(), SessionError> {
        if !self.pending.is_empty() || !other.pending.is_empty() {
            return Err(SessionError::PendingTools);
        }
        use std::mem::swap;
        swap(&mut self.request.model, &mut other.request.model);
        swap(
            &mut self.request.instructions,
            &mut other.request.instructions,
        );
        swap(&mut self.request.tools, &mut other.request.tools);
        swap(&mut self.request.generation, &mut other.request.generation);
        swap(&mut self.deferred_tools, &mut other.deferred_tools);
        swap(&mut self.context_budget, &mut other.context_budget);
        swap(&mut self.input_scale, &mut other.input_scale);
        swap(&mut self.context_policy, &mut other.context_policy);
        swap(
            &mut self.context_limit_observer,
            &mut other.context_limit_observer,
        );
        swap(
            &mut self.scoped_instructions,
            &mut other.scoped_instructions,
        );
        swap(&mut self.project_start, &mut other.project_start);
        for session in [self, other] {
            session.selected_tools.clear();
            session.last_context_report = None;
        }
        Ok(())
    }

    /// Only completed call/result pairs, including the prefix of the current
    /// turn. Not a checkpoint: an in-flight tool batch may still be incomplete.
    pub fn tool_results(&self) -> impl Iterator<Item = (&str, &str)> {
        let mut calls = [].iter();
        self.request
            .messages
            .iter()
            .filter_map(move |message| match message {
                Message::Assistant(assistant) => {
                    calls = assistant.tool_calls.iter();
                    None
                }
                Message::Tool(result) => calls
                    .next()
                    .filter(|call| call.id == result.tool_call_id)
                    .map(|call| (call.name.as_str(), result.content.as_str())),
                Message::User { .. }
                | Message::UserMedia { .. }
                | Message::Steering { .. }
                | Message::System { .. } => {
                    calls = [].iter();
                    None
                }
            })
    }

    /// The latest real user message, never a harness continuation notice.
    pub fn current_user_request(&self) -> Option<&str> {
        self.request
            .messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::User { content }
                | Message::UserMedia { content, .. }
                | Message::Steering { content, .. } => Some(content.as_str()),
                _ => None,
            })
    }

    /// A mandatory instruction generated by the turn host. It accompanies requests
    /// until the model answers one: a notice that stayed would outlive its reason,
    /// and some providers cannot reuse a cached request whose end is rewritten.
    pub fn set_control_notice(&mut self, notice: Option<String>) {
        self.control_notice = notice;
    }

    /// Fresh request-only metadata. Message bodies remain untrusted tool results.
    pub fn set_unread_messages(&mut self, count: usize) {
        self.unread_messages = count;
    }

    /// Coordinator-only board counts. Never interpolate worker-authored text here.
    pub fn set_pending_work(&mut self, open: usize, submitted: usize) {
        self.set_team_work(TeamWorkCounts {
            open,
            submitted,
            ..Default::default()
        });
    }

    pub fn set_team_work(&mut self, counts: TeamWorkCounts) {
        self.pending_work = counts;
    }

    /// States where the session runs, for every request from now on. The
    /// facts follow the conversation as request-only status; a value that
    /// differs from the one the model last answered under is named as changed
    /// until the model answers again. An empty list sends nothing.
    pub fn set_environment(&mut self, facts: Vec<EnvironmentFact>) {
        self.environment.set(facts);
    }

    /// The facts the model last answered under, if it answered in this process.
    pub fn acknowledged_environment(&self) -> Option<&[EnvironmentFact]> {
        self.environment.acknowledged()
    }

    /// Carries over what a previous session of the same conversation already
    /// told the model, so its replacement reports only real changes.
    pub fn inherit_environment(&mut self, acknowledged: Option<Vec<EnvironmentFact>>) {
        self.environment.inherit(acknowledged);
    }

    /// Reopen a consistent model-stop boundary of the same live turn. This does
    /// not enqueue work, create a user message or restore pending tool calls.
    pub fn continue_after_stop(&mut self) -> Result<(), SessionError> {
        if self.abort_boundary.is_some() {
            return Err(SessionError::TurnActive);
        }
        if !matches!(self.request.messages.last(), Some(Message::Assistant(_))) {
            return Err(SessionError::NoTurn);
        }
        self.abort_boundary = Some(self.request.messages.len());
        Ok(())
    }

    /// Reopen a saved model-request boundary without requeuing tools or input.
    pub fn resume_model_request(&mut self) -> Result<(), SessionError> {
        if self.abort_boundary.is_some() {
            return Err(SessionError::TurnActive);
        }
        if !matches!(
            self.request.messages.last(),
            Some(
                Message::User { .. }
                    | Message::UserMedia { .. }
                    | Message::Steering { .. }
                    | Message::Tool(_)
            )
        ) {
            return Err(SessionError::NoTurn);
        }
        self.abort_boundary = Some(self.request.messages.len());
        Ok(())
    }

    /// Abort a journalled turn without retracting the admitted user prompt.
    pub fn interrupt_turn(&mut self) -> Result<(), SessionError> {
        if let Some(boundary) = &mut self.abort_boundary {
            *boundary = (*boundary).max(last_turn_start(&self.request.messages) + 1);
        }
        self.abort_turn()
    }

    /// Ends the active turn and makes [`Self::history`] available for the next turn.
    /// Retains completed tool batches. Discards any unfinished batch, including its
    /// submitted results, and drops the user message if it has no completed batch.
    /// Returns [`SessionError::NoTurn`] if no turn is active. This only changes the
    /// conversation in memory; it does not execute tools or undo their effects.
    pub fn abort_turn(&mut self) -> Result<(), SessionError> {
        let boundary = self.abort_boundary.take().ok_or(SessionError::NoTurn)?;
        self.request.messages.truncate(boundary);
        self.reduction.truncate(boundary);
        self.pins.truncate(boundary);
        self.pending.clear();
        Ok(())
    }

    /// Returns a consistent conversation snapshot between turns.
    pub fn history(&self) -> Result<&[Message], SessionError> {
        if self.abort_boundary.is_some() {
            return Err(SessionError::TurnActive);
        }
        Ok(&self.request.messages)
    }

    /// Replaces the conversation with saved history between turns.
    /// A successful restore clears the installed summary and invalidates compaction candidates.
    /// Use [`Self::restore_compaction`] afterward to reinstall an associated summary.
    /// Model and tool configuration remain unchanged.
    /// The goal is separate from the history and can be installed with [`Self::set_goal`].
    pub fn restore_history(&mut self, messages: Vec<Message>) -> Result<(), SessionError> {
        if self.abort_boundary.is_some() {
            return Err(SessionError::TurnActive);
        }
        if !messages.is_empty() {
            HistoryGroup::new(&messages, 0)?;
        }
        self.request.messages = messages;
        self.compaction = compaction::CompactionState::default();
        self.reduction = context::Reduction::default();
        self.pins = context::Pins::default();
        self.turn_notes = None;
        Ok(())
    }

    /// Streams output without committing partial responses to the conversation.
    /// Includes the active goal as required request context, outside the conversation history.
    /// An error does not end an active turn; the caller can retry or call [`Self::abort_turn`].
    pub async fn step(
        &mut self,
        provider: &dyn ModelProvider,
        cancellation: CancellationToken,
        mut text: impl FnMut(&str) -> std::io::Result<()>,
    ) -> Result<SessionProgress, SessionError> {
        self.step_observed(
            provider,
            cancellation,
            &mut Default::default(),
            |event| match event {
                super::turn::ModelStepEvent::Text(fragment) => text(fragment),
                super::turn::ModelStepEvent::Context(_)
                | super::turn::ModelStepEvent::Compacting
                | super::turn::ModelStepEvent::Compacted(_)
                // This text-only entry point has no reasoning or continuation channel.
                | super::turn::ModelStepEvent::Reasoning(_)
                | super::turn::ModelStepEvent::Accepted(_) => Ok(()),
            },
        )
        .await
    }

    pub(crate) async fn step_observed(
        &mut self,
        provider: &dyn ModelProvider,
        cancellation: CancellationToken,
        prefix: &mut agentor_model::PrefixTracker,
        mut observe: impl FnMut(super::turn::ModelStepEvent<'_>) -> std::io::Result<()>,
    ) -> Result<SessionProgress, SessionError> {
        if self.abort_boundary.is_none() {
            return Err(SessionError::NoTurn);
        }
        if !self.pending.is_empty() {
            return Err(SessionError::PendingTools);
        }
        self.pending_continuation = None;
        if self.turn_notes.is_none()
            && let Some(source) = &self.turn_context
            && let Some(query) = context::retrieval_query(self.active_turn_messages(), self.goal())
        {
            self.turn_notes = Some(source(&query));
        }
        let late_system = provider.supports_late_system_messages();
        let mut status = self.request_status(late_system);
        let mut pins = self.pins.clone();
        // Without a late system message the goal progress is one of the notes.
        let progress = context::goal_status(self.goal()).filter(|_| !late_system);
        let notes = status::bounded(
            progress
                .iter()
                .cloned()
                .chain(self.live_notes.iter().flat_map(|source| source())),
        );
        // A late system message is cheap to replace. Elsewhere the notes stay where they
        // appeared and are repeated only once they change or fall out of the active turn.
        let visible = self.active_turn_start().max(self.covered_messages());
        if late_system || !pins.deliver(&self.request.messages, visible, notes.clone()) {
            status.notes(notes);
        }
        let mut retried = false;
        let mut output_retried = false;
        let mut scale = self.input_scale;
        let replay = self.replayed_tokens();
        // Set when the required context does not fit the scaled budget: the request
        // then keeps the exact budget and gives up output room instead of history.
        let mut tight_output = false;
        // Input allowed to the one retry after a rejection: less than was just sent.
        let mut shrunk_input = None;
        let (mut stream, first) = loop {
            let budget = self.input_budget().map(|budget| {
                let mut budget = scale.apply(budget);
                if let Some(input) = shrunk_input {
                    budget.protocol_reserve = budget
                        .window
                        .saturating_sub(budget.response_reserve)
                        .saturating_sub(input);
                }
                budget
            });
            let mut full = Cow::Borrowed(&self.request);
            if tight_output && let Some(budget) = budget {
                let generation = &mut full.to_mut().generation;
                let reserve = u32::try_from(budget.response_reserve).unwrap_or(u32::MAX);
                generation.max_output_tokens =
                    generation.max_output_tokens.map(|cap| cap.min(reserve));
            }
            let current = self.active_turn_messages();
            // Instructions precede the whole conversation. Only text that is stable
            // across the session belongs here; the rest is in the request status.
            let instruction_len = |r: &ModelRequest| r.instructions.as_ref().map_or(0, String::len);
            instruct(&mut full, &self.skill_context);
            let scoped_start = instruction_len(&full);
            if let Some(source) = &self.scoped_instructions {
                let scoped = source(current).map_err(SessionError::ScopedInstructions)?;
                instruct(&mut full, &scoped);
            }
            let environment_start = instruction_len(&full);
            if !late_system {
                instruct(&mut full, &self.environment.state());
            }
            if let Some(text) = &self.turn_instructions
                && let Some(Message::User { content } | Message::UserMedia { content, .. }) =
                    full.to_mut().messages.get_mut(self.active_turn_start())
            {
                content.push_str("\n\n");
                content.push_str(text);
            }
            context::explain_guidance(&mut full);
            let trailing = status.message(late_system);
            if let Some(message) = &trailing {
                full.to_mut().messages.push(message.clone());
            }
            let base_tools = full.tools.len();
            if !self.selected_tools.is_empty() {
                let expanded = full.to_mut();
                for name in &self.selected_tools {
                    expanded.tools.extend(
                        self.deferred_tools
                            .iter()
                            .filter(|tool| &tool.name == name)
                            .cloned(),
                    );
                }
            }
            let source = context::Source {
                full: &self.request,
                goal: self.goal(),
                budget,
                policy: self.context_policy,
                summary: self.compaction.summary.as_ref(),
                notes: self.turn_notes.as_deref().unwrap_or_default(),
                late_goal: late_system,
                pins: &pins,
                turn_start: Some(self.active_turn_start()),
                replay: &replay,
            };
            let current_len = source.mission().len()
                + self
                    .request
                    .messages
                    .len()
                    .saturating_sub(self.active_turn_start().max(self.covered_messages()));
            let mut reduction = self.reduction.clone();
            let mut result = context::build_projected_request(
                &context::Source {
                    full: &full,
                    ..source
                },
                &mut reduction,
            );
            // Summarizing is preferred to every way of sending less that follows.
            if let Some(summarize) = self.summarizer
                && let Some(budget) = budget
                && context::under_pressure(&result, self.context_policy)
                && let Some(point) = context::compaction_point(
                    &context::Source {
                        full: &full,
                        ..source
                    },
                    &self.reduction,
                )?
                && self.compaction_due(point, result.is_err())
                && let Some((candidate, window)) = self.candidate_at(point, budget.window)?
            {
                observe(super::turn::ModelStepEvent::Compacting)?;
                let summary =
                    summarize(provider, self.model(), &candidate, window, &cancellation).await;
                if cancellation.is_cancelled() {
                    return Err(ModelError::Cancelled.into());
                }
                let generated = summary.is_some();
                if let Some(summary) = summary
                    && self.install_compaction(candidate, summary).is_ok()
                {
                    if let Some(installed) = self.compaction_snapshot() {
                        observe(super::turn::ModelStepEvent::Compacted(&installed))?;
                    }
                } else {
                    self.compaction_failed(point, generated);
                    agentor_diagnostics::info!(
                        event = "automatic_compaction_skipped",
                        rejected = generated
                    );
                }
                continue;
            }
            // Recency controls eviction, so the schemas selected longest ago go first.
            while context::is_too_large(&result) && full.tools.len() > base_tools {
                full.to_mut().tools.pop();
                result = context::build_projected_request(
                    &context::Source {
                        full: &full,
                        ..source
                    },
                    &mut reduction,
                );
            }
            if context::is_too_large(&result) {
                if status.has_notes() || !pins.is_empty() {
                    status.drop_notes();
                    pins = context::Pins::default();
                    // Reference notes are optional, the progress of the goal is not.
                    if let Some(progress) = &progress {
                        status.control(progress);
                    }
                    continue;
                }
                // A learned ratio is a guess. It may trim history, but it must not fail a
                // request whose required context fits the window the provider reported.
                if !scale.is_exact() || shrunk_input.is_some() {
                    scale = context::InputScale::default();
                    shrunk_input = None;
                    tight_output = true;
                    continue;
                }
            }
            let (mut request, mut report) = result?;
            // The order sent to the provider is the order of selection.
            request.tools[base_tools..].sort_by_key(|tool| {
                self.selected_order
                    .iter()
                    .position(|name| *name == tool.name)
            });
            report.automatic_summary_failed =
                report.unsummarized_history_turns() > 0 && self.has_failed_compaction();
            let parts = report.estimate.and_then(|estimate| {
                let layout = context::attribution::Layout {
                    project_start: self.project_start,
                    base_end: instruction_len(&self.request),
                    scoped_start,
                    environment_start,
                };
                let trailing = trailing.as_ref().map(|message| (message, status.team()));
                layout.measure(
                    &request,
                    self.goal(),
                    late_system,
                    trailing,
                    estimate,
                    current_len,
                )
            });
            if trailing.is_some() && !late_system {
                status::merge(&mut request);
            }
            report.breakdown = parts;
            agentor_diagnostics::debug!(
                event = "context_prepared",
                system_bytes = parts.map(|p| p.system),
                project_bytes = parts.map(|p| p.project),
                team_bytes = parts.map(|p| p.team),
                control_bytes = parts.map(|p| p.control),
                tool_description_bytes = parts.map(|p| p.descriptions),
                tool_schema_bytes = parts.map(|p| p.schemas),
                goal_bytes = parts.map(|p| p.goal),
                current_turn_bytes = parts.map(|p| p.current),
                tool_result_bytes = parts.map(|p| p.results),
                envelope_and_retained_bytes = parts.map(|p| p.other),
                estimated_input_tokens = report.estimated_input_tokens,
                required_json_bytes = report.estimate.map(|value| value.required_json_bytes),
                selected_history_json_bytes = report
                    .estimate
                    .map(|value| value.selected_history_json_bytes),
                optional_context_json_bytes = report
                    .estimate
                    .map(|value| value.optional_context_json_bytes),
                included_history_turns = report.included_history_turns,
                omitted_history_turns = report.omitted_history_turns,
                summarized_history_turns = report.summarized_history_turns,
                window_tokens = report.budget.map(|value| value.window_tokens),
                protocol_reserve_tokens = report.budget.map(|value| value.protocol_reserve_tokens),
                available_input_tokens = report.budget.map(|value| value.available_input_tokens),
                max_output_tokens = report.max_output_tokens,
            );
            if let Some(previous) = self.last_context_report {
                report.usage = previous.usage;
            }
            self.last_context_report = Some(report);
            self.reduction = reduction;
            self.pins.clone_from(&pins);
            observe(super::turn::ModelStepEvent::Context(&report))?;
            agentor_diagnostics::capture_json(agentor_diagnostics::ArtifactKind::Context, &request);
            agentor_diagnostics::debug!(
                event = "model_tools",
                unread = self.unread_messages,
                advertised = request.tools.len()
            );
            let mut stream = prefix.observe(provider.stream(request, cancellation.clone()));
            let first = loop {
                match stream.next().await {
                    Some(Ok(ModelEvent::Waiting { idle })) => {
                        observe(super::turn::ModelStepEvent::Context(&ContextReport {
                            idle,
                            ..report
                        }))?;
                    }
                    Some(Ok(ModelEvent::Retrying { error, delay })) => {
                        observe(super::turn::ModelStepEvent::Context(&ContextReport {
                            retry: Some((error, delay)),
                            ..report
                        }))?;
                    }
                    event => {
                        observe(super::turn::ModelStepEvent::Context(&report))?;
                        break event;
                    }
                }
            };
            // Only retry a pre-stream rejection. Never replay deltas or tool execution.
            if !retried
                && let Some(Err(ModelError::ContextWindow(window))) = first
                && budget.is_none_or(|limit| u64::from(window.get()) < limit.window)
                && !cancellation.is_cancelled()
            {
                let output = self
                    .request
                    .generation
                    .max_output_tokens
                    .get_or_insert((window.get() / 4).max(1));
                self.context_budget = Some(context::session_budget(window, Some(*output)));
                if let Some(observe) = &self.context_limit_observer {
                    observe(window);
                }
                retried = true;
                continue;
            }
            // The provider named a smaller output cap than the one requested: adopt
            // it for the session and send the same input again.
            if !output_retried
                && let Some(Err(ModelError::OutputLimit(limit))) = first
                && self
                    .request
                    .generation
                    .max_output_tokens
                    .is_none_or(|cap| cap > limit.get())
                && !cancellation.is_cancelled()
            {
                self.request.generation.max_output_tokens = Some(limit.get());
                if let Some(window) = self.model_context_window() {
                    self.context_budget = Some(context::session_budget(window, Some(limit.get())));
                }
                output_retried = true;
                agentor_diagnostics::warn!(event = "output_limit_retry", limit = limit.get());
                continue;
            }
            if !retried
                && matches!(
                    first,
                    Some(Err(
                        ModelError::ContextLengthExceeded | ModelError::ContextWindow(_)
                    ))
                )
                && budget.is_some()
                && let Some(estimate) = report.estimated_input_tokens
                && !cancellation.is_cancelled()
            {
                // The provider counted more than the estimate. Remember the larger
                // ratio, so that later requests of this session fit the first time.
                self.input_scale.reject();
                scale = self.input_scale;
                shrunk_input = Some(estimate * 3 / 4);
                tight_output = false;
                retried = true;
                agentor_diagnostics::warn!(
                    event = "context_retry",
                    previous_estimate = estimate,
                    scale = scale.value()
                );
                continue;
            }
            break (stream, first);
        };
        let mut next = first;
        let mut repetition = agentor_model::RepetitionDetector::default();
        let mut has_text = false;
        while let Some(event) = next {
            match event? {
                ModelEvent::TextDelta(fragment) => {
                    has_text = true;
                    observe(super::turn::ModelStepEvent::Text(&fragment))?
                }
                ModelEvent::ReasoningDelta(fragment) => {
                    observe(super::turn::ModelStepEvent::Reasoning(&fragment))?;
                    if repetition.push(&fragment) {
                        // Dropping the stream makes the provider stop generating.
                        return self.interrupt_reasoning_loop(has_text);
                    }
                }
                ModelEvent::Continuation(continuation) => {
                    self.pending_continuation = Some(Arc::new(continuation));
                }
                ModelEvent::ToolCallDelta(_) => {}
                ModelEvent::Waiting { idle } => {
                    if let Some(report) = self.last_context_report {
                        observe(super::turn::ModelStepEvent::Context(&ContextReport {
                            idle,
                            ..report
                        }))?;
                    }
                }
                ModelEvent::Retrying { error, delay } => {
                    if let Some(report) = self.last_context_report {
                        observe(super::turn::ModelStepEvent::Context(&ContextReport {
                            retry: Some((error, delay)),
                            ..report
                        }))?;
                    }
                }
                ModelEvent::Completed(response) => {
                    if let Some(report) = &mut self.last_context_report {
                        if let Some(usage) = response.usage {
                            report.usage.record(usage);
                        }
                        report.actual_input_tokens =
                            response.usage.and_then(|usage| usage.input_tokens);
                        if let (Some(estimated), Some(actual)) =
                            (report.estimated_input_tokens, report.actual_input_tokens)
                        {
                            self.input_scale.observe(estimated, actual);
                        }
                        observe(super::turn::ModelStepEvent::Context(report))?;
                        agentor_diagnostics::debug!(
                            event = "context_usage",
                            cached_input_tokens =
                                response.usage.and_then(|u| u.cached_input_tokens),
                            cost_microusd = response.usage.and_then(|u| u.cost_microusd),
                            estimated_input_tokens = report.estimated_input_tokens,
                            actual_input_tokens = report.actual_input_tokens
                        );
                    }
                    let has_tools = !response.message.tool_calls.is_empty();
                    if has_tools != (response.finish_reason == FinishReason::ToolCalls) {
                        return Err(SessionError::InvalidResponse);
                    }
                    let mut call_ids = HashSet::new();
                    for call in &response.message.tool_calls {
                        if call.id.trim().is_empty() || !call_ids.insert(call.id.as_str()) {
                            return Err(SessionError::InvalidResponse);
                        }
                    }
                    self.pending
                        .extend(response.message.tool_calls.iter().cloned());
                    let finish_reason = response.finish_reason;
                    self.request.messages.push(Message::Assistant(
                        agentor_model::AssistantMessage {
                            continuation: self.pending_continuation.take(),
                            ..response.message
                        },
                    ));
                    self.environment.acknowledge();
                    self.control_notice = None;
                    self.reasoning_loops = 0;
                    if let Some(Message::Assistant(message)) = self.request.messages.last() {
                        observe(super::turn::ModelStepEvent::Accepted(
                            super::turn::AcceptedStep {
                                message,
                                finish_reason,
                                usage: response.usage,
                            },
                        ))?;
                    }
                    if has_tools {
                        return Ok(SessionProgress::ToolsRequested);
                    }
                    self.finish_turn();
                    return Ok(SessionProgress::Finished(finish_reason));
                }
            }
            next = stream.next().await;
        }
        Err(ModelError::Interrupted.into())
    }

    /// Discards an answer whose reasoning only repeats itself. The next request tells the
    /// model to act. Published text cannot be taken back, and a model that loops again
    /// and again will not recover: both pause the turn.
    fn interrupt_reasoning_loop(
        &mut self,
        has_text: bool,
    ) -> Result<SessionProgress, SessionError> {
        self.pending_continuation = None;
        self.reasoning_loops += 1;
        let gives_up = has_text || self.reasoning_loops > MAX_REASONING_LOOPS;
        agentor_diagnostics::warn!(
            event = "reasoning_loop",
            attempt = self.reasoning_loops,
            retry = !gives_up
        );
        if gives_up {
            self.reasoning_loops = 0;
            return Err(SessionError::NoProgress(
                "the model kept repeating the same reasoning; continue with a more specific instruction or choose another model",
            ));
        }
        self.control_notice = Some("Your previous reasoning repeated the same passage and was stopped. Do not plan again. Take the next concrete action with a tool call now, or give the final answer.".into());
        Ok(SessionProgress::ReasoningLooped)
    }

    /// What the harness reports with the next request, after its last message.
    fn request_status(&self, late_system: bool) -> status::Status {
        let mut status = status::Status::new(self.pending_work, self.unread_messages);
        // The facts rarely change. A provider without a late system message receives
        // them with the instructions, and only a change with the status.
        if late_system {
            status.control(&self.environment.state());
        }
        status.control(&self.environment.changes());
        if late_system && let Some(progress) = context::goal_status(self.goal()) {
            status.control(&progress);
        }
        for notice in [&self.wakeup_notice, &self.control_notice]
            .into_iter()
            .flatten()
        {
            status.control(&format!("Harness control: {notice}"));
        }
        status
    }

    pub(crate) fn finish_turn(&mut self) {
        debug_assert!(self.pending.is_empty());
        self.abort_boundary = None;
    }

    // The pending queue alone cannot distinguish a standalone call from the
    // last call of a partially submitted batch (including after a question).
    pub(crate) fn standalone_call(&self) -> bool {
        matches!(self.request.messages.last(), Some(Message::Assistant(message)) if message.tool_calls.len() == 1)
    }

    pub(crate) fn last_message(&self) -> Option<&Message> {
        self.request.messages.last()
    }

    pub fn next_tool(&self) -> Option<&ToolCall> {
        self.pending.front()
    }

    /// The calls of the current model response that have no result yet, in
    /// the order the model requested them.
    pub fn pending_tools(&self) -> impl Iterator<Item = &ToolCall> {
        self.pending.iter()
    }

    /// Only the active assignment's images are eligible for explicit delegation.
    pub fn turn_images(&self) -> Vec<agentor_model::ImageRef> {
        let messages = &self.request.messages;
        messages[last_turn_start(messages)..]
            .iter()
            .flat_map(Message::image_refs)
            .cloned()
            .collect()
    }

    pub fn submit_result(&mut self, result: ToolResult) -> Result<(), SessionError> {
        if self
            .pending
            .front()
            .is_none_or(|call| call.id != result.tool_call_id)
        {
            return Err(SessionError::UnexpectedResult);
        }
        self.pending.pop_front();
        self.request.messages.push(Message::Tool(result));
        if self.pending.is_empty() {
            self.abort_boundary = Some(self.request.messages.len());
        }
        Ok(())
    }
}

fn instruct(request: &mut Cow<'_, ModelRequest>, text: &str) {
    if text.is_empty() {
        return;
    }
    let instructions = request
        .to_mut()
        .instructions
        .get_or_insert_with(String::new);
    if !instructions.is_empty() {
        instructions.push_str("\n\n");
    }
    instructions.push_str(text);
}

/// A random routing key for the provider's prompt cache. It identifies nothing.
fn cache_key() -> Option<Arc<str>> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).ok()?;
    Some(format!("{:032x}", u128::from_ne_bytes(bytes)).into())
}

fn last_turn_start(messages: &[Message]) -> usize {
    messages
        .iter()
        .rposition(|message| matches!(message, Message::User { .. } | Message::UserMedia { .. }))
        .unwrap_or(0)
}

fn turns(mut messages: &[Message]) -> impl Iterator<Item = &[Message]> {
    std::iter::from_fn(move || {
        let (_, rest) = messages.split_first()?;
        let end = rest
            .iter()
            .position(|message| matches!(message, Message::User { .. } | Message::UserMedia { .. }))
            .map_or(messages.len(), |index| index + 1);
        let (turn, rest) = messages.split_at(end);
        messages = rest;
        Some(turn)
    })
}
