//! Shared turn execution and checkpoint handling for runtime adapters.

mod diagnostics;

use std::{
    error::Error,
    io,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

pub(crate) const REPORTED_BLOCKER: &str = "agent reported a blocker; see the turn history";

use agentor_core::{Session, SessionError, ToolOutcome, Turn, TurnEvent, TurnHost, TurnOutcome};
use agentor_diagnostics::Instrument;
use agentor_diagnostics::{ArtifactKind, capture, capture_json};
use agentor_model::{CancellationToken, Message, ModelError, ModelProvider, ToolCall, ToolResult};
use agentor_protocol::{
    AnswerQuestion, CommandId, CommandResult, FinishReason, Progress, QuestionId, ToolSummary,
};
use agentor_storage::SessionPayload;
use serde_json::{Value, json};

use crate::{
    file_history::FileHistory,
    goal::{self, GoalSnapshot},
    journal::{
        ExistingJournal, ExternalActions, Journal, QuestionCheckpoint, SavedAnswer,
        last_question_id,
    },
    tools::{Dispatcher, HistoryDispatchError, ToolOutput},
};

fn tool_summary<'a>(
    call: &'a ToolCall,
    data: &'a Value,
    changes: Option<ToolSummary<'a>>,
    elapsed_ms: u64,
) -> Progress<'a> {
    let summary = if let Some(error) = data.get("error").and_then(Value::as_str) {
        ToolSummary::Error(error)
    } else if data["status"] == "publication_failed" {
        ToolSummary::Error("Patch was only partially applied")
    } else if process_failed(call, data) {
        ToolSummary::ProcessFailed {
            status: data["status"].as_str().unwrap_or("failed"),
            exit_code: data["exit_code"].as_i64(),
        }
    } else if let Some(changes) = changes {
        changes
    } else if matches!(call.name.as_str(), "shell" | "exec") {
        ToolSummary::Process {
            id: data["id"].as_u64(),
            elapsed_ms,
        }
    } else if let Some((count, unit)) = result_count(&call.name, data) {
        ToolSummary::Count { count, unit }
    } else if let (Some(status), Some(path)) = (data["status"].as_str(), data["path"].as_str()) {
        ToolSummary::File { status, path }
    } else {
        ToolSummary::Done
    };
    Progress::ToolSummary {
        id: &call.id,
        name: &call.name,
        summary,
    }
}

fn result_count(name: &str, data: &Value) -> Option<(usize, &'static str)> {
    if data["truncated"].as_bool() == Some(true) {
        return None;
    }
    if name == "grep" {
        if let Some(files) = data["paths"]
            .as_array()
            .or_else(|| data["counts"].as_array())
        {
            return Some((files.len(), "files"));
        }
        return Some((
            data["lines"]
                .as_array()?
                .iter()
                .filter(|line| line["matched"] != false)
                .count(),
            "matches",
        ));
    }
    let (field, unit) = match name {
        "glob" => ("paths", "files"),
        "project_map" => ("files", "files"),
        "symbols" => ("symbols", "declarations"),
        "references" => ("references", "locations"),
        "semantic_search" => ("matches", "passages"),
        "web_search" => ("results", "results"),
        "github_search_repos" => ("repositories", "repositories"),
        "memory_search" => ("matches", "matches"),
        "skills_list" => ("skills", "skills"),
        "artifact_list" => ("artifacts", "artifacts"),
        "tool_list" | "tool_search" => ("tools", "tools"),
        "git_log" => ("commits", "commits"),
        "git_worktrees" => ("worktrees", "worktrees"),
        "mcp_servers" => ("servers", "servers"),
        "mcp_tools" => ("tools", "tools"),
        "mcp_resources" => ("resources", "resources"),
        "mcp_prompts" => ("prompts", "prompts"),
        _ => return None,
    };
    Some((
        data[field].as_array().or_else(|| data.as_array())?.len(),
        unit,
    ))
}

fn tool_succeeded(call: &ToolCall, data: &Value) -> bool {
    data.get("error").is_none()
        && data.get("history_error").is_none()
        && data["status"] != "publication_failed"
        && !process_failed(call, data)
        && data.get("isError").and_then(Value::as_bool) != Some(true)
}

