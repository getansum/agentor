use std::error::Error;

use agentor_core::PermissionPolicy;
use agentor_tools::builtin::delegation::{Request, Requirement, status_output};
use serde_json::{Value, json};

use crate::{
    coordination::ModelDelegation,
    team::{AgentInstanceId, WorkItemId, WorkItemSpec, WorkRequirement},
};

pub(super) async fn invoke(
    delegation: &ModelDelegation,
    workspace: &agentor_tools::Workspace,
    cancellation: &crate::CancellationToken,
    policy: PermissionPolicy,
    permissions: Option<&crate::permissions::PermissionRequests>,
    request: Request,
    journal: Option<(&crate::journal::ExternalActions, &str)>,
) -> Result<Value, Box<dyn Error>> {
    match request {
        Request::Start(args) => {
            let id = AgentInstanceId(args.id.clone());
            delegation.start(workspace, policy, args, journal)?;
            Ok(
                json!({"id":id.0,"status":"started","work":delegation.coordination()?.worker_work(&id)}),
            )
        }
        Request::Diff { id, path, offset } => {
            let (scope, _) = journal.ok_or("review requires a saved conversation")?;
            crate::coordination::worker_diff(
                &AgentInstanceId(id),
                workspace,
                policy,
                scope,
                &path,
                offset,
            )
        }
        Request::Publish {
            id,
            additional_paths,
            resolutions,
        } => {
            let owner = delegation.coordination()?;
            let id = AgentInstanceId(id);
            let (scope, _) = journal.ok_or("publication requires a saved conversation")?;
            match owner.status(&id).await {
                Ok(_)
                | Err(crate::coordination::CoordinationError::Agent(
                    crate::agents::AgentError::UnknownAgent(_),
                )) => {}
                Err(error) => return Err(error.into()),
            }
            use agentor_core::{PermissionAction, PermissionDecision};
            let transfer = owner.prepare_worker_publication(
                &id,
                workspace,
                policy,
                scope,
                additional_paths,
                resolutions,
            )?;
            for path in transfer.deletions() {
                match policy.evaluate(PermissionAction::DeleteProject) {
                    PermissionDecision::Allow => (),
                    PermissionDecision::RequireConfirmation(_) => {
                        permissions
                            .ok_or("this host cannot approve publication deletions")?
                            .confirm_file_deletion(
                                workspace.root().to_owned(),
                                workspace.root().join(path.as_path()),
                                cancellation,
                            )
                            .await?;
                    }
                    _ => {
                        return Err(
                            "publication deletes a file but deletion is not permitted".into()
                        );
                    }
                }
            }
            owner.publish_worker(&id, workspace, policy, cancellation, scope, transfer)
        }
        Request::Accept {
            id,
            additional_paths,
            reviewed_revision,
        } => {
            let (scope, _) = journal.ok_or("acceptance requires a saved conversation")?;
            delegation.coordination()?.accept_worker(
                &AgentInstanceId(id),
                policy,
                scope,
                workspace,
                reviewed_revision.as_deref(),
                additional_paths,
            )
        }
        Request::Cleanup(id) => {
            let (scope, _) = journal.ok_or("cleanup requires a saved conversation")?;
            let owner = delegation.coordination()?;
            let id = AgentInstanceId(id);
            let checkout = owner.cleanup_target(&id, workspace, policy, scope)?;
            permissions
                .ok_or("this host cannot approve checkout removal")?
                .confirm_file_deletion(workspace.root().to_owned(), checkout.clone(), cancellation)
                .await?;
            if cancellation.is_cancelled() {
                return Err("cleanup cancelled".into());
            }
            owner.cleanup_worker(&id, workspace, policy, scope, &checkout)
        }
        Request::AcceptResearch { item, id } => {
            let team = delegation.coordination()?.team().shared_team()?;
            team.accept_research(team.coordinator(), &WorkItemId(item), &AgentInstanceId(id))?;
            Ok(json!({"status":"completed"}))
        }
        Request::Rework { item, id } => {
            let team = delegation.coordination()?.team().shared_team()?;
            let item = WorkItemId(item);
            if team.work_item(&item)?.requirement == WorkRequirement::Research {
                team.unassign_expected(team.coordinator(), &item, &AgentInstanceId(id))?;
                return Ok(json!({"status":"ready", "item":item.0}));
            }
            let (scope, _) = journal.ok_or("rework requires a saved conversation")?;
            delegation
                .coordination()?
                .rework(&item, &AgentInstanceId(id), workspace, policy, scope)
        }
        Request::Add(args) => {
            let requirement = match args.requirement {
                Requirement::Implementation => WorkRequirement::Implementation,
                Requirement::Research => WorkRequirement::Research,
            };
            delegation.coordination()?.team().add_required(
                WorkItemSpec {
                    id: WorkItemId(args.id),
                    expected_result: args.expected_result,
                    dependencies: args.dependencies.into_iter().map(WorkItemId).collect(),
                },
                requirement,
            )?;
            Ok(json!({"status":"added", "requirement":requirement}))
        }
        Request::Cancel(id) => {
            let owner = delegation.coordination()?;
            let id = AgentInstanceId(id);
            owner.cancel(&id).await?;
            let work =
                journal.and_then(|(scope, _)| owner.saved_worker(&id, workspace, scope, policy));
            Ok(json!({"status":"cancelled", "work":work}))
        }
        Request::Status(id) => {
            let id = AgentInstanceId(id);
            let owner = delegation.coordination()?;
            let status = owner.status(&id).await;
            worker_output(&owner, &id, status, journal, workspace, policy)
        }
        Request::Wait(ids) => {
            use futures_util::{StreamExt, stream::FuturesUnordered};
            let coordination = delegation.coordination()?;
            let mut waiting = ids
                .into_iter()
                .map(AgentInstanceId)
                .map(|id| {
                    let owner = &coordination;
                    async move { (owner.wait(&id).await, id) }
                })
                .collect::<FuturesUnordered<_>>();
            let (status, id) = tokio::select! {
                _ = cancellation.cancelled() => return Err("agent wait cancelled".into()),
                result = waiting.next() => result.ok_or("empty agent list")?,
            };
            worker_output(&coordination, &id, status, journal, workspace, policy)
        }
    }
}

