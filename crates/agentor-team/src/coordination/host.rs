//! The tool host's view of the team: delegation to workers and the board.
//! `agentor-tools-host` calls these; nothing here calls back into dispatch.
//! The goal tool and MCP discovery belong to the session runtime, which adds
//! its own `HostGoalTool`/`HostMcpConfig` implementations next to this one.

use std::{any::Any, future::Future, path::Path, path::PathBuf, pin::Pin, sync::Arc};

use agentor_agents::AgentInstanceId;
use agentor_core::{PermissionAction, PermissionDecision, PermissionPolicy};
use agentor_model::CancellationToken;
use agentor_protocol::SessionPhase;
use agentor_tools::Workspace;
use agentor_tools_host::host::{
    BoardRequest, DelegationError, GoalReference, HostDelegation, PublishRequest, SavedAttempt,
    TrackedTurn, WorkerStatus,
};
use futures_util::FutureExt;
use serde_json::{Value, json};

use super::{Coordination, CoordinationError, ModelDelegation};
use crate::{
    agents::{AgentError, AgentMailbox},
    effects::ExternalActions,
    session::WorkerError,
    team::{WorkItemId, WorkRequirement},
};

type DelegatedFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, DelegationError>> + Send + 'a>>;

fn delegated(error: impl std::fmt::Display) -> DelegationError {
    DelegationError(error.to_string())
}

const NO_SAVED_CONVERSATION: &str =
    "delegation requires a saved conversation: start the session with its environment tape";

impl ModelDelegation {
    /// The owner conversation's operation scope under `goal`. The tape the
    /// delegation carries is the scope; the tool host only names the goal
    /// revision its operation runs under.
    fn scope(&self, goal: Option<GoalReference>) -> Option<ExternalActions> {
        let mut scope = self.owner_scope()?;
        if let Some((id, revision)) = goal {
            scope.set_goal(id, revision);
        }
        Some(scope)
    }

    fn saved_scope(&self, goal: Option<GoalReference>) -> Result<ExternalActions, DelegationError> {
        self.scope(goal)
            .ok_or_else(|| delegated(NO_SAVED_CONVERSATION))
    }
}

fn board(owner: &Coordination, request: BoardRequest<'_>) -> Result<Value, DelegationError> {
    let local = owner.team();
    let shared = local.shared_team().map_err(delegated)?;
    match request {
        BoardRequest::AcceptResearch { item, id } => {
            shared
                .accept_research(
                    shared.coordinator(),
                    &WorkItemId(item.to_owned()),
                    &AgentInstanceId(id.to_owned()),
                )
                .map_err(delegated)?;
            Ok(json!({"status":"completed"}))
        }
        BoardRequest::Add {
            id,
            expected_result,
            dependencies,
            implementation,
        } => {
            let requirement = if implementation {
                WorkRequirement::Implementation
            } else {
                WorkRequirement::Research
            };
            local
                .add_required(
                    agentor_agents::WorkItemSpec {
                        id: WorkItemId(id),
                        expected_result,
                        dependencies: dependencies.into_iter().map(WorkItemId).collect(),
                    },
                    requirement,
                )
                .map_err(delegated)?;
            Ok(
                json!({"status":"added","requirement":if implementation {"implementation"} else {"research"}}),
            )
        }
    }
}

impl HostDelegation for ModelDelegation {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn automatic_mailbox(&self) -> Option<AgentMailbox> {
        if !self.is_automatic() {
            return None;
        }
        let team = self
            .coordination()
            .ok()?
            .team()
            .for_automatic_delegation()
            .ok()?;
        Some(AgentMailbox::coordinator(team))
    }

    fn is_automatic(&self) -> bool {
        ModelDelegation::is_automatic(self)
    }

    fn project_services(&self) -> bool {
        ModelDelegation::project_services(self)
    }

    fn profiles(&self) -> Vec<String> {
        ModelDelegation::profiles(self)
    }

    fn start(
        &self,
        workspace: &Workspace,
        policy: PermissionPolicy,
        request: agentor_tools::builtin::delegation::Start,
        call: &str,
        goal: Option<GoalReference>,
    ) -> Result<(), DelegationError> {
        let scope = self.scope(goal);
        let scope = scope.as_ref().map(|scope| (scope, call));
        ModelDelegation::start(self, workspace, policy, request, scope).map_err(delegated)
    }

