//! Shared turn execution and checkpoint handling for runtime adapters.

mod diagnostics;
mod recovery;
mod session_log;

use std::{
    io,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

pub(crate) use recovery::resumable_model_step;
pub(crate) use session_log::ResultDetail;
pub use session_log::{RestoreError, SaveError, SessionLog};

pub(crate) const REPORTED_BLOCKER: &str = "agent reported a blocker; see the turn history";

use agentor_core::{Session, SessionError, ToolOutcome, Turn, TurnEvent, TurnHost, TurnOutcome};
use agentor_diagnostics::Instrument;
use agentor_diagnostics::{ArtifactKind, capture, capture_json};
use agentor_model::{CancellationToken, Message, ModelError, ModelProvider, ToolCall, ToolResult};
use agentor_protocol::{ActivatedSkill, CommandResult, FinishReason, ResumePoint, ToolSummary};
use serde_json::{Value, json};

use crate::{
    file_history::FileHistory,
    goal::{self, GoalSnapshot},
    session_store::{ExternalActions, QuestionCheckpoint, SessionTape},
    tools::{Dispatcher, HistoryDispatchError, ToolOutput},
};

/// The few words a client shows for a result. `None` when the call says it all.
fn tool_summary(
    call: &ToolCall,
    data: &Value,
    changes: Option<ToolSummary>,
    elapsed_ms: u64,
) -> Option<ToolSummary> {
    let error = |message: &str| ToolSummary::Error {
        message: message.to_owned(),
    };
    Some(
        if let Some(message) = data.get("error").and_then(Value::as_str) {
            error(message)
        } else if let Some(message) = data.get("history_error").and_then(Value::as_str) {
            error(&format!(
                "Published, but not in the undo history: {message}"
            ))
        } else if data["status"] == "publication_failed" {
            error("Patch was only partially applied")
        } else if process_failed(call, data) {
            ToolSummary::ProcessFailed {
                status: data["status"].as_str().unwrap_or("failed").to_owned(),
                exit_code: data["exit_code"].as_i64(),
            }
        } else if let Some(changes) = changes {
            changes
        } else if matches!(call.name.as_str(), "shell" | "exec") {
            ToolSummary::Process {
                id: data["id"].as_u64(),
                elapsed_ms,
            }
        } else if let Some(count) = result_count(&call.name, data) {
            count
        } else if let (Some(status), Some(path)) = (data["status"].as_str(), data["path"].as_str())
        {
            ToolSummary::File {
                status: status.to_owned(),
                path: path.to_owned(),
            }
        } else {
            return None;
        },
    )
}

fn result_count(name: &str, data: &Value) -> Option<ToolSummary> {
    let list = |fields: &[&str]| fields.iter().find_map(|field| data[*field].as_array());
    let (items, unit) = match name {
        "read" if data["entries"].is_array() => (list(&["entries"])?, "entries"),
        "read" => (list(&["lines"])?, "lines"),
        "read_batch" => (list(&["results"])?, "files"),
        "grep" => match list(&["paths", "counts"]) {
            Some(files) => (files, "files"),
            None => (list(&["lines"])?, "matches"),
        },
        "glob" => (list(&["paths"])?, "files"),
        "project_map" => (list(&["files"])?, "files"),
        "symbols" => (list(&["symbols"])?, "declarations"),
        "references" | "definitions" => (list(&["result"])?, "locations"),
        "diagnostics" => (list(&["result"])?, "issues"),
        "semantic_search" => (list(&["matches"])?, "passages"),
        "web_search" => (list(&["results"])?, "results"),
        "github_search_repos" => (list(&["repositories"])?, "repositories"),
        "memory_search" => (list(&["entries"])?, "entries"),
        "skills_list" => (list(&["skills"])?, "skills"),
        "artifact_list" => (list(&["artifacts"])?, "artifacts"),
        "tool_search" => (list(&["loaded"])?, "tools"),
        "tool_list" | "mcp_tools" => (list(&["tools"]).or_else(|| data.as_array())?, "tools"),
        "git_log" => (list(&["commits"])?, "commits"),
        "git_worktrees" => (list(&["worktrees"])?, "worktrees"),
        "mcp_servers" => (list(&["servers"]).or_else(|| data.as_array())?, "servers"),
        "mcp_resources" => (
            list(&["resources"]).or_else(|| data.as_array())?,
            "resources",
        ),
        "mcp_prompts" => (list(&["prompts"]).or_else(|| data.as_array())?, "prompts"),
        _ => return None,
    };
    Some(ToolSummary::Count {
        // Search results carry the lines around a match too.
        count: items.iter().filter(|item| item["matched"] != false).count(),
        unit: unit.to_owned(),
        partial: data["truncated"] == true
            || ["next_line", "next_after", "next_offset", "next_page"]
                .iter()
                .any(|key| !data[*key].is_null()),
    })
}

fn tool_succeeded(call: &ToolCall, data: &Value) -> bool {
    data.get("error").is_none()
        && data.get("history_error").is_none()
        && data["status"] != "publication_failed"
        && !process_failed(call, data)
        && data.get("isError").and_then(Value::as_bool) != Some(true)
}

fn process_failed(call: &ToolCall, data: &Value) -> bool {
    matches!(
        call.name.as_str(),
        "exec" | "shell" | "process_output" | "process_wait"
    ) && data["success"].as_bool() == Some(false)
}

/// What a turn is doing between its records, for the session's live state.
pub(crate) enum Activity<'a> {
    /// The model or a tool made progress: whatever was awaited is over.
    Advanced,
    Compacting,
    McpProgress(&'a str),
    ToolStarted(&'a ToolCall),
    ToolFinished,
}

type ActivityObserver<'a> = dyn Fn(Activity<'_>) + Send + Sync + 'a;

struct Host<'a> {
    input: &'a crate::PendingInput,
    dispatcher: &'a mut Dispatcher,
    history: Option<&'a mut FileHistory>,
    activity: &'a ActivityObserver<'a>,
    context: Option<&'a tokio::sync::watch::Sender<Option<agentor_core::ContextReport>>>,
    goal_observer: Option<&'a GoalObserver>,
    gate: &'a mut goal::gate::Gate,
    yield_allowed: bool,
    log: Option<&'a mut SessionLog>,
    reconfigure: Option<&'a mut crate::runtime::PendingReconfigure>,
    mode: Option<&'a crate::runtime::LiveMode>,
}

