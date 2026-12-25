use std::error::Error;

use agentor_agents::AgentInstanceId;
use agentor_core::PermissionPolicy;
use agentor_tools::builtin::delegation::{Request, Requirement, status_output};
use serde_json::{Value, json};

use agentor_protocol::{ExternalActionKind, ExternalActionStatus};

use crate::host::{
    BoardRequest, DelegationError, GoalReference, HostDelegation, PublishRequest, SavedAttempt,
    WorkerStatus,
};

/// What a delegation tool call runs with: the session's side of the request.
pub(super) struct Invocation<'a> {
    pub(super) host: &'a dyn HostDelegation,
    pub(super) workspace: &'a agentor_tools::Workspace,
    pub(super) cancellation: &'a agentor_model::CancellationToken,
    pub(super) policy: PermissionPolicy,
    pub(super) permissions: Option<&'a agentor_executor::permissions::PermissionRequests>,
    /// The model's tool call ID.
    pub(super) call: &'a str,
    /// The goal the session's actions are attributed to, when one is active.
    pub(super) goal: Option<GoalReference>,
}

pub(super) async fn invoke(
    invocation: Invocation<'_>,
    request: Request,
) -> Result<Value, Box<dyn Error>> {
    let Invocation {
        host,
        workspace,
        cancellation,
        policy,
        permissions,
        call,
        goal,
    } = invocation;
    match request {
        Request::Start(args) => {
            let id = AgentInstanceId(args.id.clone());
            let research_hints = args.item.is_none() && !args.paths.is_empty();
            host.start(workspace, policy, args, call, goal)?;
            let mut output = json!({"id":id.0,"status":"started","work":host.worker_work(&id)});
            if research_hints {
                output["mode"] = json!("research");
                output["argument_adjustments"] = json!([
                    "Without an item, paths are research hints, not an access restriction. The worker is read-only; implementation requires a board item."
                ]);
            }
            Ok(output)
        }
        Request::Diff { id, path, offset } => host
            .diff(&AgentInstanceId(id), workspace, policy, goal, &path, offset)
            .map_err(Box::<dyn Error>::from),
        Request::Publish {
            id,
            additional_paths,
            resolutions,
        } => {
            let id = AgentInstanceId(id);
            // One preparation serves the preview, the confirmation and the
            // publication, so the plan the operator approved is the one applied.
            host.publish(PublishRequest {
                id: &id,
                workspace,
                policy,
                goal,
                additional_paths,
                resolutions,
                permissions,
                cancellation,
            })
            .await
            .map_err(Box::<dyn Error>::from)
        }
        Request::Accept {
            id,
            additional_paths,
            reviewed_revision,
        } => host
            .accept(
                &AgentInstanceId(id),
                workspace,
                policy,
                goal,
                reviewed_revision.as_deref(),
                additional_paths,
            )
            .map_err(Box::<dyn Error>::from),
        Request::Cleanup(id) => {
            let id = AgentInstanceId(id);
            let checkout = host.cleanup_target(&id, workspace, policy, goal)?;
            permissions
                .ok_or("this host cannot approve checkout removal")?
                .confirm_file_deletion(workspace.root().to_owned(), checkout.clone(), cancellation)
                .await?;
            if cancellation.is_cancelled() {
                return Err("cleanup cancelled".into());
            }
            host.cleanup(&id, workspace, policy, goal, &checkout)
                .map_err(Box::<dyn Error>::from)
        }
        Request::AcceptResearch { item, id } => {
            host.board(BoardRequest::AcceptResearch {
                item: &item,
                id: &id,
            })?;
            Ok(json!({"status":"completed"}))
        }
        Request::Rework { item, id } => host
            .rework(&item, &AgentInstanceId(id), workspace, policy, goal)
            .map_err(Box::<dyn Error>::from),
        Request::Add(args) => {
            let requirement = match args.requirement {
                Requirement::Implementation => "implementation",
                Requirement::Research => "research",
            };
            let mut data = host.board(BoardRequest::Add {
                id: args.id,
                expected_result: args.expected_result,
                dependencies: args.dependencies,
                implementation: matches!(args.requirement, Requirement::Implementation),
            })?;
            data["status"] = json!("added");
            data["requirement"] = json!(requirement);
            Ok(data)
        }
        Request::Cancel(id) => {
            let id = AgentInstanceId(id);
            host.cancel(&id).await?;
            let work = host.saved_worker(&id, workspace, policy, goal);
            Ok(json!({"status":"cancelled", "work":work}))
        }
        Request::Status(id) => {
            let id = AgentInstanceId(id);
            let status = host.status(&id).await;
            worker_output(host, &id, status, goal, workspace, policy)
        }
        Request::Wait(ids) => {
            use futures_util::{StreamExt, stream::FuturesUnordered};
            let mut waiting = ids
                .into_iter()
                .map(AgentInstanceId)
                .map(|id| {
                    let host = host as &dyn HostDelegation;
                    async move { (host.wait(&id).await, id) }
                })
                .collect::<FuturesUnordered<_>>();
            let (status, id) = tokio::select! {
                _ = cancellation.cancelled() => return Err("agent wait cancelled".into()),
                result = waiting.next() => result.ok_or("empty agent list")?,
            };
            worker_output(host, &id, status, goal, workspace, policy)
        }
    }
}