pub(crate) fn recorded_result(
    call: &ToolCall,
    content: &str,
    outcome: Option<crate::journal::ExternalActionStatus>,
    mut emit: impl FnMut(Progress<'_>),
) {
    use crate::journal::ExternalActionStatus;
    emit(Progress::ToolDetail {
        id: &call.id,
        result: content,
        diff: None,
    });
    let Ok(data) = serde_json::from_str::<Value>(content) else {
        return;
    };
    let ok = tool_succeeded(call, &data);
    let elapsed = data["elapsed_ms"].as_u64();
    // Old foreground results may have no timing. Don't invent a zero duration.
    if elapsed.is_some()
        || !matches!(call.name.as_str(), "shell" | "exec")
        || data["id"].is_number()
        || !ok
    {
        emit(tool_summary(call, &data, None, elapsed.unwrap_or_default()));
    }
    let ok = if matches!(call.name.as_str(), "shell" | "exec")
        && data["id"].is_number()
        && matches!(data["status"].as_str(), Some("queued" | "running"))
    {
        match outcome {
            Some(ExternalActionStatus::Exited { success, .. }) => success,
            Some(ExternalActionStatus::Completed) => true,
            Some(ExternalActionStatus::Failed | ExternalActionStatus::TimedOut) => false,
            _ => return, // No recorded outcome: don't synthesize a completion.
        }
    } else {
        ok
    };
    emit(Progress::ToolFinished {
        id: &call.id,
        name: &call.name,
        ok,
    });
}

fn process_failed(call: &ToolCall, data: &Value) -> bool {
    matches!(
        call.name.as_str(),
        "exec" | "shell" | "process_output" | "process_wait"
    ) && data["success"].as_bool() == Some(false)
}

struct Host<'a, 'journal, F> {
    input: &'a crate::PendingInput,
    dispatcher: &'a mut Dispatcher,
    history: Option<&'a mut FileHistory>,
    progress: F,
    context: Option<&'a tokio::sync::watch::Sender<Option<agentor_core::ContextReport>>>,
    goal_observer: Option<&'a GoalObserver>,
    steering_observer: Option<&'a SteeringObserver>,
    timeline: Option<&'a mut TurnRecorder>,
    gate: &'a mut goal::gate::Gate,
    yield_allowed: bool,
    checkpoints: Option<&'a mut Checkpoints<'journal>>,
    reconfigure: Option<&'a mut crate::runtime::PendingReconfigure>,
}

impl<F> Host<'_, '_, F> {
    fn update_yield_permission(&mut self) {
        self.dispatcher
            .set_yield_allowed(self.yield_allowed && self.gate.candidate.is_none());
    }
}

use crate::runtime::timeline::{TurnRecorder, timeline_event};

impl<F> TurnHost for Host<'_, '_, F>
where
    F: for<'event> FnMut(Progress<'event>) -> io::Result<()> + Send,
{
    fn before_tools(&mut self) -> Result<(), SessionError> {
        if let Some(store) = &mut self.checkpoints {
            store.set_recovery_marker(None)?;
        }
        Ok(())
    }

    fn tool_batch_completed(&mut self, session: &Session) -> Result<(), SessionError> {
        if let Some(store) = &mut self.checkpoints {
            store
                .save(session, None)
                .map_err(|error| SessionError::ToolBatchCheckpoint(error.to_string()))?;
        }
        Ok(())
    }

    fn before_model_provider(
        &mut self,
        session: &mut Session,
        provider: &dyn ModelProvider,
    ) -> Result<Option<std::sync::Arc<dyn ModelProvider>>, SessionError> {
        self.before_model(session)?;
        let replacement = match self.reconfigure.as_deref_mut() {
            Some(reconfigure) => reconfigure.apply(session, provider)?,
            None => None,
        };
        if let Some(store) = &mut self.checkpoints
            && let Some(attempt) = store.recoverable_attempt
            && session.history_for_save().is_ok()
        {
            store.set_recovery_marker(Some(crate::runtime::RecoveryMarker {
                attempt,
                model: session.model().to_owned(),
                policy: format!("{:?}", self.dispatcher.policy()),
                assignment: self.gate.engaged,
                skill: self.dispatcher.skill_activation(),
            }))?;
        }
        Ok(replacement)
    }

    fn before_model(&mut self, session: &mut Session) -> Result<(), SessionError> {
        let unread = self.dispatcher.unread().map_err(io::Error::other)?;
        self.dispatcher
            .observe_dependencies(unread)
            .map_err(io::Error::other)?;
        session.set_unread_messages(unread);
        let (counts, observation) = self
            .dispatcher
            .team_snapshot(session)
            .map_err(io::Error::other)?;
        session.set_team_work(counts);
        let unsubmitted = counts.open + counts.assigned + counts.failed;
        self.gate
            .observe_pending(unread, (unsubmitted, counts.submitted));
        self.gate.observe_team(observation);
        let observer = self.steering_observer;
        let guidance = self.input.admit_guidance(
            |guidance| -> Result<_, SessionError> {
                for item in guidance {
                    session.steer_with_images(item.text.clone(), item.images.clone())?;
                }
                if let Some(store) = &mut self.checkpoints {
                    store
                        .save(session, None)
                        .map_err(|err| io::Error::other(err.to_string()))?;
                }
                observer
                    .map(|_| session.history_for_save().map(crate::runtime::dialogue))
                    .transpose()
            },
            |messages| {
                if let (Some(observe), Some(messages)) = (observer, messages) {
                    observe(messages);
                }
            },
        )?;
        self.gate
            .before_model_with_input(session, !guidance.is_empty())?;
        for item in guidance {
            (self.progress)(Progress::Steering(&item.text))?;
        }
        self.dispatcher.refresh_skills(session);
        Ok(())
    }

    fn context_report(&mut self, report: agentor_core::ContextReport) {
        if let Some(context) = self.context {
            context.send_replace(Some(report));
        }
    }

    fn event(&mut self, event: TurnEvent<'_>) -> io::Result<()> {
        if let Some(tape) = self.timeline.as_deref_mut() {
            timeline_event(tape, &event);
        }
        if let Some(scope) = self.dispatcher.external_actions() {
            match &event {
                TurnEvent::ToolStarted(call) => {
                    crate::tools::session_actions::record(scope, call, None)
                }
                TurnEvent::ToolFinished { call, ok } => {
                    crate::tools::session_actions::record(scope, call, Some(*ok))
                }
                _ => (),
            }
        }
        (self.progress)(match event {
            TurnEvent::TextDelta(text) => Progress::TextDelta(text),
            // Display only: no checkpoint, history or snapshot receives reasoning.
            TurnEvent::ReasoningDelta(text) => Progress::ReasoningDelta(text),
            // Provider continuation state: taped by the recorder, not shown to clients.
            TurnEvent::Continuation { .. } => return Ok(()),
            TurnEvent::Compacting => Progress::Compacting,
            TurnEvent::ModelStepEnded => Progress::ModelStepEnded,
            TurnEvent::ToolStarted(call) => {
                let arguments_json =
                    serde_json::to_string(&call.arguments).map_err(io::Error::other)?;
                return (self.progress)(Progress::ToolStarted {
                    id: &call.id,
                    name: &call.name,
                    arguments_json: &arguments_json,
                });
            }
            TurnEvent::ToolFinished { call, ok } => Progress::ToolFinished {
                id: &call.id,
                name: &call.name,
                ok,
            },
        })
    }

    fn waits_for_cleanup(&self, call: &ToolCall) -> bool {
        matches!(call.name.as_str(), "exec" | "shell")
            || agentor_tools::builtin::git::handles(&call.name)
    }

    fn can_batch(&self, call: &ToolCall) -> bool {
        if self.dispatcher.inspection_needs_dispatch(call) {
            return false;
        }
        match call.name.as_str() {
            "read" => {
                // Reads never mutate, so several may share one inspection batch.
                !crate::media::image_read(call)
            }
            "glob" | "grep" | "symbols" => true,
            _ => false,
        }
    }

    fn tool_selection(&mut self) -> Option<Vec<String>> {
        self.dispatcher.take_selected_tools()
    }

    async fn invoke_batch(&mut self, calls: &[ToolCall]) -> io::Result<Vec<ToolOutcome>> {
        let span = agentor_diagnostics::Span::current();
        let tasks = calls.iter().map(|call| {
            let operation = self.dispatcher.supervisor.tool(call);
            let mut dispatcher = self.dispatcher.read_only_fork();
            let call = call.clone();
            let span = span.clone();
            tokio::task::spawn_blocking(move || {
                let _operation = operation;
                let span = agentor_diagnostics::info_span!(parent: &span, "tool", tool_call_id = call.id, tool = call.name);
                span.in_scope(|| {
                    let started = std::time::Instant::now();
                    agentor_diagnostics::info!(event = "tool_started");
                    capture_json(ArtifactKind::ToolArguments, &call.arguments);
                    let mut result = match dispatcher.invoke_inspection(&call) {
                        Ok(data) => data,
                        Err(error) => diagnostics::failure(&call, error.as_ref()),
                    };
                    diagnostics::enrich(&mut result);
                    let content = tool_content(&result);
                    agentor_diagnostics::info!(event = "tool_finished", ok = result.get("error").is_none(),
                        result_bytes = content.len(), elapsed_ms = started.elapsed().as_millis() as u64);
                    (result, content)
                })
            })
        });
        let results = futures_util::future::join_all(tasks).await;
        calls
            .iter()
            .zip(results)
            .map(|(call, result)| {
                let (data, content) = result.map_err(io::Error::other)?;
                self.gate.observe(call, &data);
                (self.progress)(tool_summary(call, &data, None, 0))?;
                Ok(ToolOutcome::Result {
                    ok: data.get("error").is_none(),
                    content,
                })
            })
            .collect()
    }

    async fn invoke(&mut self, call: &ToolCall) -> io::Result<ToolOutcome> {
        let started = Instant::now();
        let path = match call.name.as_str() {
            "read" | "write" | "edit" | "symbols" => {
                call.arguments.get("path").and_then(Value::as_str)
            }
            _ => None,
        };
        let span =
            agentor_diagnostics::info_span!("tool", tool_call_id = call.id, tool = call.name, path);
        self.invoke_logged(call, started).instrument(span).await
    }

    async fn invoke_with_session(
        &mut self,
        session: &mut Session,
        call: &ToolCall,
    ) -> io::Result<ToolOutcome> {
        // A prior tool in this advance may have requested goal completion.
        self.update_yield_permission();
        if call.name != goal::tool::NAME {
            if call.name == "agent_start" {
                self.dispatcher.delegated_images = if call
                    .arguments
                    .get("include_images")
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    session.turn_images()
                } else {
                    vec![]
                };
            }
            let effect = crate::tools::result_effect(call);
            if effect != crate::tools::ResultEffect::Preserves {
                if let Some(goal) = session
                    .goal()
                    .filter(|g| g.has_assignment() && g.status() == goal::GoalStatus::Active)
                {
                    let snapshot = goal.snapshot();
                    let floor = self
                        .dispatcher
                        .external_actions()
                        .map(|journal| journal.actions())
                        .transpose()
                        .map_err(io::Error::other)?
                        .and_then(|actions| actions.iter().map(|a| a.id).max());
                    // A series of commands before verification can jointly furnish evidence.
                    // After verification an opaque command may change the checked result.
                    if snapshot.verification.is_some()
                        || snapshot
                            .progress
                            .iter()
                            .any(|p| p.status == agentor_core::CriterionStatus::Verified)
                        || snapshot
                            .plan_progress
                            .iter()
                            .any(|p| p.status == agentor_core::CriterionStatus::Verified)
                        || (effect != crate::tools::ResultEffect::CheckCommand
                            && floor > snapshot.checks_after)
                    {
                        let mut next = agentor_core::Goal::from_snapshot(snapshot)
                            .map_err(io::Error::other)?;
                        next.invalidate_checks(floor);
                        self.publish_goal(session, next).map_err(io::Error::other)?;
                    }
                }
                self.gate.candidate = None;
                self.gate.blocker = None;
            }
            return self.invoke(call).await;
        }
        let started = Instant::now();
        capture_json(ArtifactKind::ToolArguments, &call.arguments);
        let action = call.arguments.get("action").and_then(Value::as_str);
        let dependency_error = (action == Some("complete")
            || (action == Some("verify")
                && call.arguments.get("passed") == Some(&Value::Bool(true))))
        .then(|| {
            session
                .goal()
                .filter(|g| action == Some("complete") || g.has_assignment())
        })
        .flatten()
        .and_then(|g| {
            self.dispatcher
                .check_completion_dependencies(session, &g.snapshot())
                .err()
        });
        let (mut data, changed) = if let Some(error) = &dependency_error {
            (
                json!({"error": error, "code":"goal_dependencies", "recovery":{"hint":"Resolve completion dependencies before verifying again."}, "goal":session.goal().map(|g| g.snapshot())}),
                None,
            )
        } else {
            goal::tool::invoke(
                session,
                call,
                self.dispatcher.external_actions(),
                self.dispatcher.report_workspace(),
                |snapshot: &GoalSnapshot| persist_goal(&mut self.checkpoints, snapshot),
            )
        };
        if let Some(goal) = session
            .goal()
            .filter(|g| g.status() == goal::GoalStatus::Active)
            && let Some(error) = dependency_error.or_else(|| {
                (action == Some("get") && data.get("error").is_none())
                    .then(|| {
                        self.dispatcher
                            .check_completion_dependencies(session, &goal.snapshot())
                            .err()
                    })
                    .flatten()
            })
        {
            goal::tool::dependency_blocked(
                &mut data,
                &goal.snapshot(),
                self.dispatcher.external_actions(),
                self.dispatcher.report_workspace(),
                &error,
            );
        }
        diagnostics::enrich(&mut data);
        if let Some(goal) = changed {
            if let Some(checkpoints) = &self.checkpoints
                && let JournalAccess::Owned(journal, _) = &checkpoints.storage
            {
                let title = call
                    .arguments
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty());
                if let Some(title) = title.or_else(|| {
                    (call.arguments.get("action").and_then(Value::as_str) == Some("start"))
                        .then_some(goal.spec.outcome.as_str())
                }) {
                    journal.suggest_title(title);
                }
            }
            self.dispatcher.update_action_goal(&goal);
            if let Some(observe) = self.goal_observer {
                observe(goal);
            }
        }
        if data.get("error").is_none()
            && let Some(current) = session
                .goal()
                .filter(|g| g.status() == goal::GoalStatus::Active)
        {
            let revision = (current.id(), current.revision());
            match call.arguments.get("action").and_then(Value::as_str) {
                Some("start" | "continue" | "revise" | "progress" | "verify") => {
                    self.gate.engaged = true;
                    self.gate.candidate = None;
                    self.gate.blocker = None;
                }
                Some("complete") => {
                    self.gate.engaged = true;
                    self.gate.candidate = Some(revision);
                    self.gate.blocker = None;
                }
                Some("blocked") => {
                    self.gate.engaged = true;
                    self.gate.blocker = Some(revision);
                    self.gate.candidate = None;
                }
                _ => {}
            }
        }
        self.gate.observe(call, &data);
        (self.progress)(tool_summary(
            call,
            &data,
            None,
            started.elapsed().as_millis() as u64,
        ))?;
        Ok(ToolOutcome::Result {
            ok: data.get("error").is_none(),
            content: tool_content(&data),
        })
    }
}

