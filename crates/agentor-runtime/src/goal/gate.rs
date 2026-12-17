//! Live policy for a turn attached to a durable assignment. No recovery replay.
use std::{
    collections::VecDeque,
    hash::{DefaultHasher, Hash, Hasher},
};

use agentor_core::Session;
use agentor_model::ToolCall;
use serde_json::Value;

use super::{GoalSnapshot, GoalStatus, tool};
use crate::journal::{ExternalActionKind as Kind, ExternalActionStatus as Status, ExternalActions};

type Revision = (agentor_core::GoalId, agentor_core::GoalRevision);

#[derive(Default)]
pub(crate) struct Gate {
    pub engaged: bool,
    pub candidate: Option<Revision>,
    pub blocker: Option<Revision>,
    recent: VecDeque<u64>,
    novelty: bool,
    repeats: usize,
    stops: usize,
}

impl Gate {
    pub fn observe(&mut self, call: &ToolCall, value: &Value) {
        let mut hash = DefaultHasher::new();
        call.name.hash(&mut hash);
        if value.get("error").is_some() || value["success"] == false {
            return;
        }
        for (key, value) in &call.arguments {
            if !matches!(
                key.as_str(),
                "snapshot_id" | "evidence" | "coverage" | "check_ids"
            ) {
                key.hash(&mut hash);
                value.hash(&mut hash);
            }
        }
        // Include changed inspection results, but avoid volatile snapshot or process IDs.
        if matches!(call.name.as_str(), "read" | "glob" | "grep" | "symbols")
            && call.arguments.get("for_edit").is_none()
        {
            value.hash(&mut hash);
        }
        value["status"].hash(&mut hash);
        let key = hash.finish();
        self.novelty |= !self.recent.contains(&key);
        self.recent.push_back(key);
        if self.recent.len() > 96 {
            self.recent.pop_front();
        }
    }

    pub fn before_model(&mut self, session: &mut Session) -> Result<(), &'static str> {
        if !self.engaged
            || !session
                .goal()
                .is_some_and(|g| g.status() == GoalStatus::Active)
        {
            return Ok(());
        }
        if std::mem::take(&mut self.novelty) {
            self.repeats = 0;
        } else {
            self.repeats += 1;
        }
        if self.repeats >= 8 || self.stops >= 4 {
            return Err("no progress after a change-of-approach request");
        }
        if self.repeats == 4 || self.stops == 2 {
            session.set_control_notice(Some("Repeated observations or incomplete reports without progress. Do not repeat the same action. Choose an independent check or a materially different approach; report a concrete blocker only if no authorized action remains.".into()));
            tracing::info!(event = "completion_gate", decision = "replan");
        }
        Ok(())
    }

    pub fn retry_stop(&mut self, session: &mut Session, reason: &str) {
        self.stops = if self.novelty { 1 } else { self.stops + 1 };
        session.set_control_notice(Some(format!("The previous response is an interim report. Completion gate: {reason}. Continue the same assignment now; take the next authorized action, wait for dependent work with the appropriate tool, or ask a concrete question if input is necessary. Verify the complete original assignment before requesting complete.")));
        tracing::info!(event = "completion_gate", decision = "continue", reason);
    }
}

pub(crate) fn changes_result(call: &ToolCall) -> bool {
    matches!(
        call.name.as_str(),
        "exec"
            | "shell"
            | "delete"
            | "write"
            | "edit"
            | "apply_patch"
            | "apply_rename_symbol"
            | "file_undo"
            | "file_redo"
            | "agent_start"
            | "agent_publish"
            | "agent_accept"
            | "mcp_call"
            | "process_input"
            | "web_download"
    )
}

/// A revision identifies the scope, not the freshness of a result. Require
/// recorded process exits and refuse unresolved operations in that scope.
pub(crate) fn eligible(
    goal: &GoalSnapshot,
    journal: Option<&ExternalActions>,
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
    if let Some(journal) = journal {
        let actions = journal
            .actions()
            .map_err(|_| "cannot inspect operation journal")?;
        if actions.iter().any(|action| {
            action.goal.is_some_and(|(id, _)| id == goal.id)
                && matches!(
                    action.kind,
                    Kind::Exec
                        | Kind::Shell
                        | Kind::AgentTurn
                        | Kind::WorkItemPublication
                        | Kind::WorkflowCheck
                )
                && matches!(
                    action.status,
                    Status::OutcomeUnknown | Status::EffectsUnconfirmed | Status::NeedsInput
                )
        }) {
            return Err("dependent operations have an outstanding or unconfirmed result".into());
        }
    }
    tool::validate_checks(journal, Some(goal), &verification.check_ids, true)
}