impl Host<'_> {
    /// Records what clients show of a result, before the dialogue takes it.
    fn describe(&mut self, call: &ToolCall, summary: Option<ToolSummary>, diff: String) {
        if let Some(log) = self.log.as_deref_mut() {
            log.describe_result(
                &call.id,
                ResultDetail {
                    summary,
                    diff: (!diff.is_empty()).then_some(diff),
                },
            );
        }
    }

    fn update_yield_permission(&mut self) {
        self.dispatcher
            .set_yield_allowed(self.yield_allowed && self.gate.candidate.is_none());
    }
}

impl TurnHost for Host<'_> {
    fn before_tools(&mut self, session: &mut Session) -> Result<(), SessionError> {
        if let Some(mode) = self.mode {
            let mode = crate::runtime::read_mode(mode).map_err(io::Error::other)?;
            self.dispatcher
                .set_permission_mode(session, mode)
                .map_err(io::Error::other)?;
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
        // The provider of this request is final. State the conditions it runs
        // under; the tool calls of its response read the same projection.
        if let Some(origin) = self
            .reconfigure
            .as_deref()
            .and_then(|reconfigure| reconfigure.applied_origin())
            && origin != self.dispatcher.origin()
        {
            self.dispatcher.set_origin(origin.clone());
            // Reconfiguration installs the prepared catalog, which may have
            // been built before the operator changed access.
            self.dispatcher
                .install_catalog(session)
                .map_err(io::Error::other)?;
        }
        let projection = self.dispatcher.session_projection();
        // An open proposal made under other conditions is stale now.
        let conditions = agentor_tools_host::next_model::Conditions::of(&projection);
        self.dispatcher.next_model().observe(&conditions);
        // A one-time model leaves the conversation's own conditions in place.
        if projection.model.source != agentor_protocol::ModelSource::Once {
            self.dispatcher.settings().observe(&conditions);
        }
        let informs = self.dispatcher.origin().control.informs();
        let rewind_source = self.log.as_deref().and_then(SessionLog::rewind_source);
        if informs || rewind_source.is_some() {
            let mut facts = if informs {
                crate::situation::live_facts(&projection, &crate::situation::utc_date())
            } else {
                Vec::new()
            };
            if let Some(source) = rewind_source {
                facts.push(agentor_core::EnvironmentFact::new(
                    "rewind",
                    format!("dialogue branched from session #{source}; workspace files and effects were not reverted and may reflect later work"),
                ));
            }
            session.set_environment(facts);
        }
        if let Some(log) = &mut self.log
            && session.history_for_save().is_ok()
        {
            log.step_started(|| ResumePoint {
                model: session.model().to_owned(),
                policy: format!("{:?}", self.dispatcher.policy()),
                assignment: self.gate.engaged,
                skill: self
                    .dispatcher
                    .skill_activation()
                    .map(|(id, instructions)| ActivatedSkill { id, instructions }),
            })?;
        }
        Ok(replacement)
    }

    fn before_model(&mut self, session: &mut Session) -> Result<(), SessionError> {
        self.before_tools(session)?;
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
        let guidance = self.input.admit_guidance(
            |guidance| -> Result<_, SessionError> {
                for item in guidance {
                    session.steer_with_images(item.text.clone(), item.images.clone())?;
                    if let Some(log) = self.log.as_deref_mut() {
                        log.steering_admitted(&item.text, &item.images)?;
                    }
                }
                Ok(())
            },
            |()| {},
        )?;
        self.gate
            .before_model_with_input(session, !guidance.is_empty())?;
        self.dispatcher.refresh_skills(session);
        Ok(())
    }

    fn context_report(&mut self, report: agentor_core::ContextReport) {
        if let Some(context) = self.context {
            context.send_replace(Some(report));
        }
    }

    fn event(&mut self, event: TurnEvent<'_>) -> io::Result<()> {
        if let Some(log) = self.log.as_deref_mut() {
            log.observe(&event).map_err(io::Error::other)?;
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
        (self.activity)(match event {
            TurnEvent::TextDelta(_) | TurnEvent::ReasoningDelta(_) | TurnEvent::ModelStepEnded => {
                Activity::Advanced
            }
            TurnEvent::Compacting => Activity::Compacting,
            TurnEvent::ToolStarted(call) => Activity::ToolStarted(call),
            TurnEvent::ToolFinished { .. } => Activity::ToolFinished,
            TurnEvent::StepAccepted(_)
            | TurnEvent::ResultSubmitted { .. }
            | TurnEvent::Compacted(_) => return Ok(()),
        });
        Ok(())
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
                self.describe(call, tool_summary(call, &data, None, 0), String::new());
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
                        .map(|attempts| attempts.actions())
                        .transpose()
                        .map_err(io::Error::other)?
                        .and_then(|actions| actions.last().map(|action| action.number()));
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
                |snapshot: &GoalSnapshot| save_goal(&mut self.log, snapshot),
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
            if let Some(log) = &self.log {
                let title = call
                    .arguments
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty());
                if let Some(title) = title.or_else(|| {
                    (call.arguments.get("action").and_then(Value::as_str) == Some("start"))
                        .then_some(goal.spec.outcome.as_str())
                }) {
                    log.suggest_title(title);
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
        let elapsed = started.elapsed().as_millis() as u64;
        self.describe(
            call,
            tool_summary(call, &data, None, elapsed),
            String::new(),
        );
        Ok(ToolOutcome::Result {
            ok: data.get("error").is_none(),
            content: tool_content(&data),
        })
    }
}

impl Host<'_> {
    fn publish_goal(
        &mut self,
        session: &mut Session,
        goal: agentor_core::Goal,
    ) -> Result<(), String> {
        let snapshot = goal.snapshot();
        save_goal(&mut self.log, &snapshot)?;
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
                        (self.activity)(Activity::McpProgress(&updates.borrow_and_update()));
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
            Err(HistoryDispatchError::AfterPublication {
                path,
                change_set,
                source,
            }) => {
                agentor_diagnostics::warn!(event = "tool_failed", stage = "after_publication", path = %path.display(), change_set_id = change_set.as_str(), retry_safe = false);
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
        agentor_diagnostics::info!(
            event = "tool_finished",
            ok,
            result_bytes = content.len(),
            elapsed_ms = started.elapsed().as_millis() as u64
        );
        let elapsed = started.elapsed().as_millis() as u64;
        self.describe(call, tool_summary(call, &data, changes, elapsed), diff);
        if (call.name == "view_image"
            || crate::media::image_read(call)
            || call.name.starts_with("mcp_"))
            && let Some(refs) = data.get("agentor_images")
        {
            let images: Vec<_> = serde_json::from_value(refs.clone())?;
            return Ok(ToolOutcome::Media {
                content,
                ok,
                images,
            });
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
) -> ToolSummary {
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
                        continuation: None,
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
        activity: &|_| {},
        context: None,
        goal_observer: None,
        gate: &mut gate,
        yield_allowed: false,
        log: None,
        reconfigure: None,
        mode: None,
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
            .filter(|m| matches!(m, Message::Steering { content, .. } if content.starts_with("Use another file\n\n[Agentor status")))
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
fn steering_that_was_not_saved_reopens_as_unconfirmed_without_replay() {
    use crate::test_support::{fixture_tape, refuse_records};
    let dir = tempfile::tempdir().unwrap();
    let workspace = agentor_tools::Workspace::new(dir.path()).unwrap();
    let mut dispatcher = Dispatcher::new(&workspace, crate::tools::read_only_policy());
    let input = crate::PendingInput::default();
    input.restore(fixture_tape(dir.path())).unwrap();
    let steering = input
        .push(crate::InputKind::Steer, "recover me".into())
        .unwrap();
    let mut session = Session::new("original-model".into(), String::new(), vec![]);
    let (mut log, _) = SessionLog::restore(fixture_tape(dir.path()), &mut session).unwrap();
    log.claim().unwrap();
    let actions = log.external_actions(&session, None, None);
    log.begin_turn(actions, None, false).unwrap();
    session.start_turn("original".into()).unwrap();
    log.user_message("original", &[]).unwrap();
    refuse_records(dir.path(), "steering_admitted");
    let mut host = Host {
        input: &input,
        dispatcher: &mut dispatcher,
        history: None,
        activity: &|_| {},
        context: None,
        goal_observer: None,
        gate: &mut goal::gate::Gate::default(),
        log: Some(&mut log),
        yield_allowed: false,
        reconfigure: None,
        mode: None,
    };
    assert!(host.before_model(&mut session).is_err());
    let restored = crate::PendingInput::default();
    restored.restore(fixture_tape(dir.path())).unwrap();
    assert!(restored.snapshot().0);
    assert_eq!(restored.unconfirmed()[0].id, steering);
    restored.pause(false);
    assert!(restored.guidance().unwrap().is_empty());
    log.leave_turn();
    let mut switched = Session::new("different-model".into(), String::new(), vec![]);
    SessionLog::restore(fixture_tape(dir.path()), &mut switched).unwrap();
    assert_eq!(switched.model(), "different-model");
    assert!(matches!(
        switched.history().unwrap(),
        [Message::User { content }] if content == "original"
    ));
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
    let tape = SessionTape::in_memory().unwrap();
    let mut session = Session::new("fixture".into(), String::new(), vec![]);
    let (mut log, _) = SessionLog::restore(tape.clone(), &mut session).unwrap();
    log.begin_turn(None, None, false).unwrap();
    let mut host = Host {
        input: &crate::PendingInput::default(),
        dispatcher: &mut dispatcher,
        history: None,
        context: None,
        goal_observer: None,
        log: Some(&mut log),
        reconfigure: None,
        mode: None,
        gate: &mut goal::gate::Gate::default(),
        yield_allowed: false,
        activity: &|_| {},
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
    let result = ToolResult {
        images: vec![],
        tool_call_id: call.id,
        content,
    };
    host.event(TurnEvent::ResultSubmitted {
        result: &result,
        ok,
        elapsed: std::time::Duration::ZERO,
    })
    .unwrap();
    let records = tape.records(agentor_storage::Seq(0)).unwrap();
    let Some(agentor_protocol::Payload::Tools(agentor_protocol::ToolsPayload::Result(recorded))) =
        records.last().map(|record| &record.payload)
    else {
        panic!("expected a recorded result");
    };
    assert_eq!(
        recorded.summary,
        Some(ToolSummary::ProcessFailed {
            status: "exited".into(),
            exit_code: Some(7),
        })
    );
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
    pub(crate) reconfigure: Option<crate::runtime::PendingReconfigure>,
}

type GoalObserver = dyn Fn(GoalSnapshot) + Send + Sync;

fn save_goal(log: &mut Option<&mut SessionLog>, goal: &GoalSnapshot) -> Result<(), String> {
    match log {
        Some(log) => log.save_goal(goal).map_err(|error| error.to_string()),
        None => Ok(()),
    }
}

#[derive(Default)]
pub(crate) struct TurnStorage<'a> {
    pub history: Option<&'a mut FileHistory>,
    /// What the turn leaves on the session's tape. A failed write stops it.
    pub log: Option<&'a mut SessionLog>,
    pub mode: Option<&'a crate::runtime::LiveMode>,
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
    pub(crate) async fn advance(
        &mut self,
        session: &mut Session,
        provider: &dyn ModelProvider,
        dispatcher: &mut Dispatcher,
        storage: TurnStorage<'_>,
        cancellation: &CancellationToken,
        activity: &ActivityObserver<'_>,
    ) -> Result<TurnOutcome, SessionError> {
        dispatcher.set_cancellation(cancellation);
        let provider = crate::media::WithImages(provider, dispatcher.media_store());
        session.set_summarizer(crate::compaction::before_model);
        dispatcher.set_external_actions(self.external_actions.clone());
        let mut host = Host {
            input: &self.input,
            dispatcher,
            history: storage.history,
            activity,
            context: self.context.as_ref(),
            goal_observer: self.goal_observer.as_deref(),
            log: storage.log,
            gate: &mut self.gate,
            yield_allowed: self.yield_allowed,
            reconfigure: self.reconfigure.as_mut(),
            mode: storage.mode,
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

/// Ends a completed turn: its verified goal and the memory it leaves are
/// saved in the transaction that ends it. Returns the final answer.
pub(crate) fn finish_turn(
    log: &mut SessionLog,
    session: &mut Session,
    cancellation: &CancellationToken,
    verified_goal: Option<agentor_core::Goal>,
    finish_reason: agentor_model::FinishReason,
    dispatcher: &Dispatcher,
) -> Result<Option<String>, SessionError> {
    check_cancellation(cancellation)?;
    let captures = finish_reason == agentor_model::FinishReason::Stop;
    let history = session.history()?;
    let Some(Message::Assistant(message)) = history.last() else {
        return Err(SessionError::InvalidResponse);
    };
    let text = message.content.clone();
    let intent = captures
        .then(|| dispatcher.prepare_memory(history, cancellation))
        .flatten();
    check_cancellation(cancellation)?;
    log.complete_turn(verified_goal.as_ref(), intent.as_ref())?;
    if let Some(goal) = verified_goal {
        session.set_goal(goal);
    }
    if let Some(intent) = intent.filter(|_| !log.is_persistent()) {
        dispatcher.enqueue_unsaved_memory(intent, cancellation);
    }
    if captures {
        dispatcher.resume_memory(log.capture_outbox(), cancellation);
    }
    Ok(text)
}

#[derive(Debug, thiserror::Error)]
pub enum ContinueError {
    #[error("saved question has no recorded answer")]
    NoAnswer,
    #[error("could not encode saved question answer")]
    AnswerEncoding(#[from] serde_json::Error),
    #[error(transparent)]
    Save(#[from] SaveError),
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
    log: &mut SessionLog,
) -> Result<(), ContinueError> {
    let interrupted = log.interrupted_continuation();
    let answer = checkpoint.answer.as_ref().ok_or(ContinueError::NoAnswer)?;
    let mut content = serde_json::to_value(answer)?;
    if let Some(id) = interrupted {
        content = json!({"saved_answer":content,"recovery":format!("Attempt #{id} was interrupted. Operations may already have run. Inspect session actions and actual state; do not repeat uncertain operations.")});
    }
    let mut submit = |session: &mut Session, ok, result: ToolResult| -> Result<(), ContinueError> {
        session.submit_result(result.clone())?;
        log.tool_result(&result, ok)?;
        Ok(())
    };
    check_cancellation(cancellation)?;
    submit(
        session,
        true,
        ToolResult {
            images: vec![],
            tool_call_id: checkpoint.tool_call_id.clone(),
            content: content.to_string(),
        },
    )?;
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
        submit(
            session,
            false,
            ToolResult {
                images: vec![],
                tool_call_id: call.id.clone(),
                content: json!({"error": "interrupted"}).to_string(),
            },
        )?;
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
    #[error("could not restore saved session")]
    Restore(#[source] RestoreError),
    #[error("saved session is awaiting interactive question resolution")]
    WaitingForAnswer,
    #[error("saved session has no question or safely resumable model checkpoint")]
    NoCheckpoint,
    #[error(transparent)]
    Continue(ContinueError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Save(#[from] SaveError),
    #[error(transparent)]
    Catalog(#[from] crate::tools::SetPermissionModeError),
}

/// Starting point for single-turn clients. Resume uses a saved question answer
/// or a safe interrupted model request, without replaying pending tools.
pub enum OneShot {
    Send {
        images: Vec<agentor_model::ImageRef>,
        prompt: String,
    },
    Resume,
}

/// Runs one turn of the session on `tape`, which a client can follow meanwhile.
/// The conversation is owned for the whole turn, and a new prompt is on the
/// tape before the model sees it: cancellation keeps an admitted prompt.
pub async fn run_once(
    mut session: Session,
    provider: &dyn ModelProvider,
    dispatcher: &mut Dispatcher,
    input: OneShot,
    tape: SessionTape,
    cancellation: &CancellationToken,
) -> Result<CommandResult, OneShotError> {
    check_cancellation(cancellation)?;
    // The dispatcher owns the catalog: host tools (goal, MCP) are part of it,
    // and a session prepared without the dispatcher must not lose them.
    dispatcher.install_catalog(&mut session)?;
    let (mut log, checkpoint) =
        SessionLog::restore(tape, &mut session).map_err(OneShotError::Restore)?;
    dispatcher.resume_memory(log.capture_outbox(), cancellation);
    let continuing = matches!(input, OneShot::Resume);
    if checkpoint
        .as_ref()
        .is_some_and(|saved| saved.answer.is_none())
    {
        return Err(if continuing {
            OneShotError::Continue(ContinueError::NoAnswer)
        } else {
            OneShotError::WaitingForAnswer
        });
    }
    let resume = if continuing && checkpoint.is_none() {
        // Recheck the tape after claiming it, before beginning a new attempt.
        log.claim()?;
        Some(
            resumable_model_step(&log, &session, dispatcher, |_| false)?
                .ok_or(OneShotError::NoCheckpoint)?,
        )
    } else {
        None
    };
    check_cancellation(cancellation)?;
    let actions = log.external_actions(&session, None, None);
    let question = checkpoint.as_ref().map(|saved| saved.question.id);
    let resumable = log.is_persistent();
    let actions = log.begin_turn(actions, question, resumable)?;
    let result = run_once_turn(
        (&mut session, &mut log, checkpoint),
        provider,
        dispatcher,
        (input, actions, resume),
        cancellation,
    )
    .await;
    let Err(error) = &result else {
        return result;
    };
    use crate::session_store::ExternalActionStatus as Status;
    let status = match error {
        OneShotError::Session(
            SessionError::IncompleteAssignment(_) | SessionError::NoProgress(_),
        ) => {
            // The turn is over; so is the question it continued from.
            if question.is_some() {
                log.question_dismissed()?;
            }
            Status::Failed
        }
        OneShotError::Save(_)
        | OneShotError::Continue(ContinueError::Save(_))
        | OneShotError::Session(SessionError::Persistence(_)) => {
            log.leave_turn();
            return result;
        }
        _ if continuing && question.is_some() && log.invoked_tool() => Status::EffectsUnconfirmed,
        OneShotError::Session(SessionError::Model(ModelError::Cancelled)) => Status::Cancelled,
        _ => Status::Failed,
    };
    log.end_turn(status, &[])?;
    result
}

async fn run_once_turn(
    (session, log, checkpoint): (&mut Session, &mut SessionLog, Option<QuestionCheckpoint>),
    provider: &dyn ModelProvider,
    dispatcher: &mut Dispatcher,
    (input, actions, resume): (OneShot, Option<ExternalActions>, Option<ResumePoint>),
    cancellation: &CancellationToken,
) -> Result<CommandResult, OneShotError> {
    let mut execution = Execution::default();
    if let Some(checkpoint) = &checkpoint {
        recover_question(session, checkpoint, true, cancellation, log).map_err(
            |error| match error {
                ContinueError::Session(error) => OneShotError::Session(error),
                error => OneShotError::Continue(error),
            },
        )?;
        execution.resume_assignment(session, checkpoint);
    }
    match input {
        OneShot::Send { prompt, images } => {
            check_cancellation(cancellation)?;
            if checkpoint.is_some() {
                session.interrupt_turn()?;
            }
            log.user_message(&prompt, &images)?;
            session.start_with_images(prompt, images)?;
            check_cancellation(cancellation)?;
        }
        OneShot::Resume => {
            if let Some(resume) = resume {
                execution.resume_model_step(session, dispatcher, resume)?;
            } else if let Some(activation) = checkpoint.and_then(|saved| saved.skill_activation) {
                dispatcher.activate_skill(activation);
            }
        }
    }
    execution.set_external_actions(actions);
    let outcome = execution
        .advance(
            session,
            provider,
            dispatcher,
            TurnStorage {
                history: None,
                log: Some(log),
                mode: None,
            },
            cancellation,
            &|_| {},
        )
        .await?;
    match outcome {
        TurnOutcome::Finished(finish_reason) => {
            let text = finish_turn(
                log,
                session,
                cancellation,
                execution.take_verified_goal(),
                finish_reason,
                dispatcher,
            )?;
            Ok(completed(text, finish_reason))
        }
        TurnOutcome::NeedsInput { call_id, question } => {
            check_cancellation(cancellation)?;
            let checkpoint = log.ask(
                call_id,
                question,
                execution.assignment_attached(),
                dispatcher.skill_activation(),
            )?;
            Ok(CommandResult::WaitingForAnswer(checkpoint.question))
        }
    }
}
