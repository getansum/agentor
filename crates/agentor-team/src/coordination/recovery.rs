//! Restore handles from the owner board, not by resubmitting assignments.
use std::path::PathBuf;

use agentor_protocol::{AgentSaved, AgentsPayload, Payload};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::*;
use crate::host::WorkerSelection;

const LAUNCH: &str = "worker_launch";
const OWNER_ATTEMPT: &str = "worker_owner_attempt";

#[derive(Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub(super) enum Launch {
    Manual {
        directory: PathBuf,
        home: Option<PathBuf>,
        config_path: Option<PathBuf>,
        profile: Option<String>,
    },
    Prepared {
        selection: WorkerSelection,
        coding: bool,
    },
}

impl Launch {
    pub(super) fn manual(bootstrap: &WorkerBootstrap<'_>) -> Self {
        Self::Manual {
            directory: bootstrap.directory.to_owned(),
            home: bootstrap.home.map(ToOwned::to_owned),
            config_path: bootstrap.config_path.map(ToOwned::to_owned),
            profile: bootstrap.profile.map(ToOwned::to_owned),
        }
    }
}

fn save(tape: &SessionTape, kind: &str, value: impl Serialize) -> Result<(), WorkerError> {
    let state = serde_json::to_value(value).map_err(WorkerError::persistence)?;
    tape.save_state(
        kind,
        &Payload::Agents(AgentsPayload::Saved(AgentSaved { state })),
    )
    .map_err(WorkerError::persistence)?;
    Ok(())
}

fn read<T: DeserializeOwned>(
    tape: &SessionTape,
    kind: &str,
) -> Result<Option<(agentor_storage::Seq, T)>, WorkerError> {
    let Some((seq, state)) = tape.state_at(kind).map_err(WorkerError::persistence)? else {
        return Ok(None);
    };
    let Payload::Agents(AgentsPayload::Saved(saved)) =
        serde_json::from_value(state).map_err(WorkerError::persistence)?
    else {
        return Err(WorkerError::Persistence(format!("invalid {kind} state")));
    };
    let value = serde_json::from_value(saved.state).map_err(WorkerError::persistence)?;
    Ok(Some((seq, value)))
}

pub(super) fn record_launch(
    handle: AgentHandle,
    launch: &Launch,
) -> Result<AgentHandle, AgentError> {
    if let Some(tape) = handle.session().tape()
        && let Err(error) = save(&tape, LAUNCH, Some(launch))
    {
        handle.close()?;
        return Err(error.into());
    }
    Ok(handle)
}

pub(super) fn record_close(tape: &SessionTape) -> Result<(), WorkerError> {
    save(tape, LAUNCH, Option::<Launch>::None)
}

pub(super) fn close_archive(agent: &archive::ArchivedAgent) -> Result<(), CoordinationError> {
    let _writer = agent.tape.acquire().map_err(WorkerError::persistence)?;
    match read::<Option<Launch>>(&agent.tape, LAUNCH)? {
        Some((_, None)) => Ok(()), // already closed by another client
        Some((seq, Some(_))) if seq == agent.launch => {
            let closed = Payload::Agents(AgentsPayload::Saved(AgentSaved {
                state: serde_json::Value::Null,
            }));
            match agent.tape.replace_state(LAUNCH, Some(seq), &closed) {
                Ok(_) => Ok(()),
                Err(crate::TapeError::StaleState(_)) => Err(CoordinationError::StaleAgentSession),
                Err(error) => Err(WorkerError::persistence(error).into()),
            }
        }
        _ => Err(CoordinationError::StaleAgentSession),
    }
}

pub(super) fn track_attempt(
    handle: &AgentHandle,
    attempt: Option<&ExternalActionAttempt>,
) -> Result<(), WorkerError> {
    if let (Some(tape), Some(attempt)) = (handle.session().tape(), attempt) {
        save(&tape, OWNER_ATTEMPT, attempt.id())?;
    }
    Ok(())
}

/// The latest interrupted model step must follow the matching owner marker.
/// If a process stopped after writing a new intent but before starting its
/// child, this rules out accidentally continuing the preceding command.
pub(super) fn retained_checkpoint(tape: &SessionTape, owner: &AttemptId) -> bool {
    let Ok(Some((marker, recorded))) = read::<AttemptId>(tape, OWNER_ATTEMPT) else {
        return false;
    };
    if &recorded != owner {
        return false;
    }
    let Ok(restored) = tape.restore() else {
        return false;
    };
    let Some(attempt) = restored
        .interrupted_attempt
        .filter(|_| restored.resume.is_some())
    else {
        return false;
    };
    ExternalActions::new(tape.clone())
        .actions()
        .is_ok_and(|actions| {
            actions
                .iter()
                .any(|action| action.id == attempt && action.seq.0 > marker.0)
        })
}