    fn saved_attempts(&self) -> Result<Option<Vec<SavedAttempt>>, DelegationError> {
        let Some(scope) = self.owner_scope() else {
            return Ok(None);
        };
        let attempts = scope
            .reviewed()
            .map_err(delegated)?
            .into_iter()
            .map(|(action, unresolved)| SavedAttempt {
                number: action.number(),
                record: json!(action),
                kind: action.kind,
                goal: action.goal,
                status: action.status,
                reconciliation_hint: action.reconciliation_hint(),
                worker: action.executor,
                reply: action.agent_reply,
                reply_bytes: action.reply_bytes,
                unresolved,
            })
            .collect();
        Ok(Some(attempts))
    }

    fn worker_work(&self, id: &AgentInstanceId) -> Option<Value> {
        self.coordination().ok()?.worker_work(id)
    }

    fn worker_phases(&self) -> Vec<(String, SessionPhase)> {
        self.coordination()
            .ok()
            .and_then(|owner| owner.list().ok())
            .unwrap_or_default()
            .into_iter()
            .map(|agent| (agent.member.instance_id.0, agent.phase))
            .collect()
    }

    fn worker_monitors(&self) -> Vec<(Option<String>, agentor_executor::supervisor::Supervisor)> {
        self.coordination()
            .map(|owner| {
                owner
                    .worker_sessions()
                    .into_iter()
                    .map(|session| (session.agent_name(), session.supervisor()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn worker_progress(&self, id: &str) -> Option<Value> {
        let session = self
            .coordination()
            .ok()?
            .worker_sessions()
            .into_iter()
            .find(|session| session.agent_name().as_deref() == Some(id))?;
        Some(session.supervisor().progress())
    }

    fn tracked_turn(&self, id: &AgentInstanceId) -> Result<Option<TrackedTurn>, DelegationError> {
        Ok(self
            .coordination()
            .map_err(delegated)?
            .tracked_turn(id)
            .map_err(delegated)?
            .map(|turn| {
                // The runtime keeps its typed error; the host only needs a
                // clonable completion signal it can downcast on its own.
                let done = turn.done;
                let host_done = async move {
                    done.await.map_err(|error: Arc<WorkerError>| {
                        error as Arc<dyn std::error::Error + Send + Sync>
                    })
                }
                .boxed()
                .shared();
                TrackedTurn {
                    id: turn.id.0,
                    done: host_done,
                }
            }))
    }

    fn status<'a>(&'a self, id: &'a AgentInstanceId) -> DelegatedFuture<'a, WorkerStatus> {
        let owner = match self.coordination() {
            Ok(owner) => owner,
            Err(error) => return Box::pin(async move { Err(delegated(error)) }),
        };
        Box::pin(async move {
            match owner.status(id).await {
                Ok(status) => Ok(WorkerStatus::Live {
                    phase: status.phase,
                    reply: status.reply,
                }),
                // A worker the live registry never saw may still have saved
                // work; the caller decides whether the journal has it.
                Err(CoordinationError::Agent(AgentError::UnknownAgent(_))) => {
                    Ok(WorkerStatus::Unknown)
                }
                Err(CoordinationError::Worker(error)) => {
                    Ok(WorkerStatus::Failed(error.to_string()))
                }
                Err(error) => Err(delegated(error)),
            }
        })
    }

    fn wait<'a>(&'a self, id: &'a AgentInstanceId) -> DelegatedFuture<'a, WorkerStatus> {
        let owner = match self.coordination() {
            Ok(owner) => owner,
            Err(error) => return Box::pin(async move { Err(delegated(error)) }),
        };
        Box::pin(async move {
            match owner.wait(id).await {
                Ok(status) => Ok(WorkerStatus::Live {
                    phase: status.phase,
                    reply: status.reply,
                }),
                Err(CoordinationError::Agent(AgentError::UnknownAgent(_))) => {
                    Ok(WorkerStatus::Unknown)
                }
                Err(CoordinationError::Worker(error)) => {
                    Ok(WorkerStatus::Failed(error.to_string()))
                }
                Err(error) => Err(delegated(error)),
            }
        })
    }

    fn cancel<'a>(&'a self, id: &'a AgentInstanceId) -> DelegatedFuture<'a, ()> {
        let owner = match self.coordination() {
            Ok(owner) => owner,
            Err(error) => return Box::pin(async move { Err(delegated(error)) }),
        };
        Box::pin(async move { owner.cancel(id).await.map_err(delegated) })
    }

    fn diff(
        &self,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        goal: Option<GoalReference>,
        path: &str,
        offset: usize,
    ) -> Result<Value, DelegationError> {
        let scope = self.saved_scope(goal)?;
        super::worker_diff(id, workspace, policy, &scope, path, offset).map_err(delegated)
    }

    fn publish<'a>(&'a self, request: PublishRequest<'a>) -> DelegatedFuture<'a, Value> {
        let owner = match self.coordination() {
            Ok(owner) => owner,
            Err(error) => return Box::pin(async move { Err(delegated(error)) }),
        };
        Box::pin(async move {
            let PublishRequest {
                id,
                workspace,
                policy,
                goal,
                additional_paths,
                resolutions,
                permissions,
                cancellation,
            } = request;
            let scope = self.saved_scope(goal)?;
            let transfer = owner
                .prepare_worker_publication(
                    id,
                    workspace,
                    policy,
                    &scope,
                    additional_paths,
                    resolutions,
                )
                .map_err(delegated)?;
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
                            .await
                            .map_err(delegated)?;
                    }
                    _ => {
                        return Err(DelegationError(
                            "publication deletes a file but deletion is not permitted".into(),
                        ));
                    }
                }
            }
            // The approval observed the turn's token; the publication the
            // operator approved runs to completion regardless of the turn.
            owner
                .publish_worker(
                    id,
                    workspace,
                    policy,
                    &CancellationToken::new(),
                    &scope,
                    transfer,
                )
                .map_err(delegated)
        })
    }

    fn accept(
        &self,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        goal: Option<GoalReference>,
        reviewed_revision: Option<&str>,
        additional_paths: Vec<String>,
    ) -> Result<Value, DelegationError> {
        let scope = self.saved_scope(goal)?;
        self.coordination()
            .map_err(delegated)?
            .accept_worker(
                id,
                policy,
                &scope,
                workspace,
                reviewed_revision,
                additional_paths,
            )
            .map_err(delegated)
    }

    fn rework(
        &self,
        item: &str,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        goal: Option<GoalReference>,
    ) -> Result<Value, DelegationError> {
        let scope = self.saved_scope(goal)?;
        self.coordination()
            .map_err(delegated)?
            .rework(&WorkItemId(item.to_owned()), id, workspace, policy, &scope)
            .map_err(delegated)
    }

    fn saved_worker(
        &self,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        goal: Option<GoalReference>,
    ) -> Option<Value> {
        let scope = self.scope(goal)?;
        self.coordination()
            .ok()?
            .saved_worker(id, workspace, &scope, policy)
    }

    fn cleanup_target(
        &self,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        goal: Option<GoalReference>,
    ) -> Result<PathBuf, DelegationError> {
        let scope = self.saved_scope(goal)?;
        self.coordination()
            .map_err(delegated)?
            .cleanup_target(id, workspace, policy, &scope)
            .map_err(delegated)
    }

    fn cleanup(
        &self,
        id: &AgentInstanceId,
        workspace: &Workspace,
        policy: PermissionPolicy,
        goal: Option<GoalReference>,
        checkout: &Path,
    ) -> Result<Value, DelegationError> {
        let scope = self.saved_scope(goal)?;
        self.coordination()
            .map_err(delegated)?
            .cleanup_worker(id, workspace, policy, &scope, checkout)
            .map_err(delegated)
    }

    fn board(&self, request: BoardRequest<'_>) -> Result<Value, DelegationError> {
        let owner = self.coordination().map_err(delegated)?;
        board(&owner, request)
    }
}

/// The typed delegation behind the host trait, for runtime code that has to
/// re-attach a coordinator with a new profile.
pub fn model_delegation(host: &dyn HostDelegation) -> Option<&ModelDelegation> {
    host.as_any().downcast_ref()
}