impl<F> Host<'_, '_, F>
where
    F: for<'event> FnMut(Progress<'event>) -> io::Result<()> + Send,
{
    fn publish_goal(
        &mut self,
        session: &mut Session,
        goal: agentor_core::Goal,
    ) -> Result<(), String> {
        let snapshot = goal.snapshot();
        persist_goal(&mut self.checkpoints, &snapshot)?;
        session.set_goal(goal);
        self.dispatcher.update_action_goal(&snapshot);
        if let Some(observe) = self.goal_observer {
            observe(snapshot);
        }
        Ok(())
    }

    fn completion_eligible(
        &self,
        session: &Session,
        snapshot: &GoalSnapshot,
    ) -> Result<(), String> {
        self.dispatcher
            .check_completion_dependencies(session, snapshot)?;
        goal::gate::eligible(
            snapshot,
            self.dispatcher.external_actions(),
            self.dispatcher.report_workspace(),
        )
    }

    async fn invoke_logged(
        &mut self,
        call: &ToolCall,
        started: Instant,
    ) -> io::Result<ToolOutcome> {
        agentor_diagnostics::info!(event = "tool_started");
        capture_json(ArtifactKind::ToolArguments, &call.arguments);
        let mut changes = None;
        let mut diff = String::new();
        let mut published = false;
        let mut updates = self.dispatcher.mcp_progress.subscribe();
        let tracking = (!matches!(call.name.as_str(), "exec" | "shell"))
            .then(|| self.dispatcher.supervisor.tool(call));
        let events = matches!(call.name.as_str(), "process_wait" | "agent_wait")
            .then(|| self.dispatcher.wait_events());
        let wake = async {
            match events {
                Some(events) => events.next(self.input).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(wake);
        let result = {
            let operation =
                self.dispatcher
                    .dispatch_with_history(self.history.as_deref_mut(), call, |files| {
                        published |= files.iter().any(|file| {
                            !matches!(file.versions, agentor_tools::builtin::Versions::Unchanged)
                        });
                        if matches!(
                            call.name.as_str(),
                            "edit" | "write" | "apply_patch" | "apply_rename_symbol"
                        ) {
                            changes = Some(change_summary(files, &mut diff));
                        }
                    });
            tokio::pin!(operation);
            loop {
                tokio::select! {
                    biased;
                    result=&mut operation=>break result,
                    event=&mut wake=>break Ok(ToolOutput::Data(event)),
                    Ok(())=updates.changed(),if call.name.starts_with("mcp_")=>{
                        if let Some(op) = &tracking { op.activity(); }
                        (self.progress)(Progress::McpProgress(&updates.borrow_and_update()))?;
                    }
                }
            }
        };
        let data = match result {
            Ok(ToolOutput::Question(request)) => {
                use agentor_tools::builtin::QuestionRequest;
                match request {
                    QuestionRequest::Withdraw(id) => match self.input.withdraw(id) {
                        Ok(()) => json!({"status":"withdrawn","question_id":id}),
                        Err(err) => json!({"error":err.to_string()}),
                    },
                    QuestionRequest::Defer(ref question) if self.input.deferred_enabled() => {
                        match self.input.defer(question) {
                            Ok(id) => json!({"status":"pending","question_id":id}),
                            Err(err) => json!({"error":err.to_string()}),
                        }
                    }
                    QuestionRequest::Ask(question) | QuestionRequest::Defer(question) => {
                        agentor_diagnostics::info!(
                            event = "tool_finished",
                            status = "needs_input",
                            elapsed_ms = started.elapsed().as_millis() as u64
                        );
                        return Ok(ToolOutcome::Question(question));
                    }
                }
            }
            Ok(ToolOutput::Data(data)) => data,
            Err(HistoryDispatchError::BeforePublication(error)) => {
                let io_error = error.downcast_ref::<io::Error>().or_else(|| {
                    error
                        .source()
                        .and_then(|cause| cause.downcast_ref::<io::Error>())
                });
                agentor_diagnostics::warn!(event = "tool_failed", stage = "before_publication", io_kind = ?io_error.map(io::Error::kind), os_code = io_error.and_then(io::Error::raw_os_error));
                diagnostics::failure(call, error.as_ref())
            }
            Err(
                ref error @ HistoryDispatchError::AfterPublication {
                    ref path,
                    ref change_set,
                    ref source,
                },
            ) => {
                agentor_diagnostics::warn!(event = "tool_failed", stage = "after_publication", path = %path.display(), change_set_id = change_set.as_str(), retry_safe = false);
                (self.progress)(Progress::HistoryFailure(&error.to_string()))?;
                json!({
                    "status": "published",
                    "path": path.to_string_lossy(),
                    "change_set_id": change_set.as_str(),
                    "history_error": source.to_string(),
                    "retry_safe": false,
                })
            }
        };
        let mut data = data;
        diagnostics::enrich(&mut data);
        if published {
            self.gate.observe_publication();
        }
        self.gate.observe(call, &data);
        let ok = tool_succeeded(call, &data);
        if call.name.starts_with("team_") || call.name.starts_with("agent_") {
            let received = data["messages"]
                .as_array()
                .map_or_else(|| usize::from(!data["message"].is_null()), Vec::len);
            agentor_diagnostics::info!(event="team_operation", tool=%call.name, ok, received,
                unread=self.dispatcher.unread().ok(), attempt_id=data["attempt"]["id"].as_i64(),
                has_report=data["reply"].is_string(), stale=data["stale"].as_bool(), phase=data["phase"].as_str(), status=data["status"].as_str());
        }
        let content = tool_content(&data);
        (self.progress)(Progress::ToolDetail {
            id: &call.id,
            result: &content,
            diff: (!diff.is_empty()).then_some(&diff),
        })?;
        agentor_diagnostics::info!(
            event = "tool_finished",
            ok,
            result_bytes = content.len(),
            elapsed_ms = started.elapsed().as_millis() as u64
        );
        (self.progress)(tool_summary(
            call,
            &data,
            changes,
            started.elapsed().as_millis() as u64,
        ))?;
        if (call.name == "view_image"
            || crate::media::image_read(call)
            || call.name.starts_with("mcp_"))
            && let Some(refs) = data.get("agentor_images")
        {
            let images: Vec<_> = serde_json::from_value(refs.clone())?;
            (self.progress)(Progress::ToolImages {
                id: &call.id,
                images: &images,
            })?;
            return Ok(ToolOutcome::Media {
                content,
                ok,
                images,
            });
        }
        if let Some(tape) = self.timeline.as_deref_mut() {
            // В ленту — проводная форма результата (та же, что в историю модели):
            // JSON `data`, сериализованный в текст.
            tape.tool_result(
                &call.id,
                ok,
                &data.to_string(),
                started.elapsed().as_millis() as u64,
            );
        }
        Ok(ToolOutcome::Result { ok, content })
    }
}

fn tool_content(data: &Value) -> String {
    let content = data.to_string();
    capture(ArtifactKind::ToolResult, || content.as_bytes().to_vec());
    content
}

fn change_summary(
    files: &mut [agentor_tools::builtin::FileMutation],
    preview: &mut String,
) -> ToolSummary<'static> {
    use agentor_tools::builtin::Versions;
    let deadline = Instant::now() + std::time::Duration::from_millis(100);
    let mut total = Some((0, 0));
    let mut changed = 0;
    for file in files {
        if matches!(file.versions, Versions::Unchanged) {
            continue;
        }
        changed += 1;
        match &file.versions {
            Versions::Created(text) => {
                capture(ArtifactKind::FileAfter, || text.as_bytes().to_vec());
            }
            Versions::Edited { before, after } => {
                capture(ArtifactKind::FileBefore, || before.as_bytes().to_vec());
                capture(ArtifactKind::FileAfter, || after.as_bytes().to_vec());
            }
            _ => (),
        }
        append_diff(preview, file, deadline);
        total = total.and_then(|(added, removed)| {
            let (inserted, deleted) = match &mut file.versions {
                Versions::Created(text) => (text.lines().count(), 0),
                Versions::Deleted(file) => (0, version_text(file)?.lines().count()),
                Versions::Edited { before, after } => line_diff(before, after, deadline)?,
                Versions::Streamed(before, after) => {
                    line_diff(&version_text(before)?, &version_text(after)?, deadline)?
                }
                Versions::Moved { .. } | Versions::Unchanged => (0, 0),
            };
            Some((added + inserted, removed + deleted))
        });
    }
    ToolSummary::Changes {
        files: changed,
        lines: total,
    }
}

fn append_diff(
    preview: &mut String,
    file: &mut agentor_tools::builtin::FileMutation,
    deadline: Instant,
) {
    use agentor_tools::builtin::Versions;
    use std::fmt::Write;
    const LIMIT: usize = 24 * 1024;
    if preview.len() >= LIMIT || Instant::now() >= deadline {
        return;
    }
    let _ = writeln!(preview, "File: {}", file.path.display());
    let mut append = |before: &str, after: &str| {
        if before.len().max(after.len()) > 1024 * 1024 {
            preview.push_str("Diff unavailable for large file\n");
            return;
        }
        let changes = similar::TextDiff::configure()
            .deadline(deadline)
            .diff_lines(before, after);
        for group in changes.grouped_ops(2) {
            let (Some(first), Some(last)) = (group.first(), group.last()) else {
                continue;
            };
            let old = first.old_range().start..last.old_range().end;
            let new = first.new_range().start..last.new_range().end;
            let _ = writeln!(
                preview,
                "@@ -{},{} +{},{} @@",
                old.start + usize::from(!old.is_empty()),
                old.len(),
                new.start + usize::from(!new.is_empty()),
                new.len()
            );
            for change in group.iter().flat_map(|op| changes.iter_changes(op)) {
                if preview.len() >= LIMIT || Instant::now() >= deadline {
                    preview.push_str("… diff truncated\n");
                    return;
                }
                let marker = match change.tag() {
                    similar::ChangeTag::Insert => '+',
                    similar::ChangeTag::Delete => '-',
                    similar::ChangeTag::Equal => ' ',
                };
                let value = change.value();
                let end = value.floor_char_boundary(value.len().min(2048));
                let _ = writeln!(
                    preview,
                    "{marker}{}{}",
                    value[..end].trim_end_matches(['\r', '\n']),
                    if end < value.len() { " …" } else { "" }
                );
            }
        }
    };
    match &mut file.versions {
        Versions::Created(text) => append("", text),
        Versions::Edited { before, after } => append(before, after),
        Versions::Deleted(file) => match version_text(file) {
            Some(text) => {
                capture(ArtifactKind::FileBefore, || text.as_bytes().to_vec());
                append(&text, "");
            }
            None => preview.push_str("Text diff unavailable\n"),
        },
        Versions::Streamed(before, after) => match (version_text(before), version_text(after)) {
            (Some(before), Some(after)) => {
                capture(ArtifactKind::FileBefore, || before.as_bytes().to_vec());
                capture(ArtifactKind::FileAfter, || after.as_bytes().to_vec());
                append(&before, &after);
            }
            _ => preview.push_str("Text diff unavailable\n"),
        },
        Versions::Moved { destination, .. } => {
            let _ = writeln!(preview, "Moved to {}", destination.display());
        }
        Versions::Unchanged => (),
    }
}

fn version_text(file: &mut std::fs::File) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    const LIMIT: u64 = 1024 * 1024;
    if file.metadata().ok()?.len() > LIMIT {
        return None;
    }
    let position = file.stream_position().ok()?;
    file.rewind().ok()?;
    let mut text = String::new();
    let read = file.take(LIMIT + 1).read_to_string(&mut text);
    file.seek(SeekFrom::Start(position)).ok()?;
    read.ok()?;
    (text.len() as u64 <= LIMIT).then_some(text)
}

