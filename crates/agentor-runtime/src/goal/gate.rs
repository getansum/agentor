//! Live policy for a turn attached to a durable assignment. No recovery replay.
use std::hash::{DefaultHasher, Hash, Hasher};

use agentor_core::Session;
use agentor_model::ToolCall;
use serde_json::Value;

use super::{GoalSnapshot, GoalStatus, tool};
use crate::session_store::ExternalActions;

type Revision = (agentor_core::GoalId, agentor_core::GoalRevision);

mod coverage;
mod seen;

#[derive(Default)]
pub(crate) struct Gate {
    pub engaged: bool,
    pub candidate: Option<Revision>,
    pub blocker: Option<Revision>,
    seen: seen::Seen<4096>,
    last_observation: Option<&'static str>,
    unread: usize,
    pending: (usize, usize),
    team_update: bool,
    replanned: bool,
    novelty: bool,
    repeats: usize,
    stops: usize,
    coverage: coverage::Coverage,
}

impl Gate {
    pub fn observe(&mut self, call: &ToolCall, value: &Value) {
        if matches!(call.name.as_str(), "process_wait" | "agent_wait")
            && value["status"] == "wait_yielded"
        {
            // Give actual runtime events a decision boundary even after a long
            // wait. A clock tick is not evidence of assignment progress.
            self.team_update = true;
            return;
        }
        let mut hash = DefaultHasher::new();
        self.last_observation = Some(match call.name.as_str() {
            "glob" | "read" | "read_batch" | "grep" | "symbols" => "source inspection",
            "process_output" | "process_wait" | "exec" | "shell" => "command diagnostics",
            "agent_status" | "agent_wait" | "team_board" | "team_receive" => "team state",
            _ => "tool results",
        });
        let failed = value.get("error").is_some()
            || value.get("history_error").is_some()
            || value["success"] == false
            || value["isError"] == true
            || value["status"] == "publication_failed";
        let process = matches!(
            call.name.as_str(),
            "exec" | "shell" | "process_output" | "process_wait"
        );
        if failed && !process {
            return;
        }
        if process {
            self.coverage.observe(call, value, &mut self.novelty);
        }
        if call.name == "glob"
            && let Some(paths) = value["paths"].as_array()
        {
            for path in paths.iter().filter_map(Value::as_str) {
                let mut hash = DefaultHasher::new();
                ("discovered_path", path.trim_start_matches("./")).hash(&mut hash);
                self.record(hash.finish());
            }
            return;
        }
        call.name.hash(&mut hash);
        if matches!(
            call.name.as_str(),
            "process_status" | "process_output" | "process_wait" | "agent_status" | "agent_wait"
        ) {
            // Polling parameters, new handles and interim output are not progress.
            // Count distinct finished reports, not changes to polling parameters.
            value["reply"].as_str().map(str::trim).hash(&mut hash);
            value["exit_code"].hash(&mut hash);
            value["phase"].hash(&mut hash);
            value["status"].hash(&mut hash);
            value["state"].hash(&mut hash);
            self.record(hash.finish());
            return;
        }
        if call.name == "team_receive" {
            if value["message"].is_object()
                || value["messages"].as_array().is_some_and(|m| !m.is_empty())
            {
                value.hash(&mut hash);
                self.record(hash.finish());
            }
            return;
        }
        if process {
            value["exit_code"].hash(&mut hash);
            value["error"].hash(&mut hash);
            self.record(hash.finish());
            return;
        }
        if matches!(
            call.name.as_str(),
            "edit" | "write" | "apply_patch" | "move" | "delete" | "apply_rename_symbol"
        ) {
            return;
        }
        if self.coverage.observe(call, value, &mut self.novelty) {
            return;
        }
        for (key, value) in &call.arguments {
            if !matches!(
                key.as_str(),
                "snapshot_id"
                    | "evidence"
                    | "coverage"
                    | "check_ids"
                    | "check_replacements"
                    | "sources"
                    | "timeout_ms"
                    | "for_edit"
                    | "limit"
                    | "max_bytes"
                    | "max_output_bytes"
            ) {
                key.hash(&mut hash);
                value.hash(&mut hash);
            }
        }
        // Read-for-edit issues a new snapshot ID even for identical content.
        if matches!(
            call.name.as_str(),
            "read" | "read_batch" | "glob" | "grep" | "symbols"
        ) {
            if let Some(fields) = value.as_object() {
                for (key, value) in fields {
                    if key != "snapshot_id" {
                        key.hash(&mut hash);
                        value.hash(&mut hash);
                    }
                }
            } else {
                value.hash(&mut hash);
            }
        }
        value["status"].hash(&mut hash);
        self.record(hash.finish());
    }