impl ModelDelegation {
    /// Whether this delegate can account for an unsettled worker without
    /// replaying the owner's tool call.
    pub fn tracks_recovered_worker(&self, action: &ExternalAction) -> bool {
        self.coordination()
            .is_ok_and(|owner| owner.tracks_recovered_worker(action))
    }
}

impl Coordination {
    /// Restore saved child sessions before clients can resume the owner. An
    /// explicitly open coding worker with no safe continuation remains visible
    /// as read-only history. No input, answer, or tool call is repeated here.
    pub fn restore_workers(&self) -> Result<(), CoordinationError> {
        let (Some(scope), Some(owner)) = (&self.1, &self.2) else {
            return Ok(());
        };
        let Some(root) = scope
            .tape()
            .project_root()
            .map_err(WorkerError::persistence)?
        else {
            return Ok(());
        };
        let local = self.team();
        if !local.exists() {
            return Ok(());
        }
        let team = local.shared_team()?;
        let members = team.members().map_err(AgentError::from)?;
        let policy = owner.permission_policy();
        let delegation = owner.delegation();
        let latest = scope
            .actions()
            .map_err(WorkerError::persistence)?
            .into_iter()
            .filter(|action| action.kind == ExternalActionKind::AgentTurn)
            .filter_map(|action| Some((action.executor.clone()?, action)))
            .collect::<BTreeMap<_, _>>();
        let mut agents = self.agents()?;
        let mut archives = self.archives(&agents)?;
        for member in members
            .into_iter()
            .filter(|member| &member.instance_id != team.coordinator())
        {
            let id = member.instance_id.clone();
            if agents.contains_key(&id) || archives.contains_key(&id) {
                continue;
            }
            let restored = (|| -> Result<_, CoordinationError> {
                let Some(tape) = scope
                    .tape()
                    .existing_worker(&id.0)
                    .map_err(WorkerError::persistence)?
                else {
                    return Ok(None);
                };
                let Some((launch_seq, Some(launch))) = read::<Option<Launch>>(&tape, LAUNCH)?
                else {
                    // A missing marker says nothing about whether a legacy
                    // worker was open. A tombstone explicitly says it wasn't.
                    return Ok(None);
                };
                let attempt = latest.get(&id.0).filter(|attempt| {
                    attempt.conversation.as_deref() == Some(tape.conversation_id())
                });
                if let Launch::Prepared {
                    selection,
                    coding: true,
                } = &launch
                {
                    match self.reopen_coding_worker(
                        scope,
                        &member,
                        &tape,
                        attempt,
                        delegation.as_ref().ok().and_then(Option::as_ref),
                        selection,
                    ) {
                        Ok(Some(agent)) => return Ok(Some(agent)),
                        Ok(None) => (),
                        Err(error) => agentor_diagnostics::warn!(
                            event = "worker_restore_archived", worker = %id.0, %error
                        ),
                    }
                    let phase = match (latest.get(&id.0), attempt) {
                        (None, _) => SessionPhase::Idle,
                        (_, Some(attempt)) if attempt.status == ExternalActionStatus::Completed => {
                            SessionPhase::Idle
                        }
                        _ => SessionPhase::Failed,
                    };
                    archives.insert(
                        id.clone(),
                        archive::ArchivedAgent::new(member, tape, launch_seq, phase)?,
                    );
                    return Ok(None);
                }
                let session_id = worker_session_id(&id)?;
                let handle = match launch {
                    Launch::Manual {
                        directory,
                        home,
                        config_path,
                        profile,
                    } => {
                        // Explicit workers may have chosen a different read-only working root.
                        let bootstrap = WorkerBootstrap {
                            directory: &directory,
                            home: home.as_deref(),
                            config_path: config_path.as_deref(),
                            profile: profile.as_deref(),
                            policy: policy
                                .as_ref()
                                .map_err(WorkerError::persistence)?
                                .with_mode(PermissionMode::ReadOnly),
                        };
                        AgentHandle::open(
                            self.host(),
                            &team,
                            member,
                            bootstrap,
                            session_id,
                            Some(tape.clone()),
                        )?
                    }
                    Launch::Prepared {
                        selection,
                        coding: _,
                    } => {
                        let context = delegation
                            .as_ref()
                            .map_err(WorkerError::persistence)?
                            .as_ref()
                            .ok_or(CoordinationError::UntrustedWorkspace)?;
                        authorize_automatic(context.policy)?;
                        let policy = self.host().read_only_policy();
                        let setup = context.settings.prepare_setup(
                            root.as_path(),
                            selection.profile.as_deref(),
                            policy,
                            &selection.model,
                        )?;
                        AgentHandle::open_prepared(
                            self.host(),
                            &team,
                            member,
                            session_id,
                            PreparedSession {
                                setup,
                                policy,
                                coding_project: None,
                                tape: Some(tape.clone()),
                            },
                        )?
                    }
                };
                let mut agent = ManagedAgent {
                    handle,
                    turn: None,
                    coding: None,
                    queue: Default::default(),
                };
                agent.queue.guidance_scope = Some(scope.clone());
                if tokio::runtime::Handle::try_current().is_ok()
                    && let Some(attempt) = attempt
                    && retained_checkpoint(&tape, &attempt.id)
                    && let Some(observer) = scope
                        .observe_interrupted_worker(attempt)
                        .map_err(WorkerError::persistence)?
                {
                    match agent.handle.try_resume_interrupted() {
                        Ok(Some(turn)) => {
                            let notice = attempt
                                .goal
                                .map(|_| WorkerNotice::new(&agent.handle, &team, None));
                            let turn = TrackedTurn::observe_with_tape(
                                turn,
                                Some(observer),
                                None,
                                notice,
                                Some(tape),
                            );
                            turn.monitor();
                            agent.turn = Some(turn);
                            self.watch_agent_queue(&id, &mut agent);
                        }
                        Ok(None) => (),
                        Err(error) => {
                            agentor_diagnostics::warn!(event = "worker_resume_failed", worker = %id.0, %error)
                        }
                    }
                }
                Ok(Some(agent))
            })();
            match restored {
                Ok(Some(agent)) => {
                    agents.insert(id, agent);
                }
                Ok(None) => (),
                Err(error) => {
                    agentor_diagnostics::warn!(event = "worker_restore_failed", worker = %id.0, %error)
                }
            }
        }
        Ok(())
    }