fn line_diff(before: &str, after: &str, deadline: Instant) -> Option<(usize, usize)> {
    use similar::{ChangeTag, TextDiff};
    if Instant::now() >= deadline {
        return None;
    }
    let diff = TextDiff::configure()
        .deadline(deadline)
        .diff_lines(before, after);
    let mut lines = (0, 0);
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => lines.0 += 1,
            ChangeTag::Delete => lines.1 += 1,
            ChangeTag::Equal => (),
        }
    }
    (Instant::now() < deadline).then_some(lines)
}

#[cfg(test)]
#[tokio::test]
async fn steering_at_stall_boundary_reaches_provider_once() {
    use agentor_core::{DeletionPolicy, PermissionMode, PermissionPolicy, WorkspaceTrust};
    use agentor_model::{
        AssistantMessage, FinishReason, ModelEvent, ModelRequest, ModelResponse, ModelStream,
    };

    #[derive(Default)]
    struct Provider(std::sync::Mutex<Vec<ModelRequest>>);
    impl ModelProvider for Provider {
        fn stream(&self, request: ModelRequest, _: CancellationToken) -> ModelStream {
            self.0.lock().unwrap().push(request);
            Box::pin(futures_util::stream::iter([Ok(ModelEvent::Completed(
                ModelResponse {
                    message: AssistantMessage {
                        content: Some("OK".into()),
                        tool_calls: vec![],
                    },
                    finish_reason: FinishReason::Stop,
                    usage: None,
                },
            ))]))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let workspace = agentor_tools::Workspace::new(dir.path()).unwrap();
    let mut dispatcher = Dispatcher::new(
        &workspace,
        PermissionPolicy::new(
            PermissionMode::ReadOnly,
            DeletionPolicy::Deny,
            WorkspaceTrust::Undecided,
        ),
    );
    let mut session = Session::new("fixture".into(), String::new(), vec![]);
    session.set_goal(agentor_core::Goal::new(
        agentor_core::GoalId(1),
        agentor_core::GoalSpec {
            outcome: "review the source".into(),
            constraints: vec![],
        },
    ));
    session.start_turn("start".into()).unwrap();
    let mut gate = goal::gate::Gate::default();
    gate.engaged = true;
    let input = crate::PendingInput::default();
    let mut host = Host {
        input: &input,
        dispatcher: &mut dispatcher,
        history: None,
        progress: |_: Progress<'_>| Ok(()),
        context: None,
        goal_observer: None,
        steering_observer: None,
        gate: &mut gate,
        yield_allowed: false,
        checkpoints: None,
        reconfigure: None,
        timeline: None,
    };
    let read = ToolCall {
        id: "read".into(),
        name: "read".into(),
        arguments: serde_json::from_value(json!({"path":"first.rs"})).unwrap(),
    };
    let result = json!({"lines":[{"number":1,"text":"unchanged"}]});
    for _ in 0..8 {
        host.gate.observe(&read, &result);
        host.before_model(&mut session).unwrap();
    }
    input
        .push(crate::InputKind::Next, "next task".into())
        .unwrap();
    input
        .push(crate::InputKind::Steer, "Use another file".into())
        .unwrap();
    host.gate.observe(&read, &result);
    let provider = Provider::default();
    let outcome = Turn::default()
        .advance(
            &mut session,
            &provider,
            &mut host,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(matches!(outcome, TurnOutcome::Finished(FinishReason::Stop)));
    let requests = provider.0.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]
            .messages
            .iter()
            .filter(|m| matches!(m, Message::Steering { content } if content == "Use another file"))
            .count(),
        1
    );
    assert!(
        !serde_json::to_string(&requests[0])
            .unwrap()
            .contains("next task")
    );
    assert_eq!(input.snapshot().1[0].kind, crate::InputKind::Next);
    assert!(input.unconfirmed().is_empty());

    session.continue_after_stop().unwrap();
    host.gate.observe(&read, &result);
    assert!(matches!(
        host.before_model(&mut session),
        Err(SessionError::NoProgress(_))
    ));
}

#[cfg(test)]
#[test]
fn failed_steering_checkpoint_reopens_as_unconfirmed_without_replay() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("session.db");
    let id = agentor_storage::SessionStore::open(&db)
        .unwrap()
        .register_session("test", None)
        .unwrap()
        .id;
    let root = agentor_workspace::WorkspaceRoot::new(dir.path()).unwrap();
    let workspace = agentor_tools::Workspace::new(dir.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, crate::tools::read_only_policy());
    let input = crate::PendingInput::default();
    input.restore(&db, id.clone()).unwrap();
    let steering = input
        .push(crate::InputKind::Steer, "recover me".into())
        .unwrap();
    let mut session = Session::new("original-model".into(), String::new(), vec![]);
    let mut journal = Journal::open(db.clone(), id.as_str(), root.clone()).unwrap();
    let (mut checkpoint, _) = Checkpoints::restore(Some(&mut journal), &mut session).unwrap();
    session.start_turn("original".into()).unwrap();
    checkpoint.save(&session, None).unwrap();
    // A concurrent checkpoint writer changes the CAS target before steering.
    let mut concurrent = Session::new("other".into(), String::new(), vec![]);
    concurrent.start_turn("other writer".into()).unwrap();
    Journal::open(db.clone(), id.as_str(), root.clone())
        .unwrap()
        .save(&concurrent)
        .unwrap();
    let mut host = Host {
        input: &input,
        dispatcher: &mut dispatcher,
        history: None,
        progress: |_: Progress<'_>| Ok(()),
        context: None,
        goal_observer: None,
        steering_observer: None,
        gate: &mut goal::gate::Gate::default(),
        timeline: None,
        checkpoints: Some(&mut checkpoint),
        yield_allowed: false,
        reconfigure: None,
    };
    assert!(host.before_model(&mut session).is_err());
    let restored = crate::PendingInput::default();
    restored.restore(&db, id.clone()).unwrap();
    assert!(restored.snapshot().0);
    assert_eq!(restored.unconfirmed()[0].id, steering);
    restored.pause(false);
    assert!(restored.guidance().unwrap().is_empty());
    let mut switched = Session::new("different-model".into(), String::new(), vec![]);
    let mut journal = Journal::open(db, id.as_str(), root).unwrap();
    Checkpoints::restore(Some(&mut journal), &mut switched).unwrap();
    assert_eq!(switched.model(), "different-model");
    assert!(
        switched
            .history()
            .unwrap()
            .iter()
            .any(|m| matches!(m, Message::User { content } if content == "other writer"))
    );
    assert!(
        !switched
            .history()
            .unwrap()
            .iter()
            .any(|m| matches!(m, Message::Steering { .. }))
    );
}