    pub fn observe_pending(&mut self, unread: usize, pending: (usize, usize)) {
        if unread > self.unread || pending.1 > self.pending.1 {
            self.team_update = true;
        }
        if pending != self.pending {
            let mut hash = DefaultHasher::new();
            ("pending_work", pending).hash(&mut hash);
            self.record(hash.finish());
        }
        self.unread = unread;
        self.pending = pending;
    }

    pub fn observe_team(&mut self, state: impl Hash) {
        let mut hash = DefaultHasher::new();
        ("team_state", state).hash(&mut hash);
        self.record(hash.finish());
    }

    pub fn observe_publication(&mut self) {
        self.coverage.publication();
    }

    fn record(&mut self, key: u64) {
        if self.seen.insert(key) {
            self.novelty = true;
        }
    }

    #[cfg(test)]
    fn before_model(&mut self, session: &mut Session) -> Result<(), agentor_core::SessionError> {
        self.before_model_with_input(session, false)
    }

    pub fn before_model_with_input(
        &mut self,
        session: &mut Session,
        new_input: bool,
    ) -> Result<(), agentor_core::SessionError> {
        use agentor_core::SessionError;
        let assignment = self.engaged
            && session
                .goal()
                .is_some_and(|g| g.status() == GoalStatus::Active);
        let team_update = std::mem::take(&mut self.team_update);
        let defer = new_input || team_update;
        self.update_observation_streak();
        if defer {
            return Ok(());
        }
        if self.seen.unavailable() || self.coverage.unavailable() {
            return self
                .check_observations(session)
                .map_err(SessionError::NoProgress);
        }
        if assignment && self.stops >= 4 {
            agentor_diagnostics::warn!(
                event = "completion_gate",
                decision = "pause",
                reason = "incomplete_stop"
            );
            return Err(SessionError::IncompleteAssignment(
                "repeated incomplete reports; resume with the first unmet criterion and obtain fresh verification",
            ));
        }
        if assignment && self.stops == 2 {
            session.set_control_notice(Some("Act on the first unmet criterion instead of sending another interim report. Verify the full assignment before requesting complete.".into()));
        }
        self.check_observations(session)
            .map_err(SessionError::NoProgress)
    }

    fn update_observation_streak(&mut self) {
        match self.coverage.step(std::mem::take(&mut self.novelty)) {
            coverage::Step::Progress => {
                self.repeats = 0;
                self.stops = 0;
                self.replanned = false;
            }
            coverage::Step::Incidental => (),
            coverage::Step::Stalled if self.last_observation.is_some() || self.repeats > 0 => {
                self.repeats += 1
            }
            coverage::Step::Stalled => (),
        }
    }

    fn check_observations(&mut self, session: &mut Session) -> Result<(), &'static str> {
        if self.seen.unavailable() || self.coverage.unavailable() {
            return pause(
                "index_unavailable",
                "the temporary observation index is unavailable; free local storage and explicitly continue the turn",
            );
        }
        if self.repeats >= 8 {
            let reason = if self.coverage.repeating() {
                "repeated_source_coverage"
            } else {
                match self.last_observation {
                    Some("command diagnostics") => "unchanged_diagnostics",
                    Some("team state") => "unchanged_team",
                    _ => "stalled",
                }
            };
            let message = match self.last_observation {
                Some("source inspection") => {
                    "source inspection yielded no new findings; resume with a concrete change, check or missing decision"
                }
                Some("command diagnostics") => {
                    "command diagnostics did not change; resume with an independent check or address the recorded failure"
                }
                Some("team state") => {
                    "team state did not change; resume when the pending result or decision is available"
                }
                _ => "no progress after a change-of-approach request",
            };
            return pause(reason, message);
        }
        if !self.replanned && self.repeats >= 4 && self.coverage.repeating() {
            self.replanned = true;
            session.set_control_notice(Some("You repeatedly inspected the same unchanged lines. Stop varying ranges or using shell to reread them. Use your latest snapshot to make a concrete change, resolve pending work via team_board, run a targeted check, or identify the precise blocker. The task will pause if repeated reads continue.".into()));
            agentor_diagnostics::info!(
                event = "completion_gate",
                decision = "replan",
                reason = "repeated_source_coverage"
            );
        } else if !self.replanned && self.repeats >= 4 {
            self.replanned = true;
            let (reason, hint) = self.replan_hint();
            session.set_control_notice(Some(hint.into()));
            agentor_diagnostics::info!(event = "completion_gate", decision = "replan", reason);
        }
        Ok(())
    }

    fn replan_hint(&self) -> (&'static str, &'static str) {
        match self.last_observation {
            Some("command diagnostics") => (
                "unchanged_diagnostics",
                "Use the recorded output to address the failure or test a different hypothesis. Do not repeat unchanged commands.",
            ),
            Some("team state") => (
                "unchanged_team",
                if self.unread > 0 {
                    "Review pending reports with team_receive(batch:true) before verification."
                } else if self.pending.1 > 0 {
                    "Inspect submitted work on team_board. Check it before acceptance or return specific issues for rework."
                } else {
                    "Stop polling team state. Continue independent work or use agent_wait for a specific blocking worker."
                },
            ),
            Some("source inspection") => (
                "stalled",
                "Test a hypothesis using an existing match or trace a missing caller instead of repeating the query.",
            ),
            _ => (
                "stalled",
                "Try a different approach or an independent check. Report a precise blocker only if no authorized action remains.",
            ),
        }
    }

    pub fn retry_stop(&mut self, session: &mut Session, reason: &str) {
        self.stops += 1;
        session.set_control_notice(Some(format!("The previous response is an interim report. Completion gate: {reason}. Continue the same assignment now; take the next authorized action, wait for dependent work with the appropriate tool, or ask a concrete question if input is necessary. Verify the complete original assignment before requesting complete.")));
        agentor_diagnostics::info!(event = "completion_gate", decision = "continue", reason);
    }
}