    /// A coding session needs both a runnable continuation and its original
    /// verified checkout. Holding the checkout lease alone is not enough.
    fn reopen_coding_worker(
        &self,
        scope: &ExternalActions,
        member: &Member,
        tape: &SessionTape,
        attempt: Option<&ExternalAction>,
        context: Option<&DelegationContext>,
        selection: &WorkerSelection,
    ) -> Result<Option<ManagedAgent>, CoordinationError> {
        let Some(attempt) = attempt else {
            return Ok(None);
        };
        let id = &member.instance_id;
        let question = match attempt.status {
            ExternalActionStatus::NeedsInput => {
                let Some(number) = attempt.opened_question_id else {
                    return Ok(None);
                };
                if scope.unanswered_worker(&id.0, number).as_ref().ok() != Some(attempt) {
                    return Ok(None);
                }
                let restored = tape.restore().map_err(WorkerError::persistence)?;
                let Some(saved) = restored
                    .question
                    .filter(|saved| saved.asked.question.id == number)
                else {
                    return Ok(None);
                };
                Some(if saved.answer.is_some() {
                    SessionPhase::AnswerRecorded(saved.asked.question)
                } else {
                    SessionPhase::WaitingForAnswer(saved.asked.question)
                })
            }
            ExternalActionStatus::OutcomeUnknown
                if tokio::runtime::Handle::try_current().is_ok()
                    && retained_checkpoint(tape, &attempt.id) =>
            {
                None
            }
            _ => return Ok(None),
        };
        let observer = if question.is_none() {
            let Some(observer) = scope
                .observe_interrupted_worker(attempt)
                .map_err(WorkerError::persistence)?
            else {
                return Ok(None);
            };
            Some(observer)
        } else {
            None
        };
        let context = context.ok_or(CoordinationError::UntrustedWorkspace)?;
        authorize_automatic(context.policy)?;
        let team = self.team().shared_team()?;
        let (work, session_id, _) = coding::CodingWork::reopen(
            &context.workspace,
            context.policy,
            scope,
            id,
            &team,
            attempt,
        )
        .map_err(WorkerError::persistence)?;
        let setup = context.settings.prepare_setup(
            work.checkout(),
            selection.profile.as_deref(),
            context.policy,
            &selection.model,
        )?;
        let handle = AgentHandle::open_prepared(
            self.host(),
            &team,
            member.clone(),
            session_id,
            PreparedSession {
                setup,
                policy: context.policy,
                coding_project: Some(context.workspace.root()),
                tape: Some(tape.clone()),
            },
        )?;
        let turn = if let Some(observer) = observer {
            match handle.try_resume_interrupted() {
                Ok(Some(turn)) => {
                    let notice = attempt
                        .goal
                        .map(|_| WorkerNotice::new(&handle, &team, Some(&work)));
                    let turn = TrackedTurn::observe_with_tape(
                        turn,
                        Some(observer),
                        Some(work.freeze_result(id)),
                        notice,
                        Some(tape.clone()),
                    );
                    turn.monitor();
                    Some(turn)
                }
                result => {
                    // Release the host registration before dropping the lease.
                    // Do not write a tombstone: the history is still open.
                    handle.close()?;
                    return result.map(|_| None).map_err(Into::into);
                }
            }
        } else {
            if question.as_ref() != Some(&handle.phase()) {
                handle.close()?;
                return Ok(None);
            }
            None
        };
        let mut agent = ManagedAgent {
            handle,
            turn,
            coding: Some(work),
            queue: Default::default(),
        };
        agent.queue.guidance_scope = Some(scope.clone());
        self.watch_agent_queue(id, &mut agent);
        Ok(Some(agent))
    }