#[cfg(test)]
#[test]
fn wakeup_reattaches_only_an_active_assignment() {
    let mut session = Session::new("fixture".into(), String::new(), vec![]);
    session.set_goal(agentor_core::Goal::new(
        agentor_core::GoalId(1),
        agentor_core::GoalSpec {
            outcome: "review the source".into(),
            constraints: vec![],
        },
    ));
    let mut execution = Execution::default();
    assert!(!execution.yield_allowed);
    execution.resume_wakeup(&session);
    assert!(!execution.assignment_attached());
    session.goal_mut().unwrap().bind_assignment("review".into());
    execution.resume_wakeup(&session);
    assert!(execution.assignment_attached());
    let goal = session.goal_mut().unwrap();
    goal.complete(goal.revision()).unwrap();
    execution.resume_wakeup(&session);
    assert!(!execution.assignment_attached());
}

#[cfg(test)]
#[test]
fn line_stats_count_actual_insertions_and_deletions() {
    let deadline = Instant::now() + std::time::Duration::from_secs(1);
    assert_eq!(
        line_diff("keep\na\nb\nc\n", "keep\nnew\n", deadline),
        Some((1, 3))
    );
    assert_eq!(line_diff("one\n", "one\n", deadline), Some((0, 0)));
}

#[cfg(all(test, any(windows, unix)))]
#[tokio::test]
async fn nonzero_shell_exit_reaches_model_and_progress_as_failure() {
    use agentor_core::{DeletionPolicy, PermissionMode, PermissionPolicy, WorkspaceTrust};

    let directory = tempfile::tempdir().unwrap();
    let workspace = agentor_tools::Workspace::new(directory.path()).unwrap();
    let policy = PermissionPolicy::new(
        PermissionMode::Bypass,
        DeletionPolicy::Deny,
        WorkspaceTrust::Undecided,
    );
    let mut dispatcher = Dispatcher::new(&workspace, policy);
    dispatcher.attach_permissions(crate::permissions::PermissionRequests::default());
    let mut exit_code = None;
    let mut host = Host {
        input: &crate::PendingInput::default(),
        dispatcher: &mut dispatcher,
        history: None,
        context: None,
        goal_observer: None,
        steering_observer: None,
        checkpoints: None,
        reconfigure: None,
        gate: &mut goal::gate::Gate::default(),
        yield_allowed: false,
        timeline: None,
        progress: |event: Progress<'_>| {
            if let Progress::ToolSummary {
                summary:
                    ToolSummary::ProcessFailed {
                        status: "exited",
                        exit_code: code,
                    },
                ..
            } = event
            {
                exit_code = code;
            }
            Ok(())
        },
    };
    let call = ToolCall {
        id: "shell-exit".into(),
        name: "shell".into(),
        arguments: serde_json::from_value(json!({"script": "exit 7"})).unwrap(),
    };
    let ToolOutcome::Result { ok, content } = host.invoke(&call).await.unwrap() else {
        panic!("expected a shell result");
    };
    assert!(!ok);
    assert_eq!(
        serde_json::from_str::<Value>(&content).unwrap()["exit_code"],
        7
    );
    assert_eq!(exit_code, Some(7));
}

/// State of one turn, retained while it waits for user input.
pub struct Execution {
    pub(crate) input: crate::PendingInput,
    pub(crate) yield_allowed: bool,
    turn: Turn,
    gate: goal::gate::Gate,
    verified_goal: Option<agentor_core::Goal>,
    id: u64,
    external_actions: Option<ExternalActions>,
    context: Option<tokio::sync::watch::Sender<Option<agentor_core::ContextReport>>>,
    goal_observer: Option<Box<GoalObserver>>,
    steering_observer: Option<Box<SteeringObserver>>,
    pub(crate) reconfigure: Option<crate::runtime::PendingReconfigure>,
}

type GoalObserver = dyn Fn(GoalSnapshot) + Send + Sync;
type SteeringObserver =
    dyn Fn(std::sync::Arc<Vec<agentor_protocol::DialogueMessage>>) + Send + Sync;

fn persist_goal(
    checkpoints: &mut Option<&mut Checkpoints<'_>>,
    goal: &GoalSnapshot,
) -> Result<(), String> {
    match checkpoints {
        Some(checkpoints) => checkpoints
            .save_goal(goal)
            .map_err(|error| error.to_string()),
        None => Ok(()),
    }
}

#[derive(Default)]
pub(crate) struct TurnStorage<'a, 'journal> {
    pub history: Option<&'a mut FileHistory>,
    pub checkpoints: Option<&'a mut Checkpoints<'journal>>,
    /// Лента среды: наблюдения хода. Отказ записи не прерывает ход.
    pub timeline: Option<&'a mut TurnRecorder>,
}

impl Default for Execution {
    fn default() -> Self {
        static NEXT_TURN: AtomicU64 = AtomicU64::new(1);
        Self {
            turn: Turn::default(),
            yield_allowed: false,
            input: crate::PendingInput::default(),
            gate: goal::gate::Gate::default(),
            verified_goal: None,
            id: NEXT_TURN.fetch_add(1, Ordering::Relaxed),
            external_actions: None,
            context: None,
            goal_observer: None,
            steering_observer: None,
            reconfigure: None,
        }
    }
}

impl Execution {
    pub(crate) fn assignment_attached(&self) -> bool {
        self.gate.engaged
    }

    /// Called on a fresh execution only when the yielding turn was attached to this goal.
    pub(crate) fn resume_wakeup(&mut self, session: &Session) {
        self.gate.engaged = session
            .goal()
            .is_some_and(|g| g.status() == goal::GoalStatus::Active && g.has_assignment());
    }

    pub(crate) fn resume_assignment(&mut self, session: &Session, checkpoint: &QuestionCheckpoint) {
        self.gate.engaged = checkpoint.assignment_attached.unwrap_or_else(|| {
            session
                .goal()
                .is_some_and(agentor_core::Goal::has_assignment)
        });
        self.gate.candidate = None;
        self.gate.blocker = None;
    }

    pub(crate) fn take_verified_goal(&mut self) -> Option<agentor_core::Goal> {
        self.verified_goal.take()
    }

    pub(crate) fn set_goal_observer(
        &mut self,
        observe: impl Fn(GoalSnapshot) + Send + Sync + 'static,
    ) {
        self.goal_observer = Some(Box::new(observe));
    }

    pub(crate) fn set_steering_observer(
        &mut self,
        observe: impl Fn(std::sync::Arc<Vec<agentor_protocol::DialogueMessage>>) + Send + Sync + 'static,
    ) {
        self.steering_observer = Some(Box::new(observe));
    }

    pub(crate) fn set_context_observer(
        &mut self,
        context: tokio::sync::watch::Sender<Option<agentor_core::ContextReport>>,
    ) {
        self.context = Some(context);
    }

    pub(crate) fn set_external_actions(&mut self, actions: Option<ExternalActions>) {
        self.external_actions = actions;
    }