fn pause(reason: &'static str, message: &'static str) -> Result<(), &'static str> {
    agentor_diagnostics::warn!(event = "completion_gate", decision = "pause", reason);
    Err(message)
}

/// A revision identifies the scope, not the freshness of a result. Require
/// fresh evidence and refuse unresolved operations in that scope.
pub(crate) fn eligible(
    goal: &GoalSnapshot,
    attempts: Option<&ExternalActions>,
    report_workspace: Option<&agentor_tools::Workspace>,
) -> Result<(), String> {
    let verification = goal
        .verification
        .as_ref()
        .filter(|check| check.passed)
        .ok_or("passing verification is missing")?;
    if let Some(assignment) = &goal.assignment
        && verification.coverage.len() != assignment.acceptance.constraints.len() + 1
    {
        return Err("original acceptance criteria are not covered".into());
    }
    tool::validate_verification(attempts, report_workspace, goal, verification)?;
    if let Some(attempts) = attempts {
        let actions = attempts
            .unresolved_for_goal(goal.id)
            .map_err(|_| "cannot read the recorded operations")?;
        if let Some(action) = actions.iter().find(|action| {
            action.status != crate::session_store::ExternalActionStatus::OutcomeUnknown
                || !verification
                    .check_replacements
                    .iter()
                    .any(|replacement| replacement.unknown_id == action.number())
        }) {
            let retry_hint = if action.status
                == crate::session_store::ExternalActionStatus::OutcomeUnknown
                && matches!(
                    action.kind,
                    crate::session_store::ExternalActionKind::Exec
                        | crate::session_store::ExternalActionKind::Shell
                ) {
                " If this was a repeatable check, establish that it stopped and is safe to rerun. Then verify with the new passing check ID in check_ids and a check_replacements entry: unknown_id, passed_id and evidence that the old attempt stopped and the rerun verifies the same result. Never replace an unconfirmed side effect."
            } else {
                ""
            };
            return Err(format!(
                "dependent operation {}: {}{retry_hint}",
                action.number(),
                action.reconciliation_hint()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod telemetry_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    pub(super) fn fixture() -> (Gate, Session) {
        let mut session = Session::new("fixture".into(), String::new(), vec![]);
        session.set_goal(
            crate::goal::new_goal(
                None,
                agentor_core::GoalSpec {
                    outcome: "finish work".into(),
                    constraints: vec![],
                },
            )
            .unwrap(),
        );
        (
            Gate {
                engaged: true,
                ..Gate::default()
            },
            session,
        )
    }

    pub(super) fn observe(gate: &mut Gate, name: &str, args: Value, result: Value) {
        gate.observe(
            &ToolCall {
                id: String::new(),
                name: name.into(),
                arguments: args.as_object().unwrap().clone(),
            },
            &result,
        );
    }

    #[test]
    fn distinct_glob_results_do_not_exhaust_observation_storage() {
        let (mut gate, mut session) = fixture();
        for i in 0..4200 {
            observe(
                &mut gate,
                "glob",
                json!({"pattern":"*.rs"}),
                json!({"paths":[format!("{i}.rs")]}),
            );
            gate.before_model(&mut session)
                .unwrap_or_else(|error| panic!("result {i}: {error}"));
        }
        for i in 0..8 {
            observe(
                &mut gate,
                "glob",
                json!({"pattern":"**/*.rs"}),
                json!({"paths":[format!("{i}.rs")]}),
            );
            assert_eq!(gate.before_model(&mut session).is_err(), i == 7);
        }
    }

    #[test]
    fn long_observation_cycle_does_not_refresh_progress() {
        let (mut gate, mut session) = fixture();
        for i in 0..97 {
            observe(
                &mut gate,
                "read",
                json!({"path":format!("{i}.txt")}),
                json!({"text":"same"}),
            );
            assert!(gate.before_model(&mut session).is_ok());
        }
        for i in 0..8 {
            observe(
                &mut gate,
                "read",
                json!({"path":format!("{i}.txt"), "for_edit":true}),
                json!({"text":"same", "snapshot_id":i}),
            );
            assert_eq!(gate.before_model(&mut session).is_err(), i == 7);
        }
    }

    #[test]
    fn shifting_ranges_with_interleaved_searches_still_pause() {
        let (mut gate, mut session) = fixture();
        for i in 0..=8 {
            let lines: Vec<_> = (539 + i..=610)
                .map(|n| json!({"number":n,"text":format!("line {n}")}))
                .collect();
            observe(
                &mut gate,
                "read",
                json!({"path":"coding.rs","start_line":539+i}),
                json!({"lines":lines}),
            );
            assert_eq!(gate.before_model(&mut session).is_err(), i == 8);
            if i < 8 {
                observe(
                    &mut gate,
                    "shell",
                    json!({"script":format!("sed -n '{i},610p' coding.rs")}),
                    json!({"exit_code":0,"stdout":{"text":format!("a\nb\nc\nd\ne\nf\ng\n{i}")}}),
                );
                gate.before_model(&mut session).unwrap();
            }
        }
    }

    #[test]
    fn sliding_windows_can_keep_discovering_one_line_at_a_time() {
        let (mut gate, mut session) = fixture();
        for i in 0..100 {
            let text = (i..i + 90)
                .map(|n| format!("line {n}\n"))
                .collect::<String>();
            observe(
                &mut gate,
                "read",
                json!({"path":"large.rs","start_line":i+1}),
                json!({"text":text}),
            );
            gate.before_model(&mut session).unwrap();
        }
        assert!(!gate.replanned);
    }

    #[test]
    fn polling_noise_does_not_count_as_progress() {
        let (mut gate, mut session) = fixture();
        for i in 0..9 {
            observe(
                &mut gate,
                "process_output",
                json!({"id":i, "timeout_ms":i}),
                json!({"status":"Running","terminal":i}),
            );
            assert_eq!(gate.before_model(&mut session).is_err(), i == 8);
        }
    }

    #[test]
    fn diagnostic_content_not_cursor_or_attempt_drives_progress() {
        let (mut gate, mut session) = fixture();
        for index in 0..12 {
            observe(
                &mut gate,
                "process_log",
                json!({"attempt_id":1,"cursor":index}),
                json!({"stream":"stderr","text":format!("failure detail {index}")}),
            );
            gate.before_model(&mut session).unwrap();
        }
        for index in 0..8 {
            observe(
                &mut gate,
                "process_log",
                json!({"attempt_id":index+2,"cursor":index}),
                json!({"stream":"stderr","text":format!("failure detail {index}")}),
            );
            assert_eq!(gate.before_model(&mut session).is_err(), index == 7);
        }
    }

    #[test]
    fn unchanged_reads_pause_with_or_without_goal_and_new_lines_restore_progress() {
        for attached in [false, true] {
            let (mut gate, mut session) = if attached {
                fixture()
            } else {
                (
                    Gate::default(),
                    Session::new("fixture".into(), String::new(), vec![]),
                )
            };
            let read = |gate: &mut Gate, text: &str| {
                observe(
                    gate,
                    "read",
                    json!({"path":"notes.txt"}),
                    json!({"lines":[{"number":1,"text":text}]}),
                );
            };
            for i in 0..=8 {
                read(&mut gate, "unchanged");
                let result = gate.before_model(&mut session);
                if i == 8 {
                    assert!(matches!(
                        result,
                        Err(agentor_core::SessionError::NoProgress(_))
                    ));
                } else {
                    result.unwrap();
                    assert_eq!(gate.replanned, i >= 4);
                }
            }
            read(&mut gate, "changed");
            gate.before_model(&mut session).unwrap();
            assert!(!gate.replanned);
            assert_eq!(gate.repeats, 0);
            assert_eq!(
                session.goal().map(|g| g.status()),
                attached.then_some(GoalStatus::Active)
            );
        }
    }

    #[test]
    fn fresh_work_resets_the_partial_stop_streak() {
        let (mut gate, mut session) = fixture();
        for _ in 0..10 {
            gate.observe_publication();
            assert!(gate.before_model(&mut session).is_ok());
            gate.retry_stop(&mut session, "still working");
            assert!(gate.before_model(&mut session).is_ok());
        }
    }
}