fn worker_output(
    host: &dyn HostDelegation,
    id: &AgentInstanceId,
    status: Result<WorkerStatus, DelegationError>,
    goal: Option<GoalReference>,
    workspace: &agentor_tools::Workspace,
    policy: PermissionPolicy,
) -> Result<Value, Box<dyn Error>> {
    let attempts = host.saved_attempts()?;
    let live = match status {
        Ok(WorkerStatus::Live { phase, reply }) => {
            Some(status_output(&id.0, phase, reply.as_deref()))
        }
        Ok(WorkerStatus::Failed(error)) => Some(
            json!({"id":id.0, "phase":"stopped", "status":"blocked", "blocker":format!("{error}; inspect session_actions and team_board before retrying")}),
        ),
        // The live registry never saw it; the saved work is the only record.
        Ok(WorkerStatus::Unknown) if attempts.is_some() => None,
        Ok(WorkerStatus::Unknown) => return Err("unknown agent".into()),
        Err(error) => return Err(error.into()),
    };
    let mut result = result_output(&id.0, live, attempts.as_deref(), goal)?;
    result["work"] = json!(
        host.saved_worker(id, workspace, policy, goal)
            .or_else(|| host.worker_work(id))
    );
    Ok(result)
}

/// Derive receipts from the actual tool transcript, not a parallel delivery
/// ledger. A status poll while the worker was running is not a receipt.
pub(super) fn require_reports(
    session: &agentor_core::Session,
    goal: &agentor_core::GoalSnapshot,
    attempts: &[SavedAttempt],
) -> Result<(), String> {
    use std::collections::BTreeSet;
    let mut latest = BTreeSet::new();
    let seen: BTreeSet<_> = session
        .tool_results()
        .filter(|(name, _)| matches!(*name, "agent_status" | "agent_wait"))
        .filter_map(|(_, raw)| {
            let result: Value = serde_json::from_str(raw).ok()?;
            result["reply"].as_str()?;
            let id = &result["attempt"]["id"];
            (!id.is_null()).then(|| id.to_string())
        })
        .collect();
    for attempt in attempts.iter().rev() {
        if attempt.kind != ExternalActionKind::AgentTurn {
            continue;
        }
        let Some(id) = &attempt.worker else { continue };
        if latest.insert(id.clone())
            && attempt.goal == Some((goal.id, goal.revision))
            && attempt.reply.is_some()
            && !seen.contains(&attempt.record["id"].to_string())
        {
            agentor_diagnostics::info!(event = "uncollected_report", attempt_id = %attempt.record["id"]);
            return Err(format!(
                "review worker report via agent_status for {id:?} before verifying"
            ));
        }
    }
    Ok(())
}