    /// Continues until the model finishes, requests input, or an error occurs.
    pub async fn advance(
        &mut self,
        session: &mut Session,
        provider: &dyn ModelProvider,
        dispatcher: &mut Dispatcher,
        storage: TurnStorage<'_, '_>,
        cancellation: &CancellationToken,
        progress: impl for<'event> FnMut(Progress<'event>) -> io::Result<()> + Send,
    ) -> Result<TurnOutcome, SessionError> {
        dispatcher.set_cancellation(cancellation);
        let provider = crate::media::WithImages(provider, dispatcher.media_store());
        session.set_summarizer(crate::compaction::before_model);
        dispatcher.set_external_actions(self.external_actions.clone());
        let mut host = Host {
            input: &self.input,
            dispatcher,
            history: storage.history,
            progress,
            context: self.context.as_ref(),
            goal_observer: self.goal_observer.as_deref(),
            steering_observer: self.steering_observer.as_deref(),
            checkpoints: storage.checkpoints,
            timeline: storage.timeline,
            gate: &mut self.gate,
            yield_allowed: self.yield_allowed,
            reconfigure: self.reconfigure.as_mut(),
        };
        let span =
            agentor_diagnostics::info_span!("turn", turn_id = self.id, model = session.model());
        async {
            let started = Instant::now();
            agentor_diagnostics::info!(event = "turn_advance_started");
            let outcome = async {
                loop {
                    host.update_yield_permission();
                    let outcome = self
                        .turn
                        .advance(session, &provider, &mut host, cancellation)
                        .await?;
                    let TurnOutcome::Finished(reason) = outcome else {
                        return Ok(outcome);
                    };
                    if reason == agentor_model::FinishReason::Stop
                        && host.dispatcher.yield_pending()
                    {
                        // A yield ends the turn, not the assignment.
                        return Ok(outcome);
                    }
                    let Some(current) = session
                        .goal()
                        .filter(|g| host.gate.engaged && g.status() == goal::GoalStatus::Active)
                    else {
                        agentor_diagnostics::info!(
                            event = "completion_gate",
                            decision = "no_active_assignment"
                        );
                        return Ok(outcome);
                    };
                    let snapshot = current.snapshot();
                    session.continue_after_stop()?;
                    check_cancellation(cancellation)?;
                    if reason != agentor_model::FinishReason::Stop {
                        return Err(SessionError::IncompleteAssignment(
                            "provider did not finish normally",
                        ));
                    }
                    let revision = (snapshot.id, snapshot.revision);
                    if host.gate.blocker == Some(revision) {
                        return Err(SessionError::IncompleteAssignment(REPORTED_BLOCKER));
                    }
                    let reason = if host.gate.candidate == Some(revision) {
                        match host.completion_eligible(session, &snapshot) {
                            Ok(()) => {
                                let mut next = agentor_core::Goal::from_snapshot(snapshot)
                                    .map_err(io::Error::other)?;
                                next.complete(revision.1).map_err(io::Error::other)?;
                                self.verified_goal = Some(next);
                                session.abort_turn()?; // Retains the complete boundary, including final text.
                                agentor_diagnostics::info!(
                                    event = "completion_gate",
                                    decision = "ready_to_commit",
                                    goal_id = revision.0.0,
                                    goal_revision = revision.1.0
                                );
                                return Ok(outcome);
                            }
                            Err(reason) => reason,
                        }
                    } else {
                        "the current assignment has no completion candidate".into()
                    };
                    host.gate.retry_stop(session, &reason);
                }
            }
            .await;
            let elapsed_ms = started.elapsed().as_millis() as u64;
            match &outcome {
                Ok(TurnOutcome::Finished(reason)) => {
                    agentor_diagnostics::info!(event = "turn_finished", ?reason, elapsed_ms)
                }
                Ok(TurnOutcome::NeedsInput { call_id, .. }) => agentor_diagnostics::info!(
                    event = "turn_waiting_for_input",
                    tool_call_id = call_id,
                    elapsed_ms
                ),
                Err(SessionError::Model(ModelError::Cancelled)) => {
                    agentor_diagnostics::info!(event = "turn_cancelled", elapsed_ms)
                }
                Err(error) => {
                    agentor_diagnostics::warn!(event = "turn_failed", error = %error, elapsed_ms)
                }
            }
            outcome
        }
        .instrument(span)
        .await
    }
}

/// Connects a live session to its exact last committed snapshot. Writes are
/// conditional; losing a write race never advances the baseline.
#[derive(Default)]
pub struct Checkpoints<'a> {
    storage: JournalAccess<'a>,
    last_id: u64,
    pub(crate) recoverable_attempt: Option<i64>,
}

#[derive(Default)]
enum JournalAccess<'a> {
    #[default]
    Disabled,
    Run(&'a mut Journal, Option<SessionPayload>),
    Owned(Journal, Option<SessionPayload>),
    Resume(&'a ExistingJournal, SessionPayload),
}

#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    #[error("saved session changed while running")]
    RunConflict,
    #[error("saved session changed while resuming")]
    ResumeConflict,
    #[error(transparent)]
    Storage(Box<dyn Error>),
}

impl<'a> Checkpoints<'a> {
    pub(crate) fn suggest_title(&mut self, title: &str) {
        match &mut self.storage {
            JournalAccess::Run(journal, _) => journal.suggest_title(title),
            JournalAccess::Owned(journal, _) => journal.suggest_title(title),
            JournalAccess::Disabled | JournalAccess::Resume(_, _) => {}
        }
    }

    pub(crate) fn commit_model(
        &mut self,
        session: &Session,
        changed: bool,
        store: &mut agentor_storage::SessionStore,
        workspace: &str,
        entry: &mut agentor_storage::SessionEntry,
    ) -> Result<(), Box<dyn Error>> {
        let JournalAccess::Owned(journal, expected) = &mut self.storage else {
            return Err("Missing session journal".into());
        };
        let replacement = changed
            .then(|| journal.switch_payload(session, agentor_protocol::QuestionId(self.last_id)))
            .transpose()?;
        store.switch_model(workspace, entry, expected.as_ref(), replacement.as_ref())?;
        if replacement.is_some() {
            *expected = replacement;
        }
        Ok(())
    }

    fn save_goal(&mut self, goal: &GoalSnapshot) -> Result<(), SaveError> {
        match &mut self.storage {
            JournalAccess::Disabled => (),
            JournalAccess::Run(journal, expected) => update_run_goal(journal, expected, goal)?,
            JournalAccess::Owned(journal, expected) => update_run_goal(journal, expected, goal)?,
            JournalAccess::Resume(journal, expected) => {
                *expected = journal
                    .update_goal(expected, goal)
                    .map_err(SaveError::Storage)?
                    .ok_or(SaveError::ResumeConflict)?;
            }
        }
        Ok(())
    }

    pub(crate) fn external_actions(
        &self,
        session: &Session,
        executor: Option<&str>,
        command_id: Option<CommandId>,
    ) -> Option<ExternalActions> {
        match &self.storage {
            JournalAccess::Disabled => None,
            JournalAccess::Run(journal, _) => {
                Some(journal.action_scope(session, executor, command_id))
            }
            JournalAccess::Owned(journal, _) => {
                Some(journal.action_scope(session, executor, command_id))
            }
            JournalAccess::Resume(journal, _) => {
                Some(journal.action_scope(session, executor, command_id))
            }
        }
    }

    pub(crate) fn begin_turn_attempt(
        &self,
        actions: &mut ExternalActions,
        question: Option<QuestionId>,
    ) -> Result<crate::journal::ExternalActionAttempt, crate::journal::ExternalActionError> {
        let expected = match &self.storage {
            JournalAccess::Disabled => None,
            JournalAccess::Run(_, expected) | JournalAccess::Owned(_, expected) => {
                expected.as_ref()
            }
            JournalAccess::Resume(_, expected) => Some(expected),
        };
        match (question, expected) {
            (Some(question), Some(expected)) => actions.begin_continuation(question, expected),
            _ => actions.begin_turn(question.is_some()),
        }
    }

    pub(crate) fn is_persistent(&self) -> bool {
        !matches!(self.storage, JournalAccess::Disabled)
    }

    pub(crate) fn recovery_lease(&self) -> Result<Option<std::fs::File>, crate::RuntimeError> {
        let JournalAccess::Owned(journal, _) = &self.storage else {
            return Ok(None);
        };
        journal
            .recovery_lease()
            .map(Some)
            .map_err(|error| crate::RuntimeError::Persistence(error.to_string()))
    }

    pub(crate) fn recovery_marker(&self) -> Option<crate::runtime::RecoveryMarker> {
        let JournalAccess::Owned(_, Some(payload)) = &self.storage else {
            return None;
        };
        #[derive(serde::Deserialize)]
        struct Recovery {
            desktop_recovery: Option<crate::runtime::RecoveryMarker>,
        }
        serde_json::from_slice::<Recovery>(&payload.bytes)
            .ok()?
            .desktop_recovery
    }

    pub(crate) fn set_recovery_marker(
        &mut self,
        marker: Option<crate::runtime::RecoveryMarker>,
    ) -> Result<(), SessionError> {
        if marker.is_none() && self.recovery_marker().is_none() {
            return Ok(());
        }
        let JournalAccess::Owned(journal, Some(expected)) = &mut self.storage else {
            return Ok(());
        };
        let replacement = journal
            .replace_recovery_marker(expected, marker.as_ref())
            .map_err(|error| SessionError::ToolBatchCheckpoint(error.to_string()))?
            .ok_or_else(|| SessionError::ToolBatchCheckpoint(SaveError::RunConflict.to_string()))?;
        *expected = replacement;
        Ok(())
    }

    pub fn restore(
        journal: Option<&'a mut Journal>,
        session: &mut Session,
    ) -> Result<(Self, Option<QuestionCheckpoint>), Box<dyn Error>> {
        let Some(journal) = journal else {
            return Ok((Self::default(), None));
        };
        let (checkpoint, expected) = journal.restore_for_run(session)?;
        let last_id = previous_question_id(expected.as_ref())?;
        Ok((
            Self {
                storage: JournalAccess::Run(journal, expected),
                last_id,
                recoverable_attempt: None,
            },
            checkpoint,
        ))
    }

