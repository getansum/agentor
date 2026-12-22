use std::error::Error;

use agentor_agents::AgentInstanceId;
use agentor_core::PermissionPolicy;
use agentor_tools::builtin::delegation::{Request, Requirement, status_output};
use serde_json::{Value, json};

use crate::host::{BoardRequest, DelegationError, HostDelegation, PublishRequest, WorkerStatus};

pub(super) async fn invoke(
    host: &dyn HostDelegation,
    workspace: &agentor_tools::Workspace,
    cancellation: &agentor_model::CancellationToken,
    policy: PermissionPolicy,
    permissions: Option<&agentor_executor::permissions::PermissionRequests>,
    request: Request,
    journal: Option<(&agentor_journal::ExternalActions, &str)>,
) -> Result<Value, Box<dyn Error>> {
    match request {
        Request::Start(args) => {
            let id = AgentInstanceId(args.id.clone());
            let research_hints = args.item.is_none() && !args.paths.is_empty();
            host.start(workspace, policy, args, journal)?;
            let mut output = json!({"id":id.0,"status":"started","work":host.worker_work(&id)});
            if research_hints {
                output["mode"] = json!("research");
                output["argument_adjustments"] = json!([
                    "Without an item, paths are research hints, not an access restriction. The worker is read-only; implementation requires a board item."
                ]);
            }
            Ok(output)
        }
        Request::Diff { id, path, offset } => {
            let (scope, _) = journal.ok_or("review requires a saved conversation")?;
            host.diff(
                &AgentInstanceId(id),
                workspace,
                policy,
                scope,
                &path,
                offset,
            )
            .map_err(Box::<dyn Error>::from)
        }
        Request::Publish {
            id,
            additional_paths,
            resolutions,
        } => {
            let id = AgentInstanceId(id);
            let (scope, _) = journal.ok_or("publication requires a saved conversation")?;
            // One preparation serves the preview, the confirmation and the
            // publication, so the plan the operator approved is the one applied.
            host.publish(PublishRequest {
                id: &id,
                workspace,
                policy,
                scope,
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
        } => {
            let (scope, _) = journal.ok_or("acceptance requires a saved conversation")?;
            host.accept(
                &AgentInstanceId(id),
                workspace,
                policy,
                scope,
                reviewed_revision.as_deref(),
                additional_paths,
            )
            .map_err(Box::<dyn Error>::from)
        }
        Request::Cleanup(id) => {
            let (scope, _) = journal.ok_or("cleanup requires a saved conversation")?;
            let id = AgentInstanceId(id);
            let checkout = host.cleanup_target(&id, workspace, policy, scope)?;
            permissions
                .ok_or("this host cannot approve checkout removal")?
                .confirm_file_deletion(workspace.root().to_owned(), checkout.clone(), cancellation)
                .await?;
            if cancellation.is_cancelled() {
                return Err("cleanup cancelled".into());
            }
            host.cleanup(&id, workspace, policy, scope, &checkout)
                .map_err(Box::<dyn Error>::from)
        }
        Request::AcceptResearch { item, id } => {
            host.board(BoardRequest::AcceptResearch {
                item: &item,
                id: &id,
            })?;
            Ok(json!({"status":"completed"}))
        }
        Request::Rework { item, id } => {
            let (scope, _) = journal.ok_or("rework requires a saved conversation")?;
            host.rework(&item, &AgentInstanceId(id), workspace, policy, scope)
                .map_err(Box::<dyn Error>::from)
        }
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
            let work =
                journal.and_then(|(scope, _)| host.saved_worker(&id, workspace, policy, scope));
            Ok(json!({"status":"cancelled", "work":work}))
        }
        Request::Status(id) => {
            let id = AgentInstanceId(id);
            let status = host.status(&id).await;
            worker_output(host, &id, status, journal, workspace, policy)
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
            worker_output(host, &id, status, journal, workspace, policy)
        }
    }
}

fn worker_output(
    host: &dyn HostDelegation,
    id: &AgentInstanceId,
    status: Result<WorkerStatus, DelegationError>,
    journal: Option<(&agentor_journal::ExternalActions, &str)>,
    workspace: &agentor_tools::Workspace,
    policy: PermissionPolicy,
) -> Result<Value, Box<dyn Error>> {
    let live = match status {
        Ok(WorkerStatus::Live(snapshot)) => Some(status_output(&id.0, *snapshot)),
        Ok(WorkerStatus::Failed(error)) => Some(
            json!({"id":id.0, "phase":"stopped", "status":"blocked", "blocker":format!("{error}; inspect session_actions and team_board before retrying")}),
        ),
        // The live registry never saw it; the saved work is the only record.
        Ok(WorkerStatus::Unknown) if journal.is_some() => None,
        Ok(WorkerStatus::Unknown) => return Err("unknown agent".into()),
        Err(error) => return Err(error.into()),
    };
    let mut result = result_output(&id.0, live, journal)?;
    result["work"] = json!(
        journal
            .and_then(|(scope, _)| host.saved_worker(id, workspace, policy, scope))
            .or_else(|| host.worker_work(id))
    );
    Ok(result)
}

/// Derive receipts from the actual tool transcript, not a parallel delivery
/// ledger. A status poll while the worker was running is not a receipt.
pub(super) fn require_reports(
    session: &agentor_core::Session,
    goal: &agentor_core::GoalSnapshot,
    scope: &agentor_journal::ExternalActions,
) -> Result<(), String> {
    use std::collections::BTreeSet;
    let mut latest = BTreeSet::new();
    let seen: BTreeSet<_> = session
        .tool_results()
        .filter(|(name, _)| matches!(*name, "agent_status" | "agent_wait"))
        .filter_map(|(_, raw)| {
            let result: Value = serde_json::from_str(raw).ok()?;
            result["reply"].as_str()?;
            result["attempt"]["id"].as_i64()
        })
        .collect();
    for attempt in scope
        .actions()
        .map_err(|e| e.to_string())?
        .into_iter()
        .rev()
    {
        if attempt.kind != agentor_journal::ExternalActionKind::AgentTurn {
            continue;
        }
        let Some(id) = attempt.executor else { continue };
        if latest.insert(id.clone())
            && attempt.goal == Some((goal.id, goal.revision))
            && attempt.agent_reply.is_some()
            && !seen.contains(&attempt.id)
        {
            agentor_diagnostics::info!(event = "uncollected_report", attempt_id = attempt.id);
            return Err(format!(
                "review worker report via agent_status for {id:?} before verifying"
            ));
        }
    }
    Ok(())
}

pub(super) fn result_output(
    id: &str,
    live: Option<Value>,
    journal: Option<(&agentor_journal::ExternalActions, &str)>,
) -> Result<Value, Box<dyn Error>> {
    let Some((scope, _)) = journal else {
        return live.ok_or_else(|| "unknown agent".into());
    };
    let Some(attempt) = scope.latest_agent(id)? else {
        return live
            .map(|mut output| {
                output["reply"] = Value::Null;
                output
            })
            .ok_or_else(|| "no recorded agent attempt".into());
    };
    let stale = attempt.goal != scope.goal_reference();
    let mut output = live.unwrap_or_else(|| json!({"id": id, "phase": "saved"}));
    use agentor_journal::ExternalActionStatus;
    let blocker = match attempt.status {
        ExternalActionStatus::NeedsInput | ExternalActionStatus::EffectsUnconfirmed => {
            Some(attempt.reconciliation_hint())
        }
        ExternalActionStatus::OutcomeUnknown if output["phase"] == "saved" => {
            Some(attempt.reconciliation_hint())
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
    if attempt
        .agent_reply
        .as_ref()
        .is_some_and(|text| text.chars().count() == agentor_executor::command::WORKER_PREVIEW_CHARS)
    {
        output["reply_diagnostics"] = match scope.diagnostic_page(attempt.id, "reply", 0, 0) {
            Ok(Some((_, bytes, _))) => {
                json!({"attempt_id": attempt.id, "stream":"reply", "bytes":bytes})
            }
            Ok(None) => Value::Null,
            Err(error) => json!({"status":"unavailable", "error": error.to_string()}),
        };
    }
    output["attempt"] = json!(attempt);
    output["reply"] = if stale {
        Value::Null
    } else {
        json!(attempt.agent_reply)
    };
    output["historical_reply"] = if stale {
        json!(attempt.agent_reply)
    } else {
        Value::Null
    };
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_core::{GoalId, GoalRevision};
    use agentor_journal::{ExternalActionStatus, Journal};
    use agentor_storage::SessionId;
    use agentor_workspace::WorkspaceRoot;

    #[test]
    fn recovers_agent_attempts_without_mistaking_old_or_interrupted_work_for_a_result()
    -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let root = WorkspaceRoot::new(dir.path())?;
        let db = dir.path().join("sessions.db");
        let id = SessionId::new("owner")?;
        let _store = agentor_storage::SessionStore::open(&db)?;
        let scope = || Journal::operation_scope_at(&db, &id, &root);
        let mut first = scope();
        first.set_goal(GoalId(1), GoalRevision(1));
        let reader = first.begin_agent("reader", None)?;
        let checker = first.begin_agent("checker", None)?;
        checker.finish_result(ExternalActionStatus::Completed, Some("checked".into()))?;
        reader.finish_result(ExternalActionStatus::Completed, Some("found".into()))?;
        let mut reopened = scope();
        reopened.set_goal(GoalId(1), GoalRevision(1));
        assert_eq!(
            result_output("reader", None, Some((&reopened, "call")))?["reply"],
            "found"
        );
        reopened.set_goal(GoalId(1), GoalRevision(2));
        let output = result_output("reader", None, Some((&reopened, "call")))?;
        assert_eq!(output["stale"], true);
        assert_eq!(output["historical_reply"], "found");
        assert!(output["reply"].is_null());
        let _interrupted = reopened.begin_agent("reader", None)?;
        let output = result_output("reader", None, Some((&reopened, "call")))?;
        assert_eq!(output["attempt"]["status"], "outcome_unknown");
        assert_eq!(output["status"], "blocked");
        assert!(output["blocker"].is_string());
        let running = result_output(
            "reader",
            Some(json!({"phase":"running"})),
            Some((&reopened, "call")),
        )?;
        assert!(running["blocker"].is_null());
        assert!(output["reply"].is_null());
        assert!(output["historical_reply"].is_null());
        Ok(())
    }
}