    /// Permit owner recovery only when an unsettled child is observed by this
    /// registry, or its exact question is available and can be answered here.
    fn tracks_recovered_worker(&self, action: &ExternalAction) -> bool {
        let Some(id) = action
            .executor
            .as_ref()
            .map(|id| AgentInstanceId(id.clone()))
        else {
            return false;
        };
        let Ok(agents) = self.agents() else {
            return false;
        };
        let Some(agent) = agents.get(&id) else {
            return false;
        };
        let Some(tape) = agent.handle.session().tape() else {
            return false;
        };
        if action.conversation.as_deref() != Some(tape.conversation_id()) {
            return false;
        }
        match action.status {
            ExternalActionStatus::OutcomeUnknown => agent.turn.as_ref().is_some_and(|turn| {
                turn.owner_attempt.as_ref() == Some(&action.id) && turn.done.peek().is_none()
            }),
            ExternalActionStatus::NeedsInput => {
                match agent.handle.phase() {
                    SessionPhase::WaitingForAnswer(question)
                    | SessionPhase::AnswerRecorded(question) => {
                        action.opened_question_id == Some(question.id)
                    }
                    _ => action.opened_question_id.is_some_and(|question| {
                        agent.turn.as_ref().is_some_and(|turn| {
                            turn.done.peek().is_none()
                                && turn.continued_question.as_ref().is_some_and(
                                    |(parent, saved)| parent == &action.id && *saved == question,
                                )
                        })
                    }),
                }
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use agentor_protocol::{
        DialogueMessage, DialoguePayload, RecordKind, TimelineUpdate, UserMessage,
    };

    use super::*;

    #[tokio::test]
    async fn archive_keeps_history_and_only_closes_its_opening()
    -> Result<(), Box<dyn std::error::Error>> {
        let owner = SessionTape::in_memory()?;
        let member = Member {
            instance_id: AgentInstanceId("implementer".into()),
            profile_id: AgentProfileId("default".into()),
            identity_id: None,
        };
        let tape = owner.worker(&member.instance_id.0)?;
        let launch = Launch::Prepared {
            coding: true,
            selection: WorkerSelection {
                profile: None,
                model: "test".into(),
            },
        };
        save(&tape, LAUNCH, Some(&launch))?;
        let (first, _) = read::<Option<Launch>>(&tape, LAUNCH)?.ok_or("missing launch")?;
        tape.append(
            RecordKind::UserMessage,
            None,
            None,
            &Payload::Dialogue(DialoguePayload::UserMessage(UserMessage {
                text: "saved input".into(),
                images: Vec::new(),
            })),
        )?;
        let stale =
            archive::ArchivedAgent::new(member.clone(), tape.clone(), first, SessionPhase::Idle)?;
        save(&tape, LAUNCH, Some(&launch))?;
        let (current, _) = read::<Option<Launch>>(&tape, LAUNCH)?.ok_or("missing relaunch")?;
        let archived =
            archive::ArchivedAgent::new(member, tape.clone(), current, SessionPhase::Idle)?;
        assert!(matches!(
            close_archive(&stale),
            Err(CoordinationError::StaleAgentSession)
        ));
        assert_eq!(
            archived.transcript()?.messages(),
            vec![DialogueMessage::User("saved input".into())]
        );
        let mut subscription = archived.subscribe()?;
        let Some(TimelineUpdate::Timeline(timeline)) = subscription.try_recv()? else {
            return Err("missing archive timeline".into());
        };
        assert_eq!(timeline.state, archived.view().state);
        assert!(timeline.state.active_command.is_none());
        assert!(subscription.try_recv()?.is_none());
        close_archive(&archived)?;
        drop(archived);
        assert!(matches!(
            read::<Option<Launch>>(&tape, LAUNCH)?,
            Some((_, None))
        ));
        assert!(
            subscription.recv().await?.is_none(),
            "watch ends on removal"
        );
        Ok(())
    }
}