    pub fn resume(
        journal: &'a ExistingJournal,
        session: &mut Session,
    ) -> Result<Option<(Self, QuestionCheckpoint)>, Box<dyn Error>> {
        let Some((checkpoint, expected)) = journal.restore_checkpoint(session)? else {
            return Ok(None);
        };
        let last_id = last_question_id(&expected)?.0;
        Ok(Some((
            Self {
                storage: JournalAccess::Resume(journal, expected),
                last_id,
                recoverable_attempt: None,
            },
            checkpoint,
        )))
    }

    pub(crate) fn restore_owned(
        journal: Option<Journal>,
        session: &mut Session,
    ) -> Result<(Checkpoints<'static>, Option<QuestionCheckpoint>), Box<dyn Error>> {
        let Some(journal) = journal else {
            return Ok((Checkpoints::default(), None));
        };
        let (checkpoint, expected) = journal.restore_for_run(session)?;
        let last_id = previous_question_id(expected.as_ref())?;
        Ok((
            Checkpoints {
                storage: JournalAccess::Owned(journal, expected),
                last_id,
                recoverable_attempt: None,
            },
            checkpoint,
        ))
    }

    /// Returns whether persistence is enabled. A resume adapter does one save before exiting.
    pub fn save(
        &mut self,
        session: &Session,
        checkpoint: Option<&QuestionCheckpoint>,
    ) -> Result<bool, SaveError> {
        self.save_with_capture(session, checkpoint, None)
    }

    fn save_with_capture(
        &mut self,
        session: &Session,
        checkpoint: Option<&QuestionCheckpoint>,
        capture: Option<(&[u8; 32], &str, &[u8])>,
    ) -> Result<bool, SaveError> {
        let last_id = checkpoint.map_or(self.last_id, |checkpoint| {
            self.last_id.max(checkpoint.question.id.0)
        });
        let saved = match &mut self.storage {
            JournalAccess::Disabled => false,
            JournalAccess::Run(journal, expected) => save_run(
                journal,
                expected,
                session,
                checkpoint,
                QuestionId(last_id),
                capture,
            )?,
            JournalAccess::Owned(journal, expected) => save_run(
                journal,
                expected,
                session,
                checkpoint,
                QuestionId(last_id),
                capture,
            )?,
            JournalAccess::Resume(journal, expected) => {
                let published = journal
                    .save_and_return_payload_with_last_question_id(
                        session,
                        checkpoint,
                        expected,
                        QuestionId(last_id),
                        capture,
                    )
                    .map_err(SaveError::Storage)?
                    .ok_or(SaveError::ResumeConflict)?;
                *expected = published;
                true
            }
        };
        self.last_id = last_id;
        Ok(saved)
    }