fn worker_output(
    coordination: &crate::coordination::Coordination,
    id: &AgentInstanceId,
    status: Result<crate::coordination::AgentStatus, crate::coordination::CoordinationError>,
    journal: Option<(&crate::journal::ExternalActions, &str)>,
    workspace: &agentor_tools::Workspace,
    policy: PermissionPolicy,
) -> Result<Value, Box<dyn Error>> {
    let live = match status {
        Ok(status) => Some(status_output(&id.0, status.snapshot)),
        Err(crate::coordination::CoordinationError::Worker(error)) if journal.is_some() => {
            Some(json!({"id":id.0, "phase":"stopped", "worker_error":error.to_string()}))
        }
        Err(crate::coordination::CoordinationError::Agent(
            crate::agents::AgentError::UnknownAgent(_),
        )) if journal.is_some() => None,
        Err(error) => return Err(error.into()),
    };
    let mut result = result_output(&id.0, live, journal)?;
    result["work"] = json!(
        journal
            .and_then(|(scope, _)| coordination.saved_worker(id, workspace, scope, policy))
            .or_else(|| coordination.worker_work(id))
    );
    Ok(result)
}

/// Derive receipts from the actual tool transcript, not a parallel delivery
/// ledger. A status poll while the worker was running is not a receipt.
pub(super) fn require_reports(
    session: &agentor_core::Session,
    goal: &crate::goal::GoalSnapshot,
    scope: &crate::journal::ExternalActions,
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
        if attempt.kind != crate::journal::ExternalActionKind::AgentTurn {
            continue;
        }
        let Some(id) = attempt.executor else { continue };
        if latest.insert(id.clone())
            && attempt.goal == Some((goal.id, goal.revision))
            && attempt.agent_reply.is_some()
            && !seen.contains(&attempt.id)
        {
            tracing::info!(event = "uncollected_report", attempt_id = attempt.id);
            return Err(format!(
                "review worker report via agent_status for {id:?} before verifying"
            ));
        }
    }
    Ok(())
}

/// Revalidate each accepted check against the newest result of the same
/// check and worker attempt. A general goal check cannot replace it.
pub(super) fn validate_accepted_checks<'a>(
    scope: &crate::journal::ExternalActions,
    goal: &crate::goal::GoalSnapshot,
    items: impl Iterator<Item = &'a agentor_agents::WorkItem>,
) -> Result<(), String> {
    use crate::journal::ExternalActionStatus;
    let mut items = items.peekable();
    if items.peek().is_none() {
        return Ok(());
    }
    let actions = scope.actions().map_err(|error| error.to_string())?;
    let current = Some((goal.id, goal.revision));
    for item in items {
        for id in &item.check_ids {
            let original = actions.iter().find(|action| action.id == *id && action.goal == current)
                .and_then(|action| action.project_check.as_ref())
                .ok_or_else(|| format!("work item {} has no journal evidence for check #{id}; reconcile its acceptance", item.spec.id.0))?;
            let latest = actions
                .iter()
                .filter(|action| action.goal == current && action.id >= *id)
                .filter(|action| {
                    action.project_check.as_ref().is_some_and(|check| {
                        check.name == original.name
                            && check.worker_attempt == original.worker_attempt
                    })
                })
                .max_by_key(|action| action.id)
                .ok_or_else(|| format!("missing result for check #{id}"))?;
            if latest.project_check.as_ref().is_some_and(|check| {
                check.command_version != original.command_version
                    || check.criteria != original.criteria
                    || check.inputs != original.inputs
            }) {
                return Err(format!(
                    "work item {}: check #{} changed its command, criteria or declared inputs; reconcile the original acceptance",
                    item.spec.id.0, latest.id
                ));
            }
            if !matches!(
                latest.status,
                ExternalActionStatus::Exited {
                    success: true,
                    exit_code: Some(0)
                }
            ) {
                return Err(format!(
                    "work item {}: check #{} did not pass",
                    item.spec.id.0, latest.id
                ));
            }
            latest
                .validate_project_check(scope.workspace_root())
                .map_err(|error| format!("work item {}: {error}", item.spec.id.0))?;
        }
    }
    Ok(())
}

pub(super) fn result_output(
    id: &str,
    live: Option<Value>,
    journal: Option<(&crate::journal::ExternalActions, &str)>,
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
    output["goal"] = json!(attempt.goal);
    output["stale"] = json!(stale);
    if attempt
        .agent_reply
        .as_ref()
        .is_some_and(|text| text.chars().count() == crate::process::WORKER_PREVIEW_CHARS)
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
    use crate::journal::{ExternalActionStatus, Journal};
    use agentor_core::{GoalId, GoalRevision};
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
        assert!(output["reply"].is_null());
        assert!(output["historical_reply"].is_null());
        Ok(())
    }
}