/// One status page of a worker. `attempts` are the saved attempts of the owner
/// conversation (`None` when it is not saved) and `goal` the revision the
/// current operation runs under: a reply recorded for another revision is
/// shown as historical.
pub(super) fn result_output(
    id: &str,
    live: Option<Value>,
    attempts: Option<&[SavedAttempt]>,
    goal: Option<GoalReference>,
) -> Result<Value, Box<dyn Error>> {
    let Some(attempts) = attempts else {
        return live.ok_or_else(|| "unknown agent".into());
    };
    let Some(attempt) = attempts.iter().rev().find(|attempt| {
        attempt.kind == ExternalActionKind::AgentTurn && attempt.worker.as_deref() == Some(id)
    }) else {
        return live
            .map(|mut output| {
                output["reply"] = Value::Null;
                output
            })
            .ok_or_else(|| "no recorded agent attempt".into());
    };
    let stale = attempt.goal != goal;
    let mut output = live.unwrap_or_else(|| json!({"id": id, "phase": "saved"}));
    let blocker = match attempt.status {
        ExternalActionStatus::NeedsInput | ExternalActionStatus::EffectsUnconfirmed => {
            Some(attempt.reconciliation_hint)
        }
        ExternalActionStatus::OutcomeUnknown if output["phase"] == "saved" => {
            Some(attempt.reconciliation_hint)
        }
        ExternalActionStatus::Failed
        | ExternalActionStatus::Cancelled
        | ExternalActionStatus::TimedOut => Some(
            "Worker stopped without normal completion. Inspect session_actions and team_board; for unpublished implementation review partial changes with agent_diff before team_rework.",
        ),
        _ => None,
    };
    if let Some(reason) = blocker
        && output["blocker"].is_null()
    {
        output["status"] = json!("blocked");
        output["blocker"] = json!(reason);
    }
    output["goal"] = json!(attempt.goal);
    output["stale"] = json!(stale);
    output["attempt"] = attempt.record.clone();
    output["reply"] = if stale {
        Value::Null
    } else {
        json!(attempt.reply)
    };
    output["historical_reply"] = if stale {
        json!(attempt.reply)
    } else {
        Value::Null
    };
    if let (Some(preview), Some(bytes)) = (&attempt.reply, attempt.reply_bytes) {
        output["reply_diagnostics"] =
            json!({"attempt_id": attempt.number, "bytes": bytes, "next_cursor": preview.len()});
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_core::{GoalId, GoalRevision};

    fn turn(
        id: u64,
        worker: &str,
        status: ExternalActionStatus,
        reply: Option<&str>,
    ) -> SavedAttempt {
        let mut record = json!(status);
        record["id"] = json!(id);
        SavedAttempt {
            number: id.cast_signed(),
            record,
            kind: ExternalActionKind::AgentTurn,
            worker: Some(worker.into()),
            goal: Some((GoalId(1), GoalRevision(1))),
            status,
            reply: reply.map(str::to_owned),
            reply_bytes: None,
            reconciliation_hint: "inspect before retrying",
            unresolved: status != ExternalActionStatus::Completed,
        }
    }

    #[test]
    fn recovers_agent_attempts_without_mistaking_old_or_interrupted_work_for_a_result()
    -> Result<(), Box<dyn Error>> {
        let current = Some((GoalId(1), GoalRevision(1)));
        let mut attempts = vec![
            turn(1, "reader", ExternalActionStatus::Completed, Some("found")),
            turn(
                2,
                "checker",
                ExternalActionStatus::Completed,
                Some("checked"),
            ),
        ];
        assert_eq!(
            result_output("reader", None, Some(&attempts), current)?["reply"],
            "found"
        );
        let whole = result_output("reader", None, Some(&attempts), current)?;
        assert!(whole.get("reply_diagnostics").is_none());
        attempts[0].reply_bytes = Some(9000);
        let revised = Some((GoalId(1), GoalRevision(2)));
        let output = result_output("reader", None, Some(&attempts), revised)?;
        assert_eq!(output["stale"], true);
        assert_eq!(output["historical_reply"], "found");
        assert_eq!(
            output["reply_diagnostics"],
            json!({"attempt_id":1,"bytes":9000,"next_cursor":5})
        );
        assert!(output["reply"].is_null());

        let mut interrupted = turn(3, "reader", ExternalActionStatus::OutcomeUnknown, None);
        interrupted.goal = revised;
        attempts.push(interrupted);
        let output = result_output("reader", None, Some(&attempts), revised)?;
        assert_eq!(output["attempt"]["status"], "outcome_unknown");
        assert_eq!(output["status"], "blocked");
        assert!(output["blocker"].is_string());
        let running = result_output(
            "reader",
            Some(json!({"phase":"running"})),
            Some(&attempts),
            revised,
        )?;
        assert!(running["blocker"].is_null());
        assert!(output["reply"].is_null());
        assert!(output["historical_reply"].is_null());

        // An unsaved owner knows only live workers.
        assert!(result_output("reader", None, None, current).is_err());
        Ok(())
    }
}
