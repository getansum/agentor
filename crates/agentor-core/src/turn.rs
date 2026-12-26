use std::{
    future::Future,
    io,
    time::{Duration, Instant},
};

use agentor_diagnostics::Instrument;
use agentor_model::{
    AssistantMessage, CancellationToken, FinishReason, Message, ModelError, ModelProvider,
    TokenUsage, ToolCall, ToolResult,
};
use agentor_protocol::Question;

use crate::{Session, SessionError, SessionProgress};

pub(crate) enum ModelStepEvent<'a> {
    Compacting,
    /// A summary of the omitted history was installed.
    Compacted(&'a crate::CompactionSnapshot),
    Text(&'a str),
    /// Provider reasoning for display only; never stored in the session.
    Reasoning(&'a str),
    Context(&'a crate::ContextReport),
    /// The response passed validation and is now part of the conversation.
    Accepted(AcceptedStep<'a>),
}

/// A model step the session accepted.
#[derive(Clone, Copy)]
pub struct AcceptedStep<'a> {
    /// The answer with every tool call it requests.
    pub message: &'a AssistantMessage,
    /// Provider state that belongs to this message.
    pub finish_reason: FinishReason,
    pub usage: Option<TokenUsage>,
}

/// Observations from a running turn, independent of the client's output format.
pub enum TurnEvent<'a> {
    TextDelta(&'a str),
    /// Provider reasoning for display only. Not part of the dialogue or history.
    ReasoningDelta(&'a str),
    Compacting,
    /// The history before this turn is now represented by a new summary.
    Compacted(&'a crate::CompactionSnapshot),
    ModelStepEnded,
    /// A model step became part of the conversation. A host that records the
    /// dialogue saves the whole step here, before any of its tools runs.
    StepAccepted(AcceptedStep<'a>),
    ToolStarted(&'a ToolCall),
    ToolFinished {
        call: &'a ToolCall,
        ok: bool,
    },
    /// A tool result entered the conversation, after [`Self::ToolFinished`].
    ResultSubmitted {
        result: &'a ToolResult,
        ok: bool,
        elapsed: Duration,
    },
}

pub enum ToolOutcome {
    Media {
        content: String,
        ok: bool,
        images: Vec<agentor_model::ImageRef>,
    },
    Result {
        content: String,
        ok: bool,
    },
    Question(Question),
}

/// Supplies tool execution and delivers progress. Tool failures that the model can
/// act on are `ToolOutcome::Result`; an I/O error stops the turn.
/// Cancellation may drop the invocation future. It does not undo effects the tool
/// has already published, so callers must not blindly retry an interrupted call.
pub trait TurnHost {
    fn event(&mut self, event: TurnEvent<'_>) -> io::Result<()>;

    /// Observe the estimate when a request starts and provider usage when it arrives.
    fn context_report(&mut self, _report: crate::ContextReport) {}

    fn invoke(&mut self, call: &ToolCall) -> impl Future<Output = io::Result<ToolOutcome>> + Send;

    /// Invokes a single tool with exclusive access to session-local state. Hosts
    /// with session tools must keep those calls out of read-only batches.
    fn invoke_with_session(
        &mut self,
        _session: &mut Session,
        call: &ToolCall,
    ) -> impl Future<Output = io::Result<ToolOutcome>> + Send {
        self.invoke(call)
    }

    /// A cooperative operation observes the turn's token and must finish cleanup before returning.
    fn waits_for_cleanup(&self, _call: &ToolCall) -> bool {
        false
    }

    /// Refreshes the host's policy before admitting the next call or read-only batch.
    fn before_tools(&mut self, _session: &mut Session) -> Result<(), SessionError> {
        Ok(())
    }

    /// Only independent read-only invocations may be dispatched in a batch.
    fn can_batch(&self, _call: &ToolCall) -> bool {
        false
    }

    /// Called at a consistent boundary, before the next model request.
    /// A host may replace the provider after reconfiguring the existing session.
    fn before_model_provider(
        &mut self,
        session: &mut Session,
        _provider: &dyn ModelProvider,
    ) -> Result<Option<std::sync::Arc<dyn ModelProvider>>, SessionError> {
        self.before_model(session)?;
        Ok(None)
    }

    /// Called at a consistent boundary, before the next model request.
    fn before_model(&mut self, _session: &mut Session) -> Result<(), SessionError> {
        Ok(())
    }

    fn tool_selection(&mut self) -> Option<Vec<String>> {
        None
    }

    fn invoke_batch(
        &mut self,
        calls: &[ToolCall],
    ) -> impl Future<Output = io::Result<Vec<ToolOutcome>>> + Send {
        async move {
            let _ = calls;
            Err(io::Error::other("batch invocation unsupported"))
        }
    }
}

pub enum TurnOutcome {
    Finished(FinishReason),
    /// The call remains pending. Supply its answer to the session before advancing again.
    NeedsInput {
        call_id: String,
        question: Question,
    },
}

/// Drives an active session and retains request numbering across question pauses.
/// The caller owns the session and decides whether to checkpoint or abort on exit.
/// Use one instance per turn. After `NeedsInput`, submit the answer before calling
/// `advance` again; an unanswered call is still pending in the session.
#[derive(Default)]
pub struct Turn {
    requests: usize,
    prefix: agentor_model::PrefixTracker,
}

impl Turn {
    pub async fn advance(
        &mut self,
        session: &mut Session,
        provider: &dyn ModelProvider,
        host: &mut impl TurnHost,
        cancellation: &CancellationToken,
    ) -> Result<TurnOutcome, SessionError> {
        loop {
            while let Some(call) = session.next_tool().cloned() {
                check_cancellation(cancellation)?;
                host.before_tools(session)?;
                let batch: Vec<_> = session
                    .pending_tools()
                    .take(8)
                    .take_while(|call| call.name != "session_yield" && host.can_batch(call))
                    .cloned()
                    .collect();
                if batch.len() > 1 {
                    for call in &batch {
                        host.event(TurnEvent::ToolStarted(call))?;
                    }
                    let started = Instant::now();
                    let outcomes = tokio::select! {
                        biased;
                        () = cancellation.cancelled() => return Err(ModelError::Cancelled.into()),
                        result = host.invoke_batch(&batch) => result?,
                    };
                    check_cancellation(cancellation)?;
                    if outcomes.len() != batch.len() {
                        return Err(io::Error::other("invalid batch outcome count").into());
                    }
                    for (call, outcome) in batch.iter().zip(outcomes) {
                        let ToolOutcome::Result { content, ok } = outcome else {
                            return Err(
                                io::Error::other("a batched read requested user input").into()
                            );
                        };
                        record_step_tool(self.requests, call, ok, content.len());
                        host.event(TurnEvent::ToolFinished { call, ok })?;
                        submit(
                            session,
                            host,
                            ToolResult {
                                images: vec![],
                                tool_call_id: call.id.clone(),
                                content,
                            },
                            ok,
                            started.elapsed(),
                        )?;
                    }
                    continue;
                }
                host.event(TurnEvent::ToolStarted(&call))?;
                let started = Instant::now();
                let batch =
                    agentor_diagnostics::info_span!("tool_batch", request_index = self.requests);
                let waits_for_cleanup = host.waits_for_cleanup(&call);
                let is_yield = call.name == "session_yield";
                let outcome = if is_yield && !session.standalone_call() {
                    ToolOutcome::Result {
                        content: "Call session_yield alone, without other tool calls.".into(),
                        ok: false,
                    }
                } else {
                    tokio::select! {
                        biased;
                        () = cancellation.cancelled(), if !waits_for_cleanup => {
                            batch.in_scope(|| agentor_diagnostics::info!(event = "tool_interrupted", tool_call_id = call.id, tool = call.name));
                            return Err(ModelError::Cancelled.into());
                        }
                        outcome = host.invoke_with_session(session, &call).instrument(batch.clone()) => outcome?,
                    }
                };
                check_cancellation(cancellation)?;
                let (content, ok, images) = match outcome {
                    ToolOutcome::Question(question) => {
                        return Ok(TurnOutcome::NeedsInput {
                            call_id: call.id.clone(),
                            question,
                        });
                    }
                    ToolOutcome::Media {
                        content,
                        ok,
                        images,
                    } => (content, ok, images),
                    ToolOutcome::Result { content, ok } => (content, ok, vec![]),
                };
                record_step_tool(self.requests, &call, ok, content.len());
                host.event(TurnEvent::ToolFinished { call: &call, ok })?;
                check_cancellation(cancellation)?;
                let armed = is_yield
                    && ok
                    && serde_json::from_str::<serde_json::Value>(&content)
                        .is_ok_and(|result| result["status"] == "armed");
                submit(
                    session,
                    host,
                    ToolResult {
                        images,
                        tool_call_id: call.id.clone(),
                        content,
                    },
                    ok,
                    started.elapsed(),
                )?;
                if armed {
                    session.finish_turn();
                    return Ok(TurnOutcome::Finished(FinishReason::Stop));
                }
                if let Some(selected) = host.tool_selection() {
                    session.select_tools(selected);
                }
            }

            check_cancellation(cancellation)?;
            let replacement = host.before_model_provider(session, provider)?;
            let provider = replacement.as_deref().unwrap_or(provider);
            self.requests = self.requests.saturating_add(1);
            let span = agentor_diagnostics::info_span!("model_step", request_index = self.requests);
            let started = std::time::Instant::now();
            let progress = tokio::select! {
                biased;
                () = cancellation.cancelled() => {
                    span.in_scope(|| agentor_diagnostics::info!(event = "model_step_interrupted"));
                    return Err(ModelError::Cancelled.into());
                }
                progress = session.step_observed(provider, cancellation.clone(), &mut self.prefix, |event| {
                    match event {
                        ModelStepEvent::Compacting => host.event(TurnEvent::Compacting),
                        ModelStepEvent::Compacted(summary) => {
                            host.event(TurnEvent::Compacted(summary))
                        }
                        ModelStepEvent::Text(text) => host.event(TurnEvent::TextDelta(text)),
                        ModelStepEvent::Reasoning(text) => host.event(TurnEvent::ReasoningDelta(text)),
                        ModelStepEvent::Context(report) => { host.context_report(*report); Ok(()) }
                        ModelStepEvent::Accepted(step) => host.event(TurnEvent::StepAccepted(step)),
                    }
                }).instrument(span.clone()) => progress,
            };
            span.in_scope(|| {
                agentor_diagnostics::info!(
                    event = "model_step_finished",
                    ok = progress.is_ok(),
                    elapsed_ms = started.elapsed().as_millis() as u64
                )
            });
            host.event(TurnEvent::ModelStepEnded)?;
            if !matches!(progress, Err(SessionError::Output(_))) {
                check_cancellation(cancellation)?;
            }
            if let SessionProgress::Finished(reason) = progress? {
                return Ok(TurnOutcome::Finished(reason));
            }
        }
    }
}

/// Puts a tool result into the conversation and tells the host about it.
fn submit(
    session: &mut Session,
    host: &mut impl TurnHost,
    result: ToolResult,
    ok: bool,
    elapsed: Duration,
) -> Result<(), SessionError> {
    session.submit_result(result)?;
    if let Some(Message::Tool(result)) = session.last_message() {
        host.event(TurnEvent::ResultSubmitted {
            result,
            ok,
            elapsed,
        })?;
    }
    Ok(())
}

// Emit in submission order, including parallel batches and host-managed goal calls.
// Never forward arbitrary provider-supplied tool names or arguments.
fn record_step_tool(request_index: usize, call: &ToolCall, ok: bool, result_bytes: usize) {
    let kind = match call.name.as_str() {
        "read" | "read_batch" | "grep" | "glob" | "symbols" | "write" | "edit" | "apply_patch"
        | "tool_search" | "tool_list" | "shell" | "exec" | "process_wait" | "process_output"
        | "agent_start" | "agent_wait" | "agent_status" | "team_board" | "team_receive"
        | "session_goal" | "question" => call.name.as_str(),
        _ => "other",
    };
    let action = (kind == "session_goal").then(|| {
        call.arguments
            .get("action")
            .and_then(|v| v.as_str())
            .filter(|a| {
                matches!(
                    *a,
                    "get"
                        | "checks"
                        | "start"
                        | "revise"
                        | "progress"
                        | "verify"
                        | "complete"
                        | "continue"
                        | "blocked"
                )
            })
            .unwrap_or("other")
    });
    agentor_diagnostics::debug!(
        event = "step_tool",
        request_index,
        kind,
        action,
        ok,
        result_bytes
    );
}

fn check_cancellation(cancellation: &CancellationToken) -> Result<(), SessionError> {
    if cancellation.is_cancelled() {
        return Err(ModelError::Cancelled.into());
    }
    Ok(())
}