    pub(crate) fn capture_outbox(&self) -> Option<crate::journal::CaptureOutbox<'_>> {
        match &self.storage {
            JournalAccess::Disabled => None,
            JournalAccess::Run(journal, _) => Some(journal.capture_outbox()),
            JournalAccess::Owned(journal, _) => Some(journal.capture_outbox()),
            JournalAccess::Resume(journal, _) => Some(journal.capture_outbox()),
        }
    }

    pub(crate) fn finish_turn(
        &mut self,
        session: &mut Session,
        cancellation: &CancellationToken,
        verified_goal: Option<agentor_core::Goal>,
        finish_reason: agentor_model::FinishReason,
        dispatcher: &Dispatcher,
    ) -> Result<Option<String>, FinishError> {
        check_cancellation(cancellation)?;
        let intent = if finish_reason == agentor_model::FinishReason::Stop {
            dispatcher.prepare_memory(session.history()?, cancellation)
        } else {
            None
        };
        let payload = intent
            .as_ref()
            .filter(|_| self.is_persistent())
            .and_then(|intent| {
                serde_json::to_vec(intent)
                    .inspect_err(|_| {
                        agentor_diagnostics::warn!(
                            event = "memory_capture_failed",
                            stage = "outbox_encode"
                        )
                    })
                    .ok()
                    .map(|bytes| (&intent.scope, intent.turn.as_str(), bytes))
            });
        let result = self.finish_with_capture(
            session,
            cancellation,
            verified_goal,
            payload
                .as_ref()
                .map(|(scope, turn, bytes)| (*scope, *turn, bytes.as_slice())),
        )?;
        if !self.is_persistent()
            && let Some(intent) = intent
        {
            dispatcher.enqueue_unsaved_memory(intent, cancellation);
        }
        if finish_reason == agentor_model::FinishReason::Stop {
            dispatcher.resume_memory(self.capture_outbox(), cancellation);
        }
        Ok(result)
    }

    fn finish_with_capture(
        &mut self,
        session: &mut Session,
        cancellation: &CancellationToken,
        verified_goal: Option<agentor_core::Goal>,
        capture: Option<(&[u8; 32], &str, &[u8])>,
    ) -> Result<Option<String>, FinishError> {
        let Some(Message::Assistant(message)) = session.history()?.last() else {
            return Err(SessionError::InvalidResponse.into());
        };
        let text = message.content.clone();
        check_cancellation(cancellation)?;
        let previous = verified_goal.and_then(|goal| session.set_goal(goal));
        if let Err(error) = self.save_with_capture(session, None, capture) {
            if let Some(goal) = previous {
                session.set_goal(goal);
            }
            return Err(error.into());
        }
        Ok(text)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FinishError {
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Save(#[from] SaveError),
}

fn previous_question_id(payload: Option<&SessionPayload>) -> Result<u64, serde_json::Error> {
    Ok(payload
        .map(last_question_id)
        .transpose()?
        .map_or(0, |id| id.0))
}

fn update_run_goal(
    journal: &Journal,
    expected: &mut Option<SessionPayload>,
    goal: &GoalSnapshot,
) -> Result<(), SaveError> {
    let current = expected.as_ref().ok_or(SaveError::RunConflict)?;
    let published = journal
        .update_goal(current, goal)
        .map_err(SaveError::Storage)?
        .ok_or(SaveError::RunConflict)?;
    *expected = Some(published);
    Ok(())
}

fn save_run(
    journal: &Journal,
    expected: &mut Option<SessionPayload>,
    session: &Session,
    checkpoint: Option<&QuestionCheckpoint>,
    last_id: QuestionId,
    capture: Option<(&[u8; 32], &str, &[u8])>,
) -> Result<bool, SaveError> {
    let published = journal
        .save_run_and_return_payload_with_last_question_id(
            session,
            checkpoint,
            expected.as_ref(),
            last_id,
            capture,
        )
        .map_err(SaveError::Storage)?
        .ok_or(SaveError::RunConflict)?;
    *expected = Some(published);
    Ok(true)
}

/// Assigns the next question ID and saves the question before clients can see it.
pub fn checkpoint_question(
    session: &Session,
    checkpoints: &mut Checkpoints<'_>,
    call_id: String,
    mut question: agentor_protocol::Question,
    assignment_attached: bool,
    skill_activation: Option<(String, String)>,
) -> Result<(QuestionCheckpoint, bool), QuestionCheckpointError> {
    let id = QuestionId(
        checkpoints
            .last_id
            .checked_add(1)
            .ok_or(QuestionCheckpointError::IdLimit)?,
    );
    question.id = id;
    let checkpoint = QuestionCheckpoint {
        tool_call_id: call_id,
        question,
        answer: None,
        assignment_attached: Some(assignment_attached),
        skill_activation,
    };
    let saved = checkpoints.save(session, Some(&checkpoint))?;
    agentor_diagnostics::info!(
        event = "question_checkpointed",
        question_id = id.0,
        tool_call_id = checkpoint.tool_call_id,
        persisted = saved
    );
    Ok((checkpoint, saved))
}

#[derive(Debug, thiserror::Error)]
pub enum QuestionCheckpointError {
    #[error("question ID limit reached")]
    IdLimit,
    #[error(transparent)]
    Save(#[from] SaveError),
}

/// Validates and records an answer before the pending tool call consumes it.
pub fn record_answer(
    session: &Session,
    checkpoints: &mut Checkpoints<'_>,
    checkpoint: &mut QuestionCheckpoint,
    response: AnswerQuestion,
) -> Result<(), Box<dyn Error>> {
    if checkpoint.answer.is_some() {
        return Err(io::Error::other("question already has an answer").into());
    }
    checkpoint.question.validate_answer(&response)?;
    let answered = QuestionCheckpoint {
        tool_call_id: checkpoint.tool_call_id.clone(),
        question: checkpoint.question.clone(),
        answer: Some(SavedAnswer::from(response.answer)),
        assignment_attached: checkpoint.assignment_attached,
        skill_activation: checkpoint.skill_activation.clone(),
    };
    let saved = checkpoints.save(session, Some(&answered))?;
    agentor_diagnostics::info!(
        event = "question_answer_recorded",
        question_id = answered.question.id.0,
        tool_call_id = answered.tool_call_id,
        persisted = saved
    );
    *checkpoint = answered;
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum ContinueError {
    #[error("saved question has no recorded answer")]
    NoAnswer,
    #[error("could not encode saved question answer")]
    AnswerEncoding(#[from] serde_json::Error),
    #[error(transparent)]
    Session(#[from] SessionError),
}

/// Replays a recorded answer. After restoring from disk, the remaining calls
/// from the original batch are interrupted instead of being replayed blindly.
pub(crate) fn recover_question(
    session: &mut Session,
    checkpoint: &QuestionCheckpoint,
    restored: bool,
    cancellation: &CancellationToken,
    interrupted: Option<i64>,
) -> Result<(), ContinueError> {
    let answer = checkpoint.answer.as_ref().ok_or(ContinueError::NoAnswer)?;
    let mut content = serde_json::to_value(answer)?;
    if let Some(id) = interrupted {
        content = json!({"saved_answer":content,"recovery":format!("Attempt #{id} was interrupted. Operations may already have run. Inspect session actions and actual state; do not repeat uncertain operations.")});
    }
    check_cancellation(cancellation)?;
    session.submit_result(ToolResult {
        images: vec![],
        tool_call_id: checkpoint.tool_call_id.clone(),
        content: content.to_string(),
    })?;
    while let Some(call) = session
        .next_tool()
        .filter(|_| restored || interrupted.is_some())
    {
        check_cancellation(cancellation)?;
        agentor_diagnostics::info!(
            event = "saved_tool_call_skipped",
            tool_call_id = call.id,
            tool = call.name
        );
        session.submit_result(ToolResult {
            images: vec![],
            tool_call_id: call.id.clone(),
            content: json!({"error": "interrupted"}).to_string(),
        })?;
    }
    agentor_diagnostics::info!(
        event = "question_continued",
        question_id = checkpoint.question.id.0,
        tool_call_id = checkpoint.tool_call_id,
        restored
    );
    Ok(())
}

pub fn check_cancellation(cancellation: &CancellationToken) -> Result<(), SessionError> {
    if cancellation.is_cancelled() {
        return Err(ModelError::Cancelled.into());
    }
    Ok(())
}

/// Ends a failed turn without retrying tools, preserving its consistent prefix.
pub fn abort_and_save(
    session: &mut Session,
    checkpoints: &mut Checkpoints<'_>,
) -> Result<(), Box<dyn Error>> {
    session.interrupt_turn()?;
    checkpoints.save(session, None)?;
    Ok(())
}

pub(crate) fn completed(
    text: Option<String>,
    reason: agentor_model::FinishReason,
) -> CommandResult {
    use agentor_model::FinishReason as ModelReason;
    let finish_reason = match reason {
        ModelReason::Stop => FinishReason::Stop,
        ModelReason::ToolCalls => FinishReason::ToolCalls,
        ModelReason::Length => FinishReason::Length,
        ModelReason::ContentFilter => FinishReason::ContentFilter,
        ModelReason::Other => FinishReason::Other,
    };
    CommandResult::Completed {
        text,
        finish_reason,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OneShotError {
    #[error(transparent)]
    ActionJournal(#[from] crate::journal::ExternalActionError),
    #[error("could not restore saved session")]
    Restore,
    #[error("saved session is awaiting interactive question resolution")]
    WaitingForAnswer,
    #[error("saved session has no question checkpoint")]
    NoCheckpoint,
    #[error(transparent)]
    Continue(ContinueError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Save(SaveError),
    #[error(transparent)]
    Checkpoint(QuestionCheckpointError),
    #[error(transparent)]
    Catalog(#[from] crate::tools::SetPermissionModeError),
}

/// Starting point for single-turn clients. A saved reply is resumed without
/// running the remaining tools from the restored batch.
pub enum OneShot<'a> {
    Send {
        images: Vec<agentor_model::ImageRef>,
        prompt: String,
        journal: Option<&'a mut Journal>,
    },
    Resume(&'a ExistingJournal),
}

/// Journals a new prompt before model I/O, then conditionally publishes the result.
/// Cancellation retains an admitted prompt. A writer racing this turn
/// can prevent publication but cannot undo operations that already ran.
pub async fn run_once(
    mut session: Session,
    provider: &dyn ModelProvider,
    dispatcher: &mut Dispatcher,
    input: OneShot<'_>,
    cancellation: &CancellationToken,
    progress: impl for<'event> FnMut(Progress<'event>) -> io::Result<()> + Send,
) -> Result<CommandResult, OneShotError> {
    check_cancellation(cancellation)?;
    // The dispatcher owns the catalog: host tools (goal, MCP) are part of it,
    // and a session prepared without the dispatcher must not lose them.
    dispatcher.install_catalog(&mut session)?;
    let continuing = matches!(input, OneShot::Resume(_));
    let (mut checkpoints, checkpoint, new_prompt) = match input {
        OneShot::Send {
            prompt,
            journal,
            images,
        } => {
            let (checkpoints, pending) =
                Checkpoints::restore(journal, &mut session).map_err(|_| OneShotError::Restore)?;
            dispatcher.resume_memory(checkpoints.capture_outbox(), cancellation);
            if pending.as_ref().is_some_and(|q| q.answer.is_none()) {
                return Err(OneShotError::WaitingForAnswer);
            }
            (checkpoints, pending, Some((prompt, images)))
        }
        OneShot::Resume(journal) => {
            let restored =
                Checkpoints::resume(journal, &mut session).map_err(|_| OneShotError::Restore)?;
            dispatcher.resume_memory(Some(journal.capture_outbox()), cancellation);
            let (checkpoints, checkpoint) = restored.ok_or(OneShotError::NoCheckpoint)?;
            if checkpoint.answer.is_none() {
                return Err(OneShotError::Continue(ContinueError::NoAnswer));
            }
            (checkpoints, Some(checkpoint), None)
        }
    };
    let mut actions = checkpoints.external_actions(&session, None, None);
    let attempt = actions
        .as_mut()
        .map(|actions| {
            checkpoints.begin_turn_attempt(actions, checkpoint.as_ref().map(|q| q.question.id))
        })
        .transpose()?;
    let mut invoked_tool = false;
    let mut progress = progress;
    let mut result = async {
        if let Some(checkpoint) = &checkpoint {
            recover_question(
                &mut session,
                checkpoint,
                true,
                cancellation,
                attempt.as_ref().and_then(|a| a.interrupted()),
            )
            .map_err(|error| match error {
                ContinueError::Session(error) => OneShotError::Session(error),
                error => OneShotError::Continue(error),
            })?;
        }
        let continuing = new_prompt.is_none();
        if let Some((prompt, images)) = new_prompt {
            check_cancellation(cancellation)?;
            if checkpoint.is_some() {
                session.interrupt_turn()?;
            }
            session.start_with_images(prompt, images)?;
            checkpoints
                .save(&session, None)
                .map_err(OneShotError::Save)?;
            check_cancellation(cancellation)?;
        }
        if continuing
            && let Some(activation) = checkpoint.as_ref().and_then(|c| c.skill_activation.clone())
        {
            dispatcher.activate_skill(activation);
        }
        let mut execution = Execution::default();
        if let Some(checkpoint) = &checkpoint {
            execution.resume_assignment(&session, checkpoint);
        }
        execution.set_external_actions(actions);
        match execution
            .advance(
                &mut session,
                provider,
                dispatcher,
                TurnStorage {
                    history: None,
                    checkpoints: Some(&mut checkpoints),
                    timeline: None,
                },
                cancellation,
                |event| {
                    invoked_tool |= matches!(event, Progress::ToolStarted { .. });
                    progress(event)
                },
            )
            .await?
        {
            TurnOutcome::Finished(finish_reason) => {
                let text = checkpoints
                    .finish_turn(
                        &mut session,
                        cancellation,
                        execution.take_verified_goal(),
                        finish_reason,
                        dispatcher,
                    )
                    .map_err(|error| match error {
                        FinishError::Save(error) => OneShotError::Save(error),
                        FinishError::Session(error) => OneShotError::Session(error),
                    })?;
                Ok(completed(text, finish_reason))
            }
            TurnOutcome::NeedsInput { call_id, question } => {
                check_cancellation(cancellation)?;
                let (checkpoint, _) = checkpoint_question(
                    &session,
                    &mut checkpoints,
                    call_id,
                    question,
                    execution.assignment_attached(),
                    dispatcher.skill_activation(),
                )
                .map_err(OneShotError::Checkpoint)?;
                Ok(CommandResult::WaitingForAnswer(checkpoint.question))
            }
        }
    }
    .await;
    if matches!(
        result,
        Err(OneShotError::Session(
            SessionError::IncompleteAssignment(_) | SessionError::NoProgress(_)
        ))
    ) && let Err(error) = abort_and_save(&mut session, &mut checkpoints)
    {
        result = Err(OneShotError::Save(SaveError::Storage(error)));
    }
    if let Some(attempt) = attempt {
        use crate::journal::ExternalActionStatus as Status;
        let status = match &result {
            Ok(CommandResult::Completed { .. }) => Some(Status::Completed),
            Ok(CommandResult::WaitingForAnswer(_)) => Some(Status::NeedsInput),
            Err(OneShotError::Session(
                SessionError::IncompleteAssignment(_) | SessionError::NoProgress(_),
            )) => Some(Status::Failed),
            Err(_) if continuing && invoked_tool => Some(Status::EffectsUnconfirmed),
            Err(OneShotError::Session(SessionError::Model(ModelError::Cancelled))) => {
                Some(Status::Cancelled)
            }
            Err(
                OneShotError::Save(_)
                | OneShotError::Checkpoint(_)
                | OneShotError::Session(SessionError::ToolBatchCheckpoint(_)),
            ) => None,
            Err(_) => Some(Status::Failed),
        };
        if let Some(status) = status {
            attempt.finish_turn(status);
        }
    }
    result
}
